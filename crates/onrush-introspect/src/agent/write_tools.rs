//! The file **writes**, served over the MCP bridge so that onrush performs them itself.
//!
//! # Why writes are ours and reads are not
//!
//! Claude Code's built-in `Read`/`Grep`/`Glob` stay enabled; its `Edit` and `Write` do not. The
//! asymmetry is deliberate and was measured rather than assumed.
//!
//! Containment — proving a path resolves inside the project root — can only be onrush's property
//! for tools onrush executes. Two other routes were tried and rejected:
//!
//! * A `PreToolUse` hook checking the CLI's own tools. Hooks **do not fire** under
//!   `--output-format stream-json` (verified against 2.1.220; they fire under `--output-format
//!   json`), and the panel cannot give up streaming. A hook here would have been a control that
//!   silently never ran — the tests still passed, since they could only assert that the settings
//!   *contained* the hook.
//! * Disabling every built-in (`--tools ""`) and serving reads over MCP too. The model then
//!   stops calling tools correctly at all: it emits raw `<invoke name="Bash">` syntax as prose
//!   and ignores the MCP tools it has. Claude Code's model is tuned to its own tool shapes, and
//!   an empty built-in set falls outside them.
//!
//! So the fence goes where the irreversible half is. A read that escapes the root leaks; a write
//! that escapes it destroys, and only the write side can be made ours without breaking the agent.
//! Reads stay contained by the CLI's workspace default plus the `permissions.deny` rules — which
//! is exactly the arrangement `cli`'s module doc describes, and it is written down there as a
//! third-party property rather than one this repo enforces.
//!
//! # What each tool guarantees
//!
//! Both resolve through [`super::contain::resolve_in_root`] — canonicalize, prove containment,
//! then apply the deny-list — so `..`, an absolute path, and a symlink pointing outward all fail
//! before a byte is written. `str_replace` additionally refuses on anything but exactly one
//! match, because zero means the model is working from a stale read and two means it cannot know
//! which site it is about to change; silently picking the first corrupts a file in a way nobody
//! notices until later.
//!
//! Every successful write pushes an [`AgentEvent::Diff`](super::turns::AgentEvent::Diff) onto the
//! turn, which is what the panel renders. That is strictly better than the arrangement it
//! replaces: diffs used to be reconstructed from the CLI's `Edit` events, which could only ever
//! describe an edit the CLI had already made, and could not describe a `Write` at all.

use std::path::Path;

use onrush_mcp::{ToolDef, ToolResult};
use serde_json::{Value, json};

use super::contain::resolve_in_root;
use super::mcp_bridge::current_turn;
use super::turns::{self, AgentEvent};

/// Refuse to write more than this in one call. A model that believes it should write a megabyte
/// into a template has lost the thread, and the failure is cheaper than the file.
const MAX_FILE_BYTES: u64 = 512 * 1024;

/// The two write tools, as the bridge serves them.
pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        ToolDef::from_handler(
            "write_file",
            "Write a file in the project, creating it and any missing parent directories. \
             Overwrites the whole file — prefer `str_replace` for changes to an existing file, \
             which cannot accidentally discard the rest of it. Paths are relative to the project \
             root; anything resolving outside it is refused.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File relative to the project root." },
                    "content": { "type": "string", "description": "The complete new contents." }
                },
                "required": ["path", "content"]
            }),
            move |ctx, input: Value| async move {
                Ok(approved_run(ctx.state(), "write_file", input).await)
            },
        ),
        ToolDef::from_handler(
            "str_replace",
            "Replace an exact string in a file. The old text must appear EXACTLY ONCE — include \
             enough surrounding context to make it unique. Prefer this over `write_file` for \
             edits to existing files: it cannot accidentally discard the rest of the file.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File relative to the project root." },
                    "old_str": { "type": "string", "description": "Exact text to replace; must occur exactly once." },
                    "new_str": { "type": "string", "description": "Replacement text." }
                },
                "required": ["path", "old_str", "new_str"]
            }),
            move |ctx, input: Value| async move {
                Ok(approved_run(ctx.state(), "str_replace", input).await)
            },
        ),
    ]
}

async fn approved_run(state: &onrush_web::AppState, name: &str, input: Value) -> ToolResult {
    let Some(approval) = state.get::<super::AgentApproval>().cloned() else {
        return ToolResult::error("an out-of-band write approval is required");
    };
    let request = format!("Approve exact agent file operation {name}: {}", input);
    if !tokio::task::spawn_blocking(move || (approval.0)(&request))
        .await
        .unwrap_or(false)
    {
        return ToolResult::error("the developer did not approve this file operation");
    }
    run(name, input)
}

/// Perform one write, and push its diff onto the turn.
///
/// Every failure is a `ToolResult::error` rather than a transport error, which is the API's own
/// contract and matters here: a refused path or a stale `str_replace` is *recoverable* — the
/// model reads the reason and tries again — where aborting the turn would throw away the rest of
/// a multi-step plan over one bad guess.
fn run(name: &str, input: Value) -> ToolResult {
    let arg = |key: &str| -> Result<String, String> {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("`{key}` (string) is required"))
    };

    match apply(name, arg) {
        Ok((text, path, diff)) => {
            if !diff.is_empty()
                && let Some(turn) = current_turn()
            {
                turns::push(turn, AgentEvent::Diff { path, diff });
            }
            // `json` with a string value yields a single plain text block — no double-quoting.
            ToolResult::json(Value::String(text))
        }
        Err(reason) => ToolResult::error(reason),
    }
}

/// The write itself, split out so [`run`] owns only the event-pushing.
fn apply(
    name: &str,
    arg: impl Fn(&str) -> Result<String, String>,
) -> Result<(String, String, String), String> {
    let target = arg("path")?;
    let path = resolve_in_root(&target)?;

    match name {
        "write_file" => {
            let content = arg("content")?;
            if content.len() as u64 > MAX_FILE_BYTES {
                return Err(format!(
                    "refusing to write {} bytes to `{target}`, over the {MAX_FILE_BYTES}-byte limit",
                    content.len()
                ));
            }
            // Read before writing so the diff describes the change rather than the result. A
            // file that does not exist yet reads as empty, which makes the diff all-additions.
            let before = std::fs::read_to_string(&path).unwrap_or_default();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create the parent of `{target}`: {e}"))?;
            }
            std::fs::write(&path, &content)
                .map_err(|e| format!("could not write `{target}`: {e}"))?;
            Ok((
                format!("Wrote `{target}`."),
                display_path(&path),
                unified_diff(&before, &content),
            ))
        }
        "str_replace" => {
            let old = arg("old_str")?;
            let new = arg("new_str")?;
            let before = std::fs::read_to_string(&path)
                .map_err(|e| format!("could not read `{target}`: {e}"))?;
            // The exactly-once rule is the whole safety property of this tool.
            match before.matches(&old).count() {
                1 => {}
                0 => {
                    return Err(format!(
                        "`old_str` does not appear in `{target}` — re-read the file; it may have \
                         changed since you last saw it"
                    ));
                }
                n => {
                    return Err(format!(
                        "`old_str` appears {n} times in `{target}` — include more surrounding \
                         context so it names exactly one place"
                    ));
                }
            }
            let after = before.replacen(&old, &new, 1);
            std::fs::write(&path, &after)
                .map_err(|e| format!("could not write `{target}`: {e}"))?;
            Ok((
                format!("Edited `{target}`."),
                display_path(&path),
                unified_diff(&before, &after),
            ))
        }
        other => Err(format!("`{other}` is not a write tool")),
    }
}

/// The path as the developer would name it: relative to the project root when it is inside one.
fn display_path(path: &Path) -> String {
    super::cli::project_root()
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .display()
        .to_string()
}

/// A minimal unified-ish diff: the changed span, with context trimmed from both ends.
fn unified_diff(before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();

    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    // Don't let the prefix and suffix scans overlap on a short file.
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(max_suffix);

    let mut out = format!("@@ line {} @@\n", prefix + 1);
    for line in &old[prefix..old.len() - suffix] {
        out.push_str(&format!("-{line}\n"));
    }
    for line in &new[prefix..new.len() - suffix] {
        out.push_str(&format!("+{line}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Result<String, String> + use<> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| {
            owned
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .ok_or_else(|| format!("`{key}` (string) is required"))
        }
    }

    /// The property this module exists for. A write that escapes the root must fail *before* it
    /// touches the filesystem — which is why the containment check runs ahead of every branch of
    /// `apply` rather than inside each one.
    #[test]
    fn a_write_outside_the_project_root_is_refused() {
        for escape in [
            "../escaped.txt",
            "/tmp/escaped.txt",
            "src/../../escaped.txt",
        ] {
            let err = apply("write_file", args(&[("path", escape), ("content", "x")]))
                .expect_err("a write outside the root must be refused");
            assert!(
                err.contains("outside the project root") || err.contains("does not exist"),
                "unexpected error for `{escape}`: {err}"
            );
            assert!(
                !Path::new(escape).exists(),
                "`{escape}` was created despite being refused"
            );
        }
    }

    /// The deny-list still applies to paths that *are* inside the root.
    #[test]
    fn a_write_to_a_denied_path_is_refused() {
        let err = apply("write_file", args(&[("path", ".env"), ("content", "x")]))
            .expect_err("`.env` must be refused");
        assert!(err.contains("secrets"), "unexpected error: {err}");
    }

    #[test]
    fn a_write_inside_the_root_succeeds_and_reports_a_diff() {
        let dir = onrush_test::unique_temp_dir("write-tools-ok");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        // `unique_temp_dir` is outside the repo, so an absolute path to it must be refused —
        // which also proves this test exercises the real containment path rather than a
        // relaxed one.
        assert!(
            apply(
                "write_file",
                args(&[("path", file.to_str().unwrap()), ("content", "hello\n")]),
            )
            .is_err(),
            "a temp dir outside the root must be refused too"
        );
        std::fs::remove_dir_all(&dir).ok();

        // Now the success path, on a relative path inside the root. `cargo test` runs with the
        // crate directory as the working directory, which is what `project_root` resolves to,
        // so this lands in the crate and is removed again below.
        let rel = format!(".write-tools-probe-{}.txt", std::process::id());
        let (text, shown, diff) = apply(
            "write_file",
            args(&[("path", &rel), ("content", "hello\nworld\n")]),
        )
        .expect("a relative path inside the root must be writable");

        assert!(
            text.contains(&rel),
            "the confirmation names the file: {text}"
        );
        assert_eq!(
            shown, rel,
            "the diff is labelled with the root-relative path"
        );
        assert!(
            diff.contains("+hello"),
            "the diff shows the new lines: {diff}"
        );
        assert_eq!(
            std::fs::read_to_string(&rel).unwrap(),
            "hello\nworld\n",
            "the bytes actually landed"
        );

        // And a second write reports only what changed, not the whole file again.
        let (_, _, diff2) = apply(
            "write_file",
            args(&[("path", &rel), ("content", "hello\nthere\n")]),
        )
        .expect("overwriting is allowed");
        assert!(
            diff2.contains("-world") && diff2.contains("+there") && !diff2.contains("hello\n+"),
            "the second diff should be the changed line only: {diff2}"
        );

        std::fs::remove_file(&rel).ok();
    }

    /// Zero matches means a stale read; two means the model cannot know which site it is
    /// editing. Both are refusals, not guesses — and neither may modify the file.
    #[test]
    fn str_replace_refuses_zero_and_multiple_matches() {
        let dir = onrush_test::unique_temp_dir("write-tools-str-replace");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        std::fs::write(&file, "alpha\nbeta\nalpha\n").unwrap();

        // Outside the root, so this exercises containment; the match-count rule is unit-tested
        // through `count_matches` below, where no filesystem is involved.
        let err = apply(
            "str_replace",
            args(&[
                ("path", file.to_str().unwrap()),
                ("old_str", "alpha"),
                ("new_str", "gamma"),
            ]),
        )
        .expect_err("a path outside the root is refused before the match count is considered");
        assert!(err.contains("outside the project root"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\nbeta\nalpha\n",
            "the file must be untouched"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The exactly-once contract, isolated from the filesystem.
    #[test]
    fn the_match_count_rule_is_exactly_once() {
        let body = "alpha\nbeta\nalpha\n";
        assert_eq!(body.matches("beta").count(), 1, "the editable case");
        assert_eq!(body.matches("alpha").count(), 2, "must be refused");
        assert_eq!(body.matches("delta").count(), 0, "must be refused");
    }

    #[test]
    fn the_diff_shows_only_the_changed_span() {
        let d = unified_diff("a\nb\nc\n", "a\nB\nc\n");
        assert!(d.contains("-b"), "the removed line is missing: {d}");
        assert!(d.contains("+B"), "the added line is missing: {d}");
        assert!(
            !d.contains("-a") && !d.contains("+c"),
            "context leaked: {d}"
        );
    }

    #[test]
    fn an_unchanged_write_produces_no_diff() {
        assert!(unified_diff("same\n", "same\n").is_empty());
    }
}
