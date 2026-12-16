//! Decoding the CLI's `--output-format stream-json` stdout into [`AgentEvent`]s.
//!
//! # One rule above all: never fail on an unknown line
//!
//! In a real developer's environment the stream is mostly *not* the events this module cares
//! about. A baseline run measured 9 `hook_started`, 8 `hook_response`, 8 `thinking_tokens` and a
//! `rate_limit_event` against 2 `assistant` events and 1 `result` — all of it sourced from the
//! developer's own settings and plugins, all of it liable to change on the next `claude`
//! upgrade. So an unrecognised line is a `tracing::debug!` and nothing else, and an unparseable
//! one likewise. A dev tool that broke because the CLI added an event type would be worse than
//! one that occasionally renders nothing.
//!
//! (`--setting-sources ""` removes most of that noise at the source — see [`super::cli::argv`] —
//! but the rule stands regardless, because the CLI's *own* vocabulary grows too.)
//!
//! # What is deliberately dropped
//!
//! * **`thinking` blocks and `thinking_delta`/`signature_delta` frames.** They arrive on the same
//!   path as visible text; rendering them would put raw chain-of-thought and base64 signatures in
//!   the panel as if the model had said them.
//! * **`text` blocks on `assistant` events.** With `--include-partial-messages` the same text has
//!   already been streamed as `text_delta` frames; emitting both duplicates every reply.
//! * **`input_json_delta`.** The tool's arguments arrive complete on the `assistant` event; the
//!   partial JSON is only useful for rendering a tool call as it is typed, which the chip does
//!   not do.
//!
//! # The `Edit`/`Write` diff path is currently unreachable
//!
//! Read the section below as history rather than as live behaviour: `--tools` no longer grants
//! `Edit` or `Write`, because writes go through onrush's own MCP tools so that project-root
//! containment is enforced by this repo's code (see [`super::write_tools`]). Diffs therefore
//! arrive from [`super::write_tools`] pushing them directly, and nothing here fires.
//!
//! It is kept, rather than deleted, because it is the decoder for a CLI-side edit and the grant
//! is one line in `cli`: if `Edit` is ever granted again — for a workspace onrush does not own,
//! say — this is what renders it, and re-deriving it from the CLI's event shapes would be the
//! expensive part. Its tests still pass because they feed the decoder directly.
//!
//! # Why the diff comes from the tool *result*
//!
//! The obvious source for an `Edit` diff is the `old_string`/`new_string` on the request. The
//! result is strictly better: it carries `structuredPatch`, the CLI's own computed hunk list with
//! real line numbers and context, and it only exists once the edit actually applied. Building
//! from the request would render a diff for an edit that then failed — a diff of something that
//! never happened. The request-side reconstruction survives as a fallback for the day
//! `structuredPatch` is absent.

use std::collections::HashMap;

use serde_json::Value;

use super::agent_loop::summarize;
use super::cli::MCP_SERVER_NAME;
use super::turns::AgentEvent;

/// A tool call we have seen requested but not yet answered.
struct Pending {
    /// The raw CLI name (`Edit`, `mcp__onrush__inspect_element`), not the display name.
    name: String,
    /// The arguments, kept so a missing `structuredPatch` can still produce a diff.
    input: Value,
}

/// Line-by-line decoder for one turn's stdout. Stateful because a `tool_result` names only a
/// `tool_use_id`, so the tool's name and arguments have to be remembered from the request.
pub(crate) struct Decoder {
    pending: HashMap<String, Pending>,
    /// Set once a `Done` or `Error` has been emitted, so the driver can tell "the CLI finished"
    /// from "the CLI died without saying anything", which need different reports.
    pub(crate) finished: bool,
    /// Set when continuing is pointless — today only a failed MCP handshake. The driver kills
    /// the child rather than letting it answer without the tools it was supposed to have.
    pub(crate) abort: bool,
}

impl Decoder {
    pub(crate) fn new() -> Self {
        Decoder {
            pending: HashMap::new(),
            finished: false,
            abort: false,
        }
    }

    /// Decode one line of stdout. Returns the events it produced, in order.
    pub(crate) fn line(&mut self, raw: &str) -> Vec<AgentEvent> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Vec::new();
        }
        match serde_json::from_str::<Value>(raw) {
            Ok(value) => self.event(&value),
            Err(e) => {
                tracing::debug!(error = %e, line = %truncate(raw, 200), "unparseable dev-agent CLI line");
                Vec::new()
            }
        }
    }

    fn event(&mut self, v: &Value) -> Vec<AgentEvent> {
        match v.get("type").and_then(Value::as_str) {
            Some("stream_event") => self.stream_event(v),
            Some("assistant") => self.assistant(v),
            Some("user") => self.user(v),
            Some("system") => self.system(v),
            Some("result") => self.result(v),
            other => {
                tracing::debug!(event = ?other, "ignoring unknown dev-agent CLI event");
                Vec::new()
            }
        }
    }

    /// Partial-message frames. The only one that reaches the panel is `text_delta` — and note
    /// that `index` lives on the *event*, not the delta, which is why nothing here reads it.
    fn stream_event(&mut self, v: &Value) -> Vec<AgentEvent> {
        let inner = &v["event"];
        if inner.get("type").and_then(Value::as_str) != Some("content_block_delta") {
            return Vec::new();
        }
        let delta = &inner["delta"];
        if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
            return Vec::new();
        }
        match delta.get("text").and_then(Value::as_str) {
            Some(text) if !text.is_empty() => vec![AgentEvent::Text {
                text: text.to_string(),
            }],
            _ => Vec::new(),
        }
    }

    /// An assistant message. Each event carries exactly one content block (verified across every
    /// recorded transcript) — thinking, tool_use and text each arrive as their own event with the
    /// same message id — but this iterates anyway rather than depending on that.
    fn assistant(&mut self, v: &Value) -> Vec<AgentEvent> {
        let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                // text is already streamed as deltas; thinking is not for the panel.
                continue;
            }
            let (Some(id), Some(name)) = (
                block.get("id").and_then(Value::as_str),
                block.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            let input = block.get("input").cloned().unwrap_or(Value::Null);
            out.push(AgentEvent::ToolStart {
                name: display_name(name),
                args: summarize(&chip_input(name, &input)),
            });
            self.pending.insert(
                id.to_string(),
                Pending {
                    name: name.to_string(),
                    input,
                },
            );
        }
        out
    }

    /// A tool result, which the CLI delivers as a synthetic `user` message.
    fn user(&mut self, v: &Value) -> Vec<AgentEvent> {
        let Some(blocks) = v.pointer("/message/content").and_then(Value::as_array) else {
            return Vec::new();
        };
        // The richer, non-standard sibling: `structuredPatch` for `Edit`, `{type:"create", …}`
        // for `Write`. Absent for tools that produce neither.
        let result = v.get("tool_use_result");
        let mut out = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                continue;
            };
            // `is_error` is ABSENT on success, not `false`, so a missing key means ok.
            let ok = !block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(pending) = self.pending.remove(id) else {
                tracing::debug!(%id, "tool result for an unseen tool call");
                continue;
            };
            if ok
                && pending.name == "Edit"
                && let Some(diff) = edit_diff(&pending.input, result)
            {
                out.push(diff);
            }
            out.push(AgentEvent::ToolEnd {
                name: display_name(&pending.name),
                ok,
            });
        }
        out
    }

    /// `system` events. Only `init` matters; the rest (`hook_started`, `hook_response`,
    /// `status`, `thinking_tokens`, …) are the developer's environment talking to itself.
    fn system(&mut self, v: &Value) -> Vec<AgentEvent> {
        if v.get("subtype").and_then(Value::as_str) != Some("init") {
            return Vec::new();
        }
        // Whether the MCP bridge came up. A bridge that never connects is invisible otherwise:
        // the run still exits 0 and the model still answers, just with no introspection and no
        // browser tools, confidently and wrongly.
        //
        // **Only an explicit `"failed"` is acted on**, and that restriction is the result of a
        // live measurement rather than caution. `init` is emitted *before* the MCP handshake
        // resolves: against a mock server that went on to complete `initialize`,
        // `notifications/initialized`, `tools/list` and a successful `tools/call`, this event
        // still reported `status: "pending"` and listed only the five built-in tools. Treating
        // anything-but-connected as a failure would therefore have aborted every healthy turn.
        // The reliable check is elsewhere — [`super::mcp_bridge::was_contacted`], which the
        // driver consults before letting a turn finish, because the CLI always handshakes with
        // a configured server whether or not the model ends up calling a tool.
        let failed = v
            .get("mcp_servers")
            .and_then(Value::as_array)
            .is_some_and(|list| {
                list.iter().any(|s| {
                    s.get("name").and_then(Value::as_str) == Some(MCP_SERVER_NAME)
                        && s.get("status").and_then(Value::as_str) == Some("failed")
                })
            });
        if !failed {
            return Vec::new();
        }
        self.finished = true;
        self.abort = true;
        vec![AgentEvent::Error {
            message: bridge_unreachable(),
        }]
    }

    /// The terminal event. `subtype` is the success signal, **not** `stop_reason`: a budget stop
    /// reports `stop_reason: "end_turn"` while being a failure.
    fn result(&mut self, v: &Value) -> Vec<AgentEvent> {
        self.finished = true;
        let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
        if subtype == "success" {
            let stop = v
                .get("stop_reason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn")
                .to_string();
            // A refusal is a successful run whose answer is "no". Reported as its own event so
            // the developer knows the model declined rather than hunting for a bug.
            if stop == "refusal" {
                return vec![
                    AgentEvent::Refusal { category: None },
                    AgentEvent::Done { stop_reason: stop },
                ];
            }
            return vec![AgentEvent::Done { stop_reason: stop }];
        }

        let errors: Vec<&str> = v
            .get("errors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut message = if errors.is_empty() {
            format!("the agent CLI stopped: {subtype}")
        } else {
            errors.join("; ")
        };
        // The two failures a developer will actually hit, each with the one sentence that turns
        // the CLI's message into an action.
        if subtype == "error_max_budget_usd" {
            message.push_str(" — raise `ONRUSH_AGENT_MAX_USD` and send again");
        } else if is_session_gone(&message) {
            // Ordered ahead of the `Error` deliberately: the overlay ends the turn on `error`,
            // so a reset that arrived afterwards would be handled with the panel already
            // finished — and this event is the *only* thing that makes the failure recoverable.
            return vec![
                AgentEvent::SessionReset,
                AgentEvent::Error {
                    message: session_gone_message(),
                },
            ];
        }
        vec![AgentEvent::Error { message }]
    }
}

/// Does this failure mean the session id the overlay is holding names nothing?
///
/// Matched on the CLI's own text because there is no machine-readable signal for it: the
/// condition arrives as `error_during_execution` (which covers plenty of other things) with the
/// detail only in prose. Shared with the driver, which sees the same sentence on **stderr** when
/// `--resume` fails before any `result` event is written at all.
pub(crate) fn is_session_gone(message: &str) -> bool {
    message.contains("No conversation found with session ID")
}

/// What to say — and it has to be paired with an [`AgentEvent::SessionReset`], because telling
/// a developer to "start a new conversation" in a panel with no way to start one is how this
/// state became permanent in the first place.
pub(crate) fn session_gone_message() -> String {
    "this conversation is no longer in Claude Code's session store (it was pruned, the store was \
     cleared, or this tab's saved session belongs to a different project served on the same \
     address). The panel has forgotten it — send again to start a fresh conversation."
        .to_string()
}

/// What to say when the CLI could not reach the app's own MCP bridge. Shared between the early
/// `init` signal and the reliable end-of-turn one so a developer sees one wording, not two.
pub(crate) fn bridge_unreachable() -> String {
    "the agent could not reach this app's MCP bridge, so it had no introspection tools and no \
     browser tools — anything it said about the running app was inferred from source rather \
     than observed. The bridge is this app serving itself at the address it advertises, so \
     check `RUSH_HOST`/`PORT` if the dev server is reachable at a different address than it \
     reports."
        .to_string()
}

/// The name shown on a tool chip. Bridge tools reach the model as `mcp__onrush__inspect_element`
/// but the developer knows them as `inspect_element`, and the prefix is three quarters of the
/// width of a chip.
fn display_name(name: &str) -> String {
    let prefix = format!("mcp__{MCP_SERVER_NAME}__");
    name.strip_prefix(&prefix).unwrap_or(name).to_string()
}

/// The arguments as the chip should show them.
///
/// Only `Write` is special, and deliberately so: its `content` is the entire new file, which
/// `summarize` would render as sixty characters of the top of it — the least informative sixty
/// characters available. A byte count is honest about what happened. It gets no diff either: we
/// learn of a `Write` only once it is decided, so any "before" is a guess, and a fabricated diff
/// is worse than none.
fn chip_input(name: &str, input: &Value) -> Value {
    if name != "Write" {
        return input.clone();
    }
    let path = input
        .get("file_path")
        .and_then(Value::as_str)
        .unwrap_or("(unknown)");
    let bytes = input
        .get("content")
        .and_then(Value::as_str)
        .map_or(0, str::len);
    serde_json::json!({ "file_path": display_path(path), "bytes": bytes })
}

/// Build the [`AgentEvent::Diff`] for a successful `Edit`, preferring the CLI's own patch.
fn edit_diff(input: &Value, result: Option<&Value>) -> Option<AgentEvent> {
    let path = result
        .and_then(|r| r.get("filePath"))
        .and_then(Value::as_str)
        .or_else(|| input.get("file_path").and_then(Value::as_str))
        .unwrap_or("(unknown)");

    let diff = result
        .and_then(|r| r.get("structuredPatch"))
        .and_then(Value::as_array)
        .filter(|hunks| !hunks.is_empty())
        .map(|hunks| render_patch(hunks))
        .or_else(|| {
            // No patch on the result — reconstruct from the request. Salvaged from the deleted
            // `fs_tools`, whose `str_replace` produced exactly this shape.
            let old = input.get("old_string").and_then(Value::as_str)?;
            let new = input.get("new_string").and_then(Value::as_str)?;
            Some(unified_diff(old, new))
        })
        .filter(|d| !d.is_empty())?;

    Some(AgentEvent::Diff {
        path: display_path(path),
        diff,
    })
}

/// Render the CLI's `structuredPatch` hunks as ordinary unified-diff text. The `lines` already
/// carry their ` `/`-`/`+` prefixes; only the `@@` headers have to be reassembled.
fn render_patch(hunks: &[Value]) -> String {
    let mut out = String::new();
    for hunk in hunks {
        let n = |key: &str| hunk.get(key).and_then(Value::as_u64).unwrap_or(0);
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            n("oldStart"),
            n("oldLines"),
            n("newStart"),
            n("newLines")
        ));
        if let Some(lines) = hunk.get("lines").and_then(Value::as_array) {
            for line in lines.iter().filter_map(Value::as_str) {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// A line-oriented diff, reduced to the changed region.
///
/// Not an LCS — it trims the common prefix and suffix and prints what is left as one `-`/`+`
/// hunk, which for the edits an agent makes (a replaced attribute, an added block) is the same
/// answer a real diff would give, and for a wholesale rewrite is an honest "all of it changed".
/// Salvaged from the deleted `fs_tools` rather than replaced by a diff crate: it is now only a
/// fallback for when the CLI hands us no `structuredPatch`, which is not enough reason to add a
/// dependency to a workspace whose `deny.toml` gates every one of them.
fn unified_diff(before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();

    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    // Don't let the prefix and suffix scans overlap on a short input.
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(max_suffix);

    let mut out = String::new();
    let removed = &old[prefix..old.len() - suffix];
    let added = &new[prefix..new.len() - suffix];
    out.push_str(&format!("@@ line {} @@\n", prefix + 1));
    for line in removed {
        out.push_str(&format!("-{line}\n"));
    }
    for line in added {
        out.push_str(&format!("+{line}\n"));
    }
    out
}

/// A path as the developer should read it: relative to the project root when it is inside one.
/// The CLI reports absolute paths, and an absolute path in a diff header is mostly the
/// developer's home directory repeated on every line.
fn display_path(path: &str) -> String {
    super::cli::project_root()
        .and_then(|root| std::path::Path::new(path).strip_prefix(root).ok())
        .map(|rel| rel.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kinds(events: &[AgentEvent]) -> Vec<&'static str> {
        events
            .iter()
            .map(|e| match e {
                AgentEvent::Text { .. } => "text",
                AgentEvent::ToolStart { .. } => "tool_start",
                AgentEvent::ToolEnd { .. } => "tool_end",
                AgentEvent::Diff { .. } => "diff",
                AgentEvent::BrowserTool { .. } => "browser_tool",
                AgentEvent::Refusal { .. } => "refusal",
                AgentEvent::SessionReset => "session_reset",
                AgentEvent::Done { .. } => "done",
                AgentEvent::Error { .. } => "error",
            })
            .collect()
    }

    fn init(status: &str) -> String {
        json!({
            "type": "system", "subtype": "init", "session_id": "s",
            "mcp_servers": [{ "name": "onrush", "status": status }],
        })
        .to_string()
    }

    /// The rule the whole module hangs on: everything unrecognised is skipped, and nothing is
    /// fatal. Half of a real stream is made of these.
    #[test]
    fn unknown_and_unparseable_lines_are_skipped() {
        let mut d = Decoder::new();
        for line in [
            r#"{"type":"system","subtype":"hook_response","output":"banner"}"#,
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":1}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
            r#"{"type":"something_invented_next_year"}"#,
            "not json at all",
            "",
            "{",
        ] {
            assert!(d.line(line).is_empty(), "`{line}` produced events");
        }
        assert!(!d.finished && !d.abort);
    }

    /// Text streams from `text_delta` frames only. `thinking_delta` and `signature_delta` ride
    /// the same path and would put chain-of-thought and base64 in the panel.
    #[test]
    fn only_text_deltas_become_visible_text() {
        let mut d = Decoder::new();
        let frame = |delta: Value| {
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":delta}})
                .to_string()
        };
        assert!(
            d.line(&frame(json!({"type":"thinking_delta","thinking":"hmm"})))
                .is_empty()
        );
        assert!(
            d.line(&frame(json!({"type":"signature_delta","signature":"Erc"})))
                .is_empty()
        );
        assert!(
            d.line(&frame(
                json!({"type":"input_json_delta","partial_json":"{"})
            ))
            .is_empty()
        );
        let out = d.line(&frame(json!({"type":"text_delta","text":"DONE."})));
        assert_eq!(kinds(&out), ["text"]);
    }

    /// Assistant `text` blocks must NOT become text: with `--include-partial-messages` the same
    /// bytes already arrived as deltas, and emitting both duplicates every reply.
    #[test]
    fn assistant_text_and_thinking_blocks_are_not_re_emitted() {
        let mut d = Decoder::new();
        for block in [
            json!({"type":"text","text":"OK."}),
            json!({"type":"thinking","thinking":"...","signature":"Erc"}),
        ] {
            let line = json!({"type":"assistant","message":{"content":[block]}}).to_string();
            assert!(d.line(&line).is_empty());
        }
    }

    /// A tool call, start to end, including the `is_error`-is-absent-on-success rule.
    #[test]
    fn a_tool_call_produces_a_start_and_an_end() {
        let mut d = Decoder::new();
        let start = json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"tu_1","name":"Read","input":{"file_path":"/tmp/x"}}]}});
        assert_eq!(kinds(&d.line(&start.to_string())), ["tool_start"]);

        let ok = json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"tu_1","content":"1\thello"}]}});
        let out = d.line(&ok.to_string());
        assert_eq!(kinds(&out), ["tool_end"]);
        assert!(matches!(&out[0], AgentEvent::ToolEnd { name, ok } if name == "Read" && *ok));
    }

    #[test]
    fn a_failed_tool_result_is_reported_as_not_ok() {
        let mut d = Decoder::new();
        d.line(
            &json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tu_1","name":"Read","input":{}}]}})
            .to_string(),
        );
        let out = d.line(
            &json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"tu_1","is_error":true,
                 "content":"<tool_use_error>File is in a directory that is denied by your permission settings.</tool_use_error>"}]}})
            .to_string(),
        );
        assert!(matches!(&out[0], AgentEvent::ToolEnd { ok, .. } if !*ok));
    }

    /// Bridge tools are shown by their bare name — the `mcp__onrush__` prefix is three quarters
    /// of a chip's width and tells the developer nothing.
    #[test]
    fn bridge_tools_lose_their_mcp_prefix_on_screen() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tu_1","name":"mcp__onrush__inspect_element",
                 "input":{"selector":"#save"}}]}})
            .to_string(),
        );
        assert!(matches!(&out[0], AgentEvent::ToolStart { name, .. } if name == "inspect_element"));
    }

    /// The diff comes from the result's `structuredPatch`, and only after the edit applied.
    #[test]
    fn an_edit_diff_is_built_from_the_cli_patch() {
        let mut d = Decoder::new();
        d.line(
            &json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tu_1","name":"Edit",
                 "input":{"file_path":"/p/hello.txt","old_string":"line two","new_string":"line 2"}}]}})
            .to_string(),
        );
        let out = d.line(
            &json!({"type":"user",
                    "message":{"content":[{"type":"tool_result","tool_use_id":"tu_1",
                                           "content":"updated successfully"}]},
                    "tool_use_result":{"filePath":"/p/hello.txt",
                        "structuredPatch":[{"oldStart":1,"oldLines":2,"newStart":1,"newLines":2,
                                            "lines":[" hello"," -line two","+line 2"]}]}})
            .to_string(),
        );
        assert_eq!(kinds(&out), ["diff", "tool_end"]);
        match &out[0] {
            AgentEvent::Diff { path, diff } => {
                assert!(path.ends_with("hello.txt"), "got {path}");
                assert!(diff.starts_with("@@ -1,2 +1,2 @@"), "got {diff}");
                assert!(diff.contains("+line 2"), "got {diff}");
            }
            other => panic!("expected a diff, got {other:?}"),
        }
    }

    /// …and falls back to the request when the CLI supplies no patch, so an older or newer CLI
    /// still shows the developer what changed.
    #[test]
    fn an_edit_without_a_patch_falls_back_to_the_request() {
        let mut d = Decoder::new();
        d.line(
            &json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tu_1","name":"Edit",
                 "input":{"file_path":"/p/a.txt","old_string":"one\ntwo\n","new_string":"one\nTWO\n"}}]}})
            .to_string(),
        );
        let out = d.line(
            &json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"tu_1","content":"ok"}]}})
            .to_string(),
        );
        assert_eq!(kinds(&out), ["diff", "tool_end"]);
        match &out[0] {
            AgentEvent::Diff { diff, .. } => {
                assert!(diff.contains("-two"), "got {diff}");
                assert!(diff.contains("+TWO"), "got {diff}");
            }
            other => panic!("expected a diff, got {other:?}"),
        }
    }

    /// A failed edit produces no diff — a diff of an edit that did not happen is a lie.
    #[test]
    fn a_failed_edit_shows_no_diff() {
        let mut d = Decoder::new();
        d.line(
            &json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tu_1","name":"Edit",
                 "input":{"file_path":"/p/a.txt","old_string":"x","new_string":"y"}}]}})
            .to_string(),
        );
        let out = d.line(
            &json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"tu_1","is_error":true,"content":"not found"}]}})
            .to_string(),
        );
        assert_eq!(kinds(&out), ["tool_end"]);
    }

    /// `Write` gets a byte count, never a diff — see [`chip_input`].
    #[test]
    fn a_write_is_summarized_by_size_and_never_diffed() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"tu_1","name":"Write",
                 "input":{"file_path":"/p/notes.md","content":"hello notes"}}]}})
            .to_string(),
        );
        match &out[0] {
            AgentEvent::ToolStart { name, args } => {
                assert_eq!(name, "Write");
                assert!(args.contains("bytes: 11"), "got {args}");
                assert!(!args.contains("hello notes"), "got {args}");
            }
            other => panic!("expected a tool start, got {other:?}"),
        }
        let out = d.line(
            &json!({"type":"user",
                    "message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":"ok"}]},
                    "tool_use_result":{"type":"create","filePath":"/p/notes.md",
                                       "content":"hello notes","structuredPatch":[]}})
            .to_string(),
        );
        assert_eq!(kinds(&out), ["tool_end"]);
    }

    #[test]
    fn a_successful_result_finishes_the_turn() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"result","subtype":"success","is_error":false,
                    "stop_reason":"end_turn","result":"OK."})
            .to_string(),
        );
        assert_eq!(kinds(&out), ["done"]);
        assert!(d.finished);
        assert!(!d.abort);
    }

    /// `stop_reason` is `end_turn` on a budget stop, so keying off it would call a failure a
    /// success. `subtype` is the signal.
    #[test]
    fn a_budget_stop_is_an_error_despite_its_stop_reason() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"result","subtype":"error_max_budget_usd","is_error":true,
                    "stop_reason":"end_turn","errors":["Reached maximum budget ($0.001)"]})
            .to_string(),
        );
        assert_eq!(kinds(&out), ["error"]);
        match &out[0] {
            AgentEvent::Error { message } => {
                assert!(message.contains("Reached maximum budget"), "got {message}");
                assert!(message.contains("ONRUSH_AGENT_MAX_USD"), "got {message}");
            }
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(d.finished);
    }

    /// A session Claude Code no longer has must be **recoverable**, not merely explained.
    ///
    /// The overlay persists the session id synchronously on the first message and nothing ever
    /// cleared it, so an id that named nothing made `--resume` fail identically on every future
    /// message — permanently, with no in-app way out (the panel's old advice, "start a new
    /// conversation", named an affordance that did not exist). The reset event is what makes
    /// the next message work, and it must come *before* the error, which is what ends the turn
    /// in the panel.
    #[test]
    fn a_stale_session_is_cleared_before_the_error_that_explains_it() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"result","subtype":"error_during_execution","is_error":true,
                    "errors":["No conversation found with session ID: 8b742024-f8f6-47a1-8288-6d09df3cbe11"]})
            .to_string(),
        );
        assert_eq!(
            kinds(&out),
            ["session_reset", "error"],
            "the reset has to reach the overlay before the event that finishes the turn: {out:?}"
        );
        match &out[1] {
            AgentEvent::Error { message } => assert!(
                message.contains("send again"),
                "the developer needs an action that now actually works: {message}"
            ),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    /// An explicitly failed bridge means no introspection and no browser, and the run would
    /// otherwise exit 0 with a confident answer built on neither.
    #[test]
    fn an_explicitly_failed_bridge_aborts_the_turn() {
        let mut d = Decoder::new();
        let out = d.line(&init("failed"));
        assert_eq!(kinds(&out), ["error"]);
        assert!(
            d.abort,
            "the driver must kill the child rather than let it answer"
        );
        assert!(d.finished);
    }

    /// **The regression this pins is one that shipped for about an hour.** `init` is emitted
    /// before the MCP handshake resolves: measured against a live mock that went on to serve
    /// `initialize`, `tools/list` and a successful `tools/call`, this event still said
    /// `"pending"`. Aborting on anything-but-connected would kill every healthy turn. Only
    /// `"failed"` is actionable here; the reliable check is
    /// [`super::super::mcp_bridge::was_contacted`], at the other end of the turn.
    #[test]
    fn a_pending_bridge_is_not_treated_as_a_failure() {
        for status in ["pending", "connected", "connecting", "needs-auth"] {
            let mut d = Decoder::new();
            assert!(
                d.line(&init(status)).is_empty(),
                "`{status}` must not produce an event"
            );
            assert!(!d.abort, "`{status}` must not abort the turn");
        }
    }

    #[test]
    fn a_refusal_is_reported_before_the_turn_ends() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"result","subtype":"success","stop_reason":"refusal"}).to_string(),
        );
        assert_eq!(kinds(&out), ["refusal", "done"]);
    }

    /// One real turn, decoded end to end — every row of the mapping table in the order a
    /// developer's machine actually produces them.
    ///
    /// The lines are the shapes recorded off Claude Code 2.1.220 rather than shapes invented to
    /// suit the decoder, and that distinction is the point of this test: the per-row tests above
    /// each feed one hand-built line, so they would all keep passing if the CLI's real framing
    /// were subtly different from what this module assumes. Three details here are only visible
    /// in a whole transcript:
    ///
    /// * the noise ratio — hooks, `thinking_tokens` and `rate_limit_event` outnumber the events
    ///   that matter, so "skip unknown" is the common path, not the exceptional one;
    /// * `index` on the *event* rather than on the delta, which is where a plausible-looking
    ///   decoder rewrite would go wrong;
    /// * **a `hook_response` arriving after the terminal `result`** — the decoder must not treat
    ///   `result` as end-of-stream, and the driver must drain stdout to EOF.
    #[test]
    fn a_whole_recorded_turn_decodes_to_the_documented_sequence() {
        let mut d = Decoder::new();
        let mut kinds_seen: Vec<&'static str> = Vec::new();
        for line in RECORDED_TURN {
            kinds_seen.extend(kinds(&d.line(line)));
        }
        assert_eq!(
            kinds_seen,
            [
                // `--include-partial-messages` text, two frames of it.
                "text",
                "text", //
                // Read: announced, then answered.
                "tool_start",
                "tool_end", //
                // Edit: announced, then the CLI's own patch, then answered. The diff comes
                // BEFORE the end so the panel can render it against the chip it belongs to.
                "tool_start",
                "diff",
                "tool_end", //
                // The closing sentence, then the terminal event.
                "text",
                "done",
            ],
            "the recorded transcript must map exactly onto the documented event table"
        );
        assert!(d.finished, "the `result` line ends the turn");
        assert!(!d.abort, "a healthy turn is never killed");
    }

    /// The lines above, verbatim in shape (ids, uuids and timings shortened). Held as a constant
    /// so a future CLI upgrade can be diffed against it rather than re-derived.
    const RECORDED_TURN: &[&str] = &[
        // The developer's own settings talking to themselves. All of this is skipped.
        r#"{"type":"system","subtype":"hook_started","hook_name":"SessionStart:startup","hook_event":"SessionStart","uuid":"u1","session_id":"s"}"#,
        r#"{"type":"system","subtype":"hook_response","hook_name":"SessionStart:startup","output":"plugin loaded\n","exit_code":0,"outcome":"success","uuid":"u2","session_id":"s"}"#,
        r#"{"type":"system","subtype":"init","cwd":"/p","session_id":"s","tools":["Edit","Glob","Grep","Read","Write","mcp__onrush__inspect_element"],"mcp_servers":[{"name":"onrush","status":"connected"}],"model":"claude-sonnet-4-5","permissionMode":"acceptEdits","apiKeySource":"none","claude_code_version":"2.1.220","uuid":"u3"}"#,
        r#"{"type":"system","subtype":"status","status":"requesting","uuid":"u4","session_id":"s"}"#,
        r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":1,"estimated_tokens_delta":1,"uuid":"u5","session_id":"s"}"#,
        // Chain-of-thought and its signature ride the same channel as visible text.
        r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}},"session_id":"s","uuid":"u6"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"The developer wants","estimated_tokens":null}},"session_id":"s","uuid":"u7"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"ErcBCkYIBxgCKkA"}},"session_id":"s","uuid":"u8"}"#,
        // Visible text. Note `index` on the event, not on the delta.
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Reading "}},"session_id":"s","parent_tool_use_id":null,"uuid":"u9"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"the template."}},"session_id":"s","parent_tool_use_id":null,"uuid":"u10"}"#,
        // The same text again as a completed block — already streamed, so it must not repeat.
        r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"Reading the template."}]},"session_id":"s","uuid":"u11"}"#,
        // Read, requested and answered. `content` is a bare string and `is_error` is absent.
        r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"tool_use","id":"toolu_01","name":"Read","input":{"file_path":"/p/templates/posts/index.html"},"caller":{"type":"direct"}}]},"session_id":"s","uuid":"u12"}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"1\t<h1>Posts</h1>","tool_use_id":"toolu_01"}]},"parent_tool_use_id":null,"session_id":"s","uuid":"u13"}"#,
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1787137200,"rateLimitType":"five_hour"},"uuid":"u14","session_id":"s"}"#,
        // Edit, requested and answered — the answer carries the CLI's own computed patch.
        r#"{"type":"assistant","message":{"id":"msg_2","role":"assistant","content":[{"type":"tool_use","id":"toolu_02","name":"Edit","input":{"replace_all":false,"file_path":"/p/templates/posts/index.html","old_string":"<h1>Posts</h1>","new_string":"<h1>All posts</h1>"},"caller":{"type":"direct"}}]},"session_id":"s","uuid":"u15"}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"The file /p/templates/posts/index.html has been updated successfully.","tool_use_id":"toolu_02"}]},"tool_use_result":{"filePath":"/p/templates/posts/index.html","oldString":"<h1>Posts</h1>","newString":"<h1>All posts</h1>","originalFile":"<h1>Posts</h1>\n","structuredPatch":[{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-<h1>Posts</h1>","+<h1>All posts</h1>"]}],"userModified":false,"replaceAll":false},"session_id":"s","uuid":"u16"}"#,
        r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Retitled the index."}},"session_id":"s","uuid":"u17"}"#,
        r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":42}},"session_id":"s","uuid":"u18"}"#,
        r#"{"type":"stream_event","event":{"type":"message_stop"},"session_id":"s","uuid":"u19"}"#,
        r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2882,"duration_api_ms":2551,"num_turns":2,"stop_reason":"end_turn","session_id":"s","total_cost_usd":0.0123138,"permission_denials":[],"terminal_reason":"completed","result":"Retitled the index.","uuid":"u20"}"#,
        // Arrives AFTER the terminal result. A decoder that stopped at `result` would be fine;
        // a driver that stopped reading stdout there would leave the child's pipe unread.
        r#"{"type":"system","subtype":"hook_response","hook_name":"Stop","output":"","exit_code":0,"outcome":"success","uuid":"u21","session_id":"s"}"#,
    ];

    /// The `system`/`init` event is read, never rendered — it carries the session id and the
    /// bridge's (unreliable) status and nothing a developer should see.
    #[test]
    fn a_healthy_init_event_is_read_but_never_displayed() {
        let mut d = Decoder::new();
        assert!(d.line(&init("connected")).is_empty());
        assert!(!d.finished);
    }

    /// A terminal event whose failure the CLI does not name still has to end the turn as an
    /// error rather than leaving the panel spinning — every non-`success` subtype is a failure.
    #[test]
    fn an_unnamed_failure_still_ends_the_turn() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"result","subtype":"error_invented_next_year","is_error":true})
                .to_string(),
        );
        assert_eq!(kinds(&out), ["error"]);
        match &out[0] {
            AgentEvent::Error { message } => {
                assert!(
                    message.contains("error_invented_next_year"),
                    "got {message}"
                )
            }
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(d.finished);
    }

    /// A `tool_result` naming a call the decoder never saw requested is skipped, not guessed at.
    /// It happens for real when a turn is resumed and the stream starts mid-conversation.
    #[test]
    fn a_result_for_an_unseen_call_is_skipped() {
        let mut d = Decoder::new();
        let out = d.line(
            &json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"toolu_never_seen","content":"ok"}]}})
            .to_string(),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn diff_of_an_unchanged_string_is_empty() {
        assert!(unified_diff("same\n", "same\n").is_empty());
    }

    #[test]
    fn diff_handles_pure_append_and_pure_truncation() {
        assert!(unified_diff("a\n", "a\nb\n").contains("+b"));
        assert!(unified_diff("a\nb\n", "a\n").contains("-b"));
    }
}
