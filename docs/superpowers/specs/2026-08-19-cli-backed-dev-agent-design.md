# CLI-backed dev agent

**Status:** approved 2026-08-19
**Supersedes:** the Messages API backend shipped in `0710412` (in-page dev agent)

## Problem

The in-page dev agent talks to `api.anthropic.com` directly: `agent/claude.rs` reads
`ANTHROPIC_API_KEY`, sends it as `x-api-key`, and runs its own tool loop. That bills the
developer's API account even though they are already signed in to Claude Code on the same
machine, and it makes the panel useless to anyone who has a Claude subscription but no API key.

Claude Desktop cannot stand in as a backend: it has no local API a third-party app can drive,
and it refuses plain-HTTP localhost MCP servers. The `claude` CLI has neither limitation.

## Decision

Delegate the loop to the local `claude` CLI, spawned once per user message, authenticated by
the developer's existing Claude Code login. onrush stops calling a model provider entirely.

Four choices settled during design:

1. **File editing belongs to Claude Code's built-ins.** `fs_tools.rs` is deleted.
2. **Claude Code owns conversation state.** The overlay stores a session id, not a transcript.
3. **`--permission-mode acceptEdits`, no `Bash`.** Preserves the reviewed no-shell posture.
4. **One process per user message.** No long-lived child to reap across `rush dev` rebuilds.

The `AgentServer` routes, the four production-safety layers, the CSRF/`Origin`/`Host` gate, and
the `AgentEvent` stream are all unchanged. Everything behind those seams is replaced.

## Architecture

### Deleted (~1,900 lines)

| File | Why |
|---|---|
| `agent/claude.rs` | Messages API client, `Config`, `ToolSpec`, `system_prompt` |
| `agent/sse.rs` | Anthropic SSE decoder |
| `agent/fs_tools.rs` | superseded by Claude Code's `Read`/`Edit`/`Write`/`Grep`/`Glob` |
| the loop in `agent/agent_loop.rs` | the CLI runs the tool loop internally |

The `reqwest` / `rustls` / `aws-lc-rs` chain the `agent` feature pulls in goes with them.
**onrush-introspect makes no outbound call to a model provider after this change.**

### Added

| Module | Responsibility |
|---|---|
| `agent/cli.rs` | build argv, spawn `tokio::process::Command`, own the child |
| `agent/stream_json.rs` | decode the CLI's stdout, map events onto `AgentEvent` |
| `agent/mcp_bridge.rs` | MCP server at `/__rush/dev/agent/mcp/{turn_id}` |

### The invocation

```
claude -p --output-format stream-json --include-partial-messages
       --session-id <uuid>              # first message
       --resume <uuid>                  # every message after
       --permission-mode acceptEdits
       --tools Read,Edit,Write,Grep,Glob
       --mcp-config <inline json>  --strict-mcp-config
       --append-system-prompt <onrush-specific prompt>
       --settings <inline json: permissions.deny>
```

- `current_dir` is the existing `project_root()` (canonicalized `std::env::current_dir`).
- The user message goes on **stdin**, not argv — no escaping or length limits.
- `--append-system-prompt`, not `--system-prompt`: Claude Code's own tool guidance survives and
  we add only the onrush-specific part (framework shape, what hot-reloads vs what triggers a
  Rust rebuild, when to reach for the browser tools, how to read a `<page-context>` block).
- `--strict-mcp-config` so the developer's personal MCP servers do not silently join.
- `--max-budget-usd` as a spend guard.
- `ONRUSH_AGENT_MODEL` continues to work, forwarded as `--model`.

All flags verified present on Claude Code 2.1.220.

### Replacing the deny-list

`fs_tools` carried a case-folded deny-list — `.git`, `target`, `.env*`, `*.db`/`*.sqlite` —
that Claude Code's built-ins do not have. Re-express it as `permissions.deny` rules passed via
`--settings`.

**Verify the rule syntax against the CLI before relying on it.** If `permissions.deny` cannot
express these paths, stop and report it rather than shipping the feature without the property.

## Data flow

1. Developer types in the panel; a picked element appends a `<page-context>` block, unchanged.
2. `POST /turns` with `{ message, session_id }` — **the one wire change**; it was
   `{ messages: [...] }`. Overlay `sessionStorage` becomes `{ sessionId, renderedLog }`, the log
   being for repainting only.
3. Server mints the turn id (random, unchanged) plus a session UUID on first message; returns both.
4. Overlay opens `GET /turns/{id}/events` — unchanged, resumable via `Last-Event-ID`.
5. Server spawns the CLI, message on stdin.
6. `stream_json` maps stdout onto `turns::push`. The CLI's MCP calls arrive at
   `/mcp/{turn_id}`; browser tools round-trip to the overlay and back.
7. CLI exits → `Done`.

The epoch mechanism survives but carries less weight: a rebuild mid-turn now loses only the
in-flight turn, because the conversation lives in Claude Code's on-disk session store.

## The MCP bridge

Browser tools have no server-side implementation by construction — only the overlay can run
them — so they reach the CLI as MCP tools served by the app itself.

`/__rush/dev/agent/mcp/{turn_id}` serves **both** families:

- the four browser tools (`inspect_element`, `dom_snapshot`, `matched_rules`, `read_console`),
  whose handlers do exactly what `agent_loop.rs:238` does today: register the pending call, push
  `AgentEvent::BrowserTool`, await `POST /turns/{id}/tool_result`, 5-second timeout, same
  "the browser did not respond" error text;
- the introspection `ToolDef`s from `crate::tools()` via `McpCtx::for_framework_tools` — the
  same handlers `/_introspect/mcp` serves.

Serving both here means the dev agent works whether or not the app mounted `IntrospectServer`,
and there is one URL to configure. The turn id lives in the path because we build
`--mcp-config` fresh on every spawn.

The bridge is subject to the same admission gate as every other agent route: dev-mode only,
loopback `Origin`/`Host` only.

## Event mapping

| CLI `stream-json` | `AgentEvent` |
|---|---|
| `stream_event` → `content_block_delta` / `text_delta` | `Text` |
| `assistant` message with a `tool_use` block | `ToolStart { name, args: summarize(input) }` |
| `user` message with a `tool_result` block | `ToolEnd { name, ok: !is_error }` |
| `tool_use` for `Edit` | `Diff`, built from `old_string`/`new_string` |
| `tool_use` for `Write` | chip only, with a byte count |
| `system` init | not displayed; read for `session_id` and MCP connection status |
| `result` | `Done { stop_reason }`, or `Error` when it reports failure |

`summarize` is reused unchanged from `agent_loop.rs`.

Two deliberate reductions:

- **`Write` gets no diff.** We learn of the call only once it is decided, so any "before" we
  read is a guess. A byte count is honest; a fabricated diff is not.
- **Unknown event types are skipped with a debug log**, never fatal. The CLI adds event types on
  its own schedule and a dev tool must not break on a `claude` upgrade.

The `system` init event is load-bearing: it reports whether our MCP server connected. A failed
connection means the browser and introspection tools are silently absent and the agent will
answer confidently without them, so it becomes an `Error`.

## Error handling

| Condition | Behaviour |
|---|---|
| `claude` not on `PATH` | `/status` → `configured: false`, reason "Claude Code is not installed…". Same shape the panel already renders for a missing key, so no UI work. |
| Not logged in, or any non-zero exit | `Error` carrying the CLI's own stderr, bounded to the last few lines — its message beats anything we would write. |
| Turn pruned from the registry, or shutdown | Kill the child. `Command::kill_on_drop(true)` so a dropped turn cannot leak a process. |
| Unparseable stdout line | Skip, debug log, continue. |
| MCP server failed to connect | `Error`, per above. |

`/status` no longer reports `ANTHROPIC_API_KEY`. It probes `claude --version` — cheap, spends
no tokens — and reports the path and version. Auth failures surface on the first message, where
the CLI's own error text is available.

## Testing

The fake-provider end-to-end test (`agent_loop.rs:391`) is replaced by a **fake `claude`
binary** placed on `PATH`, emitting canned `stream-json`. CI has no Claude Code installed, so no
test may require the real CLI.

| Test | Pins |
|---|---|
| argv snapshot | `acceptEdits`, absence of `Bash`, `--strict-mcp-config` — each a security property a refactor could quietly drop |
| mapping, per event type | the table above, including the skip-unknown rule |
| bridge | a browser-tool handler pushes `BrowserTool` and resolves on `tool_result` |
| fake-CLI end to end | spawn → event sequence → `Done` |

Carried over untouched: the dev-gate, CSRF/`Origin`/`Host`, and turn-replay tests.
`dev_agent_keeps_its_load_bearing_hooks` needs updating for the new `POST /turns` shape.

## Out of scope

- **Permission prompts in the panel.** `--permission-prompt-tool` does not exist on 2.1.220;
  the mechanism would be a `PreToolUse` hook or the Agent SDK's `canUseTool`. Revisit if `Bash`
  is ever wanted.
- **A long-lived CLI process per panel session.** Saves per-message startup and unlocks mid-turn
  steering, at the cost of child-process lifecycle across rebuilds. Revisit if latency bites.
- **Keeping the API-key path as a fallback.** Explicitly rejected: one backend, one code path.
