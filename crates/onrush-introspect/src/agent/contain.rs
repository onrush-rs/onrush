//! The fence: resolve a path, prove it lands inside the project root, apply the deny-list.
//!
//! # Why a fence rather than a list
//!
//! A deny-list stops what it names. This asks where a path *actually lands* — canonicalizing it
//! first — so it also refuses the spellings nobody enumerated: a `..` chain, a bare absolute
//! path, a symlink pointing out of the tree. That is the property the deleted `fs_tools` had,
//! and this is its code, recovered unchanged.
//!
//! It matters more for this agent than it would for a general coding one, because this one
//! ingests untrusted input **by design**: `dom_snapshot` and `read_console` feed live page
//! content into the model, so a developer looking at a page that renders attacker-controlled
//! data has an injection path into something that can write files.
//!
//! # Where it is applied
//!
//! Only to the tools onrush executes itself — [`super::write_tools`], served over the MCP
//! bridge. Claude Code's built-in `Read`/`Grep`/`Glob` stay enabled and are *not* checked here,
//! because nothing in this process sees them; that half is contained by the CLI's own workspace
//! default plus the `permissions.deny` rules, which `super::cli`'s module doc is careful to
//! describe as a third-party property rather than one this repo enforces.
//!
//! Two other placements were tried and rejected — a `PreToolUse` hook (does not fire under
//! `--output-format stream-json`, so it would have been a control that silently never ran) and
//! serving every file tool over MCP (`--tools ""` degrades the model into narrating tool calls
//! instead of making them). [`super::write_tools`] records both measurements.
//!
//! # What this is not
//!
//! It is not a sandbox. It governs the tools onrush runs, so it defends against an agent that
//! has been talked into wandering — not against a hostile process on the developer's machine,
//! which has the filesystem anyway.

use std::path::{Component, Path, PathBuf};

use super::cli::project_root;

/// Resolve `supplied` and prove it lands inside the project root, then apply the deny-list.
///
/// Recovered from the deleted `fs_tools`, unchanged in behaviour: this is the fence, and it was
/// already reviewed once.
pub(crate) fn resolve_in_root(supplied: &str) -> Result<PathBuf, String> {
    let root = project_root().ok_or_else(|| {
        "onrush could not determine its project root, so it cannot prove this path is inside it"
            .to_string()
    })?;

    let candidate = {
        let p = Path::new(supplied);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        }
    };

    let resolved = match candidate.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            // Not yet on disk — a `Write` creating something new, possibly several directories
            // deep. Canonicalize the nearest ancestor that *does* exist (walking ancestors
            // always terminates at the filesystem root, which exists) and re-attach the rest.
            // An ancestor that escapes the root is caught by the containment check below,
            // exactly as an existing path would be.
            let existing = candidate
                .ancestors()
                .find(|a| a.exists())
                .ok_or_else(|| format!("`{supplied}` cannot be resolved"))?;
            let tail = candidate
                .strip_prefix(existing)
                .expect("an ancestor is always a prefix");
            // The tail is the part that does not exist yet, so it cannot be canonicalized —
            // which means a `..` inside it cannot be resolved honestly, only textually. Textual
            // resolution is exactly the trick canonicalization exists to defeat, so it is
            // refused instead.
            if tail
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err(format!(
                    "`{supplied}` uses `..` or `.` in a path that does not exist yet — spell out \
                     the real path instead"
                ));
            }
            let existing = existing
                .canonicalize()
                .map_err(|_| format!("`{supplied}` cannot be resolved"))?;
            existing.join(tail)
        }
    };

    if !resolved.starts_with(root) {
        return Err(format!(
            "`{supplied}` resolves outside the project root and is not accessible"
        ));
    }
    let relative = resolved.strip_prefix(root).unwrap_or(&resolved);
    if let Some(reason) = is_denied(relative) {
        return Err(format!("`{supplied}`: {reason}"));
    }
    Ok(resolved)
}

/// Paths that are inside the root but still off-limits.
fn is_denied(relative: &Path) -> Option<&'static str> {
    for component in relative.components() {
        // Case-folded: macOS and Windows filesystems are case-insensitive by default, so
        // `.ENV.local` and `.env.local` are the same file there — a deny list that compares
        // exactly would wave the bypass spelling through. On Linux this over-blocks a
        // hypothetical `.GIT` directory, which nobody has and nothing needs.
        let part = component.as_os_str().to_string_lossy().to_lowercase();
        if part == ".git" {
            return Some("`.git` is off limits — rewriting repository history is not an edit");
        }
        if part == "target" {
            return Some("`target` is build output, not source");
        }
        if part.starts_with(".env") {
            return Some("`.env*` files hold secrets and are off limits");
        }
        if part.ends_with(".db") || part.ends_with(".sqlite") || part.ends_with(".sqlite3") {
            return Some("database files are off limits — use `execute_sql` to read data");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The core containment property, in the three shapes it actually shows up in. Carried over
    /// from `fs_tools` unchanged — the fence is the same fence.
    #[test]
    fn paths_outside_the_project_root_are_refused() {
        for escape in [
            "../../etc/passwd",
            "/etc/passwd",
            "templates/../../../etc/passwd",
        ] {
            let err = resolve_in_root(escape)
                .expect_err(&format!("`{escape}` must not resolve inside the root"));
            assert!(
                err.contains("outside the project root") || err.contains("does not exist"),
                "unexpected error for `{escape}`: {err}"
            );
        }
    }

    #[test]
    fn a_path_inside_the_root_resolves() {
        assert!(resolve_in_root("Cargo.toml").is_ok());
    }

    /// A new file several directories deep must resolve (that is what creating a template needs),
    /// while a `..` hidden in the not-yet-existing tail must not.
    #[test]
    fn a_nested_not_yet_existing_path_resolves_but_dotdot_in_the_tail_does_not() {
        let ok = resolve_in_root("templates/brand-new-dir/deeper/new.html");
        assert!(ok.is_ok(), "nested new paths must be creatable: {ok:?}");

        let err = resolve_in_root("templates/brand-new-dir/../../../etc/passwd")
            .expect_err("a `..` in a non-existing tail must be refused");
        assert!(
            err.contains("does not exist yet") || err.contains("outside the project root"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn denied_paths_are_refused_even_inside_the_root() {
        for (path, expect) in [
            (".git/config", "history"),
            ("target/debug/foo", "build output"),
            (".env.local", "secrets"),
            ("rush.db", "database"),
        ] {
            let reason =
                is_denied(Path::new(path)).unwrap_or_else(|| panic!("`{path}` should be denied"));
            assert!(
                reason.contains(expect),
                "`{path}` denied for the wrong reason: {reason}"
            );
        }
    }

    /// On macOS/Windows `.ENV.local` IS `.env.local`, and an exact-match list would let the
    /// uppercase spelling through to the same file.
    #[test]
    fn the_deny_list_is_case_insensitive() {
        for path in [".ENV.local", ".Git/config", "TARGET/debug/x", "Rush.DB"] {
            assert!(
                is_denied(Path::new(path)).is_some(),
                "`{path}` should be denied — case must not be a bypass"
            );
        }
    }

    #[test]
    fn ordinary_source_paths_are_not_denied() {
        for path in ["templates/home.html", "src/lib.rs", "static/app.css"] {
            assert!(
                is_denied(Path::new(path)).is_none(),
                "`{path}` should be allowed"
            );
        }
    }
}
