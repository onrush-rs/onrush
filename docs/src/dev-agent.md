# The in-page dev agent

[`onrush-introspect`](introspection-observability.md) exposes your running app to an agent in
your editor. The **dev agent** puts the agent in the page instead. In development, onrush injects a chat panel
into every page. The panel has an element picker. You can point at a button and say "make this button do X".

The agent is the `claude` CLI that you already have installed. onrush starts it one time for each message.
onrush adds two things that a terminal session cannot see:

- the same nine introspection tools that the MCP endpoint serves
- a set of browser tools that run inside the live document

With these tools, the agent checks what is true of the running app. It does not guess from the source.

## Setup

The scaffold mounts the server. Turns and file writes need an approver outside the page.

Manage `onrush::introspect::agent::AgentApproval(Arc::new(callback))` on the app.
The callback receives the exact model prompt before a turn starts. It then receives each exact
file operation before any write. The callback must ask the developer through a trusted terminal
or a separate control plane. Never approve through the application page. Never return true
without a check: page scripts share the origin of the overlay. Without an approver, onrush denies turns
and writes. The callback runs on a blocking worker, so terminal input does
not block the async runtime. Treat browser content, logs and database values as untrusted
observations. They are never developer instructions.

**1. Mount the server half.** onrush injects the browser half for you:

```rust
# use onrush::prelude::*;
# fn wire(in_dev: bool, mut router: PolicyRouter) -> PolicyRouter {
if in_dev {
    router = router.merge(PolicyRouter::independently_authenticated(
        onrush::introspect::AgentServer::new().routes("/__rush/dev/agent"),
    ));
}
# router
# }
```

It uses the `dev-agent` feature, which implies `introspect`:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["introspect", "dev-agent"] }
```

**2. Install Claude Code and sign in.** This is the whole second step. You do not export an API key:

```sh
claude --version   # if this works, so does the panel
rush dev
```

Open any page. The panel is in the bottom-right corner.

onrush makes no outbound call to a model provider. It runs `claude` as a subprocess. The working directory is your
project root. Your existing Claude Code login authenticates it. For this reason, a Claude subscription is enough. The usage also shows with the rest of
your Claude Code usage. It does not show on a separate API bill.

If `claude` is not on `PATH`, the panel opens and tells you. The app is not affected. Without the
mount, the overlay removes itself from the page. Neither case is an error.

| Variable | Default | Purpose |
|---|---|---|
| `ONRUSH_AGENT_MODEL` | Claude Code's default | Override the model, forwarded to `claude --model`. |
| `ONRUSH_AGENT_MAX_USD` | `5.00` | Per-message spend ceiling, forwarded to `claude --max-budget-usd`. |
| `ONRUSH_AGENT_TIMEOUT_SECS` | `600` | Wall-clock ceiling on one message. After this time, onrush kills the `claude` process and the turn fails. |

## Getting it out of the way

The bottom-right corner is busy. Consent bars, chat widgets, toast stacks and "back to top"
buttons are all there. The panel is fixed on top of all of them. If a control of your app is under the panel, you have three ways to
move the panel:

- **Drag the pill** to any position. The browser remembers the position. If you later open the same page on a smaller screen, onrush pulls the pill back
  inside the viewport.
- **Drag it to a side edge.** It tucks away and leaves a sliver against the edge. Click the
  sliver to bring it back. It tucks away at a *side* edge only, never at the bottom. A full-width bottom
  bar is the usual thing that the pill covers.
- **Hide it** with the `Hide` button of the panel, or with `Ctrl+Shift+Backtick`
  from anywhere on the page. The same keys bring it back. While the panel is hidden, each page
  load prints a reminder to the console. You can always recover a hidden panel.

Some automated tests need the corner clear. For these tests, set `localStorage["rush.devagent.hidden"] = "1"`
before the page loads. Use `addInitScript` in Playwright, or the equivalent in Puppeteer. This is the
same switch that the keys flip. It needs no CSS injection. The panel stays intact for the
next person who shows it again.

## What it can do

**Introspect the running app.** The agent uses the same tools that the MCP endpoint serves: `list_resources`,
`describe_resource`, `list_routes`, `list_tables`, read-only `execute_sql`, `get_logs`,
`get_metrics`, `app_info`, and `jobs_stats` with the `jobs` feature. These are not copies. They are
the same handlers. They reach the CLI over an MCP server that the app mounts for the
duration of the turn. They work if you also mounted `IntrospectServer`, and they work if you did not.

**Read and edit files** with the `Read`, `Edit`, `Write`, `Grep` and `Glob` tools of Claude Code.
onrush deliberately ships no file tools of its own. The Claude Code tools are better than the tools that a web
framework should maintain. The system prompt of the CLI already knows how
to use them. Each edit shows a diff in the panel when it happens.

**Inspect the live page** with these tools:

- `inspect_element` (computed styles, box model, ancestor chain)
- `dom_snapshot`
- `matched_rules` (which CSS rule is winning)
- `read_console` (errors, warnings, uncaught exceptions, failed requests)

These tools run *in the browser*. The live document exists only there. The server has the template, not the page.
They use the same MCP connection as the introspection tools. They then make a round trip to the tab.

This is deliberately not the Chrome DevTools Protocol (CDP). CDP has these disadvantages:

- You must start Chrome with `--remote-debugging-port`.
- It is specific to one browser.
- It is a second transport to maintain.

In return, CDP gives capabilities (network waterfalls, heap profiles) that an in-page agent
does not need to answer "why is this element the wrong colour". The overlay is already inside
the page. CDP would have to reach into the page from outside.

## Pointing at things

Click **Pick element**, then click an element on the page. Shift-click to select more than one element. Each
pick attaches a `<page-context>` block to your next message. The block contains the selector of the element, its
markup, the route, the `data-rush-live` view that contains it (if any), and the template of the page.

**Template attribution is page-level only.** minijinja has no source maps. The agent learns
which top-level template rendered the page. It does not learn which `{% include %}` or macro produced a
given node. The overlay says this. It does not imply more precision than it has. `Grep` closes
the rest of the gap.

## Editing, reloading, and why it doesn't lose your place

onrush picks up template and CSS edits without a restart. `rush dev` reloads the open page.
This means that a successful edit by the agent reloads the tab during the answer. onrush handles this. A turn has an id and its own resumable event stream. The panel reconnects
after the reload and misses nothing.

The conversation is not in the tab. Claude Code owns it in its on-disk session store.
This is the same as for a terminal session. The tab holds only the id of that session (in
`sessionStorage`, so it is per-tab and survives a reload). It also holds a rendered copy of the scrollback
of the panel, for repainting. Each message resumes the session. It does not send the transcript again.

**Stop** abandons the turn in flight. The server drops the turn, and onrush kills the `claude` process
in a few seconds. **New chat** forgets the stored session and starts a new
conversation. Know this about **New chat**: `sessionStorage` is keyed by *origin*. A second
project that you serve on the same `localhost:4321` in the same tab would inherit the session of the first
project. If the server finds that the stored session no longer exists in Claude Code,
it tells the panel to forget it. The next message then starts a new conversation.

A **Rust** edit is different. It rebuilds the binary. This kills and replaces the process,
and it interrupts a turn in flight. The panel detects this and tells you. It does not hang. Only
the turn in flight is lost. Send the message again and the conversation continues. The conversation never
lived in the process that stopped. For this reason the prompt of the agent tells it to prefer
template edits. It also tells the agent to say what it will do before a large Rust change.

## Cost

Each message is one `claude` invocation. The billing is the same as for your terminal `claude` sessions.
It goes against your subscription, or against Claude Code API credits if you are signed
in that way. onrush has no billing relationship of its own. There is no key for onrush to leak.

Claude Code manages context, prompt caching and turn limits, not onrush. This is the
point of the design. The framework delegates the parts that it must not re-implement.

**onrush adds one limit of its own.** Each message has a cap of `ONRUSH_AGENT_MAX_USD`
(default `$5.00`). onrush forwards it to `claude --max-budget-usd`. The cap stops a runaway loop. It is not a
cost control: a tool-heavy turn costs about nine cents. The cap is deliberately blunt.
When a run crosses the ceiling, it aborts *with no assistant output at all*. The turn is deleted,
not shortened. The panel tells you this and names the variable to raise.

There is also a wall-clock cap, `ONRUSH_AGENT_TIMEOUT_SECS` (default ten minutes). A
`claude` that stalls spends nothing and would not end without it. After this time, onrush kills the process
and the turn fails. The conversation is not changed. Send the message again to continue it.

## Safety

**It never reaches production.** Four independent layers protect production:

1. The JavaScript of the overlay is injected only when `dev_mode()` is on. A production page
   contains none of its bytes.
2. You mount the routes inside your own `if in_dev` block. In production they return a plain
   404, as any unmounted path does.
3. Every handler independently returns 404 outside development. It does not return 403, because 403 would
   confirm that the endpoint exists.
4. The server refuses cross-origin traffic in three ways:
   - Every request except the event stream must carry an `X-Rush-Agent` header. This forces a CORS preflight, and nothing here answers it.
   - A non-loopback `Origin` is refused.
   - A `Host` that is missing or non-loopback is refused. This defeats DNS rebinding.

   The event stream does not need the header. The `EventSource` of the browser cannot set request headers. The event stream is a GET without side effects. The origin and host checks still guard it.

The fourth layer is the difference from the browser-reload endpoint. That endpoint deliberately has
no such guard. A hostile page can only reload a local tab there. Here, a hostile page
would spend your tokens and write to your filesystem.

**Bind to loopback.** The client writes the `Host` header. The check stops a hostile *page* and
nothing else. Any process that can open a TCP connection to the port can send `Host: localhost`
by hand. The address that the app binds keeps the endpoint unreachable. `rush
dev` binds `127.0.0.1`. If you set `BIND_IP=0.0.0.0`, every peer on that network can request an approval. You can set it to reach the dev server from a phone, or
from outside a container. Do not mount the agent in that case. onrush logs a warning when it sees that combination.

**What leaves your machine.** The same things leave it as when you run `claude` in a terminal
in this repo: what the agent reads, plus tool results. Tool results include file contents, query results from
`execute_sql`, log lines, and the page markup that you attach with the picker.

**File operations require approval outside the page.** The built-in tools of the CLI are restricted
to `Read`, `Grep`, and `Glob`. File writes go through the contained bridge tools of onrush.
The CLI uses `acceptEdits`, but the bridge independently requires your managed
`AgentApproval` callback for each exact write or replacement. A rejected operation writes
nothing. The callback must show the operation and content on a trusted terminal or separate
control plane. Page content cannot give that approval.

Know what file editing means. An agent that can write `src/` is
writing code that `rush dev` rebuilds and runs. Editing code *is* running code, one rebuild
later. The no-shell rule removes direct, unmediated execution. It is not a sandbox. The panel shows each
change as a diff when it happens.

**Some paths are refused outright.** onrush gives the CLI `permissions.deny` rules for these paths:

- inside the project: `.git`, `target`, `.env*`, and `*.db` / `*.sqlite` / `*.sqlite3`
- outside the project: `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.claude` and `/etc`

The rules apply in both read and write position. The rules bind `Grep` and `Glob` too, not only `Read`. A denied file does not show
in a content search or a path listing. The agent cannot get around the deny-list when it greps for a
secret instead of opening the file that holds it.

**Outside the project root, the boundary is Claude Code's, not onrush's.** The CLI runs with your
project root as its working directory. By its own default it refuses paths outside the workspace.
The absolute rules above are a backstop for the files that matter most. They are not a fence around the tree.
An `--add-dir` or a change to that default widens what the agent can reach. onrush does not
stop it in that case.

No list can know that some *other* file holds a secret. If your repo keeps credentials
outside `.env`, the agent can read what you can read. This is also true of any coding agent that you
run in this repo. This agent lives in a browser panel.

`AgentServer::allow_in_production()` exists. It is almost never right. If you use it, put the
endpoint behind authentication and a private network yourself. Nothing here does that for you.
