//! # The in-page dev agent
//!
//! A chat panel injected into every page in development, talking to a model that can introspect
//! the running app, read and edit its files, and inspect the live DOM. Where the MCP server in
//! this crate's root exposes the app *to an agent in the developer's editor*, this puts the
//! agent in the page the developer is already looking at, so "make this button do X" can be
//! said while pointing at the button.
//!
//! The browser half ships from `onrush-view` (`assets/dev-agent.js`), injected exactly like
//! `dev-reload.js`. It lives there rather than here because `onrush-view` is the crate that
//! owns the layout; the server half lives here because it is the only crate that can see both
//! [`AppState`] and the introspection [`ToolDef`](onrush_mcp::ToolDef)s.
//!
//! ## The backend is the developer's own `claude` CLI
//!
//! onrush does not talk to a model provider. Each user message spawns the locally installed,
//! locally authenticated Claude Code CLI (`cli`), whose stdout is decoded onto the turn's
//! event stream (`stream_json`) and whose tool calls come back to this app over MCP
//! (`mcp_bridge`). Three consequences are worth stating plainly because they invert what the
//! previous, API-key-based backend did:
//!
//! * **No API key, no billing surprise.** The developer's existing Claude Code subscription
//!   pays for it, and a machine with no Claude Code gets `configured: false` rather than a
//!   half-working panel.
//! * **Claude Code owns the conversation.** The overlay stores a session UUID, not a
//!   transcript, and a `rush dev` rebuild mid-conversation now costs only the in-flight turn.
//! * **File editing is Claude Code's built-ins**, constrained by `permissions.deny` rules and a
//!   `--tools` list with no `Bash` in it — see `cli` for what that buys and what it cost.
//!
//! ## Mounting
//!
//! ```no_run
//! # use axum::Router;
//! # use onrush_web::AppState;
//! # let in_dev = true;
//! # let mut router: Router<AppState> = Router::new();
//! if in_dev {
//!     router = router.merge(onrush_introspect::AgentServer::new().routes("/__rush/dev/agent"));
//! }
//! ```
//!
//! Unlike the browser-reload endpoints, this is **not** merged automatically by
//! `Onrush::serve`: `onrush-web` cannot depend on this crate (that would be a cycle), so the
//! app mounts it, the same way it already mounts [`IntrospectServer`](crate::IntrospectServer).
//! The overlay probes `/status` on boot and removes itself when nothing answers, so an app that
//! doesn't mount this is unaffected rather than broken.
//!
//! ## Production safety
//!
//! Four independent layers, in the spirit of `onrush_web::dev_reload`'s own module doc:
//!
//! 1. **No bytes.** `onrush_view::layout`'s `dev_agent_js()` returns `""` unless
//!    [`dev_mode`](onrush_core::error::dev_mode), and the layout only emits a `<script>` for a
//!    non-empty value — a production page carries no trace of the overlay.
//! 2. **No route.** Mounting happens inside the app's own `if in_dev` block, so in production
//!    these paths are a plain 404 like any unmounted path — not a route that refuses, which
//!    would still confirm the feature exists.
//! 3. **Handler gate.** Every handler here independently returns **404** (not 403 — a refusal
//!    leaks existence) unless `state.is_dev()`, so an app that mounts this unconditionally by
//!    mistake is still safe.
//! 4. **Cross-origin.** See below.
//!
//! ## Why this endpoint needs CSRF protection when `dev_reload` does not
//!
//! `dev_reload`'s module doc explicitly accepts that any page could POST its trigger, reasoning
//! that the worst outcome is an unwanted reload of a local tab: it "can't read or change
//! anything". **That reasoning does not transfer here.** A cross-origin POST to this endpoint
//! would spend the developer's tokens and write to their filesystem. So:
//!
//! * Every request except the event stream must carry `X-Rush-Agent: 1`. A custom header
//!   forces a CORS preflight, and nothing here serves CORS headers, so a cross-origin
//!   preflight fails before the real request is ever made. The event stream is exempt
//!   because `EventSource` cannot set request headers — see `admit_stream` for what
//!   guards it instead.
//! * A request whose `Origin` is present and not loopback is refused outright, covering the
//!   case of a browser or extension that would send the header anyway.
//! * A request must carry a `Host` naming a loopback host. **Fail-closed**: a request with no
//!   `Host` header at all is refused too, because `Host` is only mandatory on HTTP/1.1 and an
//!   HTTP/1.0 request could otherwise skip the check entirely. That check is what breaks DNS
//!   rebinding, the one technique that makes a remote page look same-origin to a loopback
//!   server.
//!
//! **What `Host` is not.** It is a header the client writes, so it proves nothing about where
//! the request came from — it only denies the *browser* attack that cannot forge it. The
//! endpoint's transport-level containment is therefore the bind address: `rush dev` binds
//! `127.0.0.1` by default and nothing on the LAN can connect. Set `BIND_IP=0.0.0.0` and any peer
//! that can reach the port can send `Host: localhost` by hand and drive the agent, so
//! [`AgentServer::routes`] logs a warning when it sees that combination.
//!
//! This is defence for a loopback developer tool, not a substitute for authentication — which
//! is why every layer above still applies.

mod agent_loop;
mod browser_tools;
mod cli;
mod contain;
mod mcp_bridge;
mod stream_json;
mod turns;
mod write_tools;

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use onrush_web::AppState;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_stream::{Stream, StreamExt};

use turns::AgentEvent;

/// The header every request to this endpoint must carry — see the module doc's CSRF section.
const AGENT_HEADER: &str = "x-rush-agent";

/// Builder for the dev agent endpoints. Mount with [`routes`](AgentServer::routes).
#[derive(Debug, Default, Clone)]
pub struct AgentServer {
    allow_in_production: bool,
}

impl AgentServer {
    /// A new server, dev-gated: its handlers 404 outside development.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow the agent to run outside development.
    ///
    /// Off by default and rarely right: this endpoint reads and writes files under the process's
    /// working directory and spends money on every message. If you enable it, put it behind
    /// authentication and a private network yourself — nothing here does that for you.
    pub fn allow_in_production(mut self) -> Self {
        self.allow_in_production = true;
        self
    }

    /// Mount the endpoints under `path` — conventionally `/__rush/dev/agent`, and the
    /// convention is load-bearing: the injected overlay probes exactly that path, so mounting
    /// anywhere else means the overlay's boot probe 404s and it removes itself. Choosing a
    /// different path is therefore a way to turn the in-page panel *off* while keeping the
    /// HTTP surface for your own tooling, not a free rename.
    ///
    /// # This endpoint assumes a loopback bind
    ///
    /// Its transport-level containment is the address the app binds, not anything in this
    /// crate: the `Origin`/`Host` checks below deny a *browser* on another origin, but `Host`
    /// is a client-written header and any non-browser peer that can reach the port can simply
    /// send `Host: localhost`. `rush dev` binds `127.0.0.1`, which is what makes that
    /// unreachable. Serving on `BIND_IP=0.0.0.0` hands every peer on the network an endpoint
    /// that reads and writes files under the project root, so this logs a warning when it sees
    /// that combination without [`allow_in_production`](Self::allow_in_production).
    pub fn routes(self, path: &str) -> Router<AppState> {
        let base = path.trim_end_matches('/').to_string();
        warn_if_bound_beyond_loopback(self.allow_in_production);
        let status_path = format!("{base}/status");
        let turns_path = format!("{base}/turns");
        let events_path = format!("{base}/turns/{{id}}/events");
        let result_path = format!("{base}/turns/{{id}}/tool_result");
        let turn_path = format!("{base}/turns/{{id}}");

        for (method, route, note) in [
            ("GET", &status_path, "dev agent readiness probe"),
            ("POST", &turns_path, "dev agent: start a turn"),
            ("GET", &events_path, "dev agent: turn event stream (SSE)"),
            ("POST", &result_path, "dev agent: browser tool result"),
            ("DELETE", &turn_path, "dev agent: abandon a turn"),
        ] {
            onrush_web::routes::register(method, route.clone(), "dev-agent", note);
        }

        let guard = Guard {
            allow_in_production: self.allow_in_production,
            base: base.clone().into(),
        };

        Router::new()
            .route(&status_path, get(status))
            .route(&turns_path, post(create_turn))
            .route(&events_path, get(turn_events))
            .route(&result_path, post(tool_result))
            .route(&turn_path, axum::routing::delete(cancel_turn))
            // The MCP server the spawned CLI calls back into. It runs the very same [`admit`]
            // as the routes above — it is the RCE-adjacent surface (read-only SQL against the
            // live database, plus the four browser tools), so a second hand-written copy of
            // the four checks is exactly what it must not have. See that module's doc.
            .merge(mcp_bridge::routes(&base, guard.clone()))
            .layer(axum::Extension(guard))
            // Certified pipeline-free, exactly as `Mcp::routes` and `merge_dev_reload` do: this
            // sits outside `browser_pipeline`/`api_pipeline` on purpose (it carries no CSRF
            // token — see the module doc for what guards it instead), so the coverage guard
            // should not warn about it.
            .layer(axum::middleware::from_fn(
                onrush_web::middleware::mark_pipeline_covered,
            ))
    }
}

/// Say so, loudly, when this endpoint is mounted on an app that is not bound to loopback.
///
/// Read from `BIND_IP` rather than from `Config`, because [`AgentServer::routes`] has neither a
/// `Config` nor an `AppState` in hand — and `BIND_IP` is the same variable `Config::from_env`
/// reads, so the two cannot disagree about what the app will bind. A warning rather than a
/// refusal: an app can legitimately be behind a container's port mapping, and a dev tool that
/// refused to start would be worked around rather than heeded.
fn warn_if_bound_beyond_loopback(allow_in_production: bool) {
    if allow_in_production {
        return;
    }
    let Ok(ip) = std::env::var("BIND_IP") else {
        return;
    };
    let is_loopback = ip
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    if !is_loopback {
        tracing::warn!(
            bind_ip = %ip,
            "the onrush dev agent is mounted on an app bound to a non-loopback address: its \
             `Origin`/`Host` checks stop a browser on another origin, but any peer that can \
             reach this port can send `Host: localhost` by hand and drive an agent that reads \
             and writes files under the project root. Bind 127.0.0.1, or don't mount it."
        );
    }
}

/// Per-router settings, carried as an extension so every handler sees the same policy.
#[derive(Clone)]
struct Guard {
    allow_in_production: bool,
    /// The path the router was mounted at, so [`create_turn`] can build the absolute URL the
    /// spawned CLI needs for the MCP bridge. `Arc<str>` because this is cloned into every
    /// request and never mutated.
    base: std::sync::Arc<str>,
}

/// Out-of-band authorization for a model turn. The callback must ask the developer
/// on a trusted terminal/control plane, never on the application's page or origin.
/// Without a managed approver, starting a turn is denied before any provider is invoked.
#[derive(Clone)]
pub struct AgentApproval(pub std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>);

/// The gate every handler except the event stream runs first. `Err` is always a bare 404 —
/// never 403, which would confirm the endpoint exists to something that shouldn't know.
fn admit(state: &AppState, guard: &Guard, headers: &HeaderMap) -> Result<(), StatusCode> {
    admit_stream(state, guard, headers)?;
    if !headers.contains_key(AGENT_HEADER) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

/// [`admit`] minus the custom-header requirement — for exactly one route, `GET
/// {path}/turns/{id}/events`, and for a reason that is an API fact rather than a policy
/// choice: **the browser's `EventSource` cannot set request headers at all.** Requiring
/// `X-Rush-Agent` there would 404 every real subscription while every server-side test —
/// which can set the header — passed. (It did, once.)
///
/// What guards the stream instead, and why it is enough for this route specifically:
///
/// * It is a `GET` with no side effects — nothing to CSRF.
/// * A cross-origin page cannot *read* it: no CORS headers are served, so the browser blocks
///   the response, and a cross-origin `EventSource` sends an `Origin` header that the
///   loopback check below refuses anyway.
/// * The remaining read path is DNS rebinding — an attacker's domain re-resolving to
///   127.0.0.1, which makes the browser treat the dev server as same-origin (so no `Origin`
///   header on a GET). The turn stream carries conversation text and file diffs, so unlike
///   `dev_reload`'s stream this one is worth defending: a `Host` header naming anything but
///   a loopback host is refused, which breaks rebinding (the attacker's page necessarily
///   arrives with `Host: attacker.example`). The same check applies to every other route via
///   [`admit`], for the same reason.
///
/// The `Host` check is **fail-closed**: a request that carries no `Host` at all is refused
/// rather than waved through. `Host` is only mandatory on HTTP/1.1, so an `if present, check
/// it` test is skipped entirely by an HTTP/1.0 request — and by an h2c client, which carries
/// the authority as a pseudo-header hyper does not copy into `Host`. Every real caller here
/// (a browser, the CLI's MCP client, `curl`) speaks HTTP/1.1 and sends it, so demanding it
/// costs nothing and closes the bypass. `Origin`, by contrast, stays conditional: it is
/// legitimately absent on a same-origin GET, which is the normal case.
///
/// Both loopback checks are skipped under `allow_in_production`: an operator who opted in is
/// serving on a real hostname behind their own auth (per that method's contract), and a
/// loopback requirement would forbid exactly the deployment they chose.
fn admit_stream(state: &AppState, guard: &Guard, headers: &HeaderMap) -> Result<(), StatusCode> {
    if !state.is_dev() && !guard.allow_in_production {
        return Err(StatusCode::NOT_FOUND);
    }
    if guard.allow_in_production {
        return Ok(());
    }
    let policy = state
        .get::<onrush_web::dev_hosts::DevHosts>()
        .cloned()
        .unwrap_or_default();
    if !policy.permits_origin(headers)
        || !policy.permits(headers, &axum::http::Uri::from_static("/"))
    {
        return Err(StatusCode::NOT_FOUND);
    }

    Ok(())
}

/// Is this `Origin` the developer's own machine?
///
/// Host-only comparison: the scheme and port vary with how the app is served, but a page that
/// can set `Origin` to a loopback host is already running locally.
#[cfg(test)]
fn is_loopback_origin(origin: &str) -> bool {
    let without_scheme = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin);
    is_loopback_hostport(without_scheme)
}

/// Is this `host[:port]` (an `Origin` with the scheme stripped, or a raw `Host` header) the
/// developer's own machine?
#[cfg(test)]
fn is_loopback_hostport(hostport: &str) -> bool {
    let host = hostport
        .rsplit_once(':')
        // Don't mistake the colon inside a bare IPv6 literal for a port separator.
        .filter(|(head, _)| !head.contains(':') || head.ends_with(']'))
        .map(|(head, _)| head)
        .unwrap_or(hostport);
    matches!(
        host,
        "localhost" | "127.0.0.1" | "[::1]" | "::1" | "0.0.0.0"
    )
}

/// `GET {path}/status` — the overlay's boot probe.
///
/// The three fields the overlay actually reads are `configured`, `reason` and `epoch`, and it
/// **removes itself from the page** if this route answers anything but a 2xx — so "Claude Code
/// is not installed" has to be a successful response saying so, never an error status.
///
/// Probing `claude --version` rather than reading an environment variable is what makes the
/// answer honest now that the backend is a subprocess: an exported variable proved nothing about
/// whether a working CLI exists. It spends no tokens, and the result is cached for the life of
/// the process (see [`cli::probe`]).
async fn status(
    State(state): State<AppState>,
    axum::Extension(guard): axum::Extension<Guard>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    admit(&state, &guard, &headers)?;
    let probe = cli::probe().await;
    Ok(Json(json!({
        "configured": probe.is_some(),
        "reason": probe.is_none().then_some(
            "Claude Code is not installed — the dev agent runs your local `claude` CLI. \
             Install it from https://claude.com/claude-code, sign in, and restart `rush dev`"
        ),
        "version": probe.map(|p| p.version.clone()),
        "path": probe.and_then(|p| p.path.clone()),
        // Reported because the developer chose it, not because the overlay needs it: an
        // unset `ONRUSH_AGENT_MODEL` means Claude Code's own configured model, which only it
        // knows.
        "model": std::env::var("ONRUSH_AGENT_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "(whatever Claude Code is configured to use)".to_string()),
        // Lets the overlay tell a rebuilt process from a network blip; see `turns`' module doc.
        //
        // A **string**, for the same reason the turn id is one: this is a random `u64`, so it
        // does not survive a JSON number's trip through `JSON.parse`. On its own that is far
        // less dangerous than the turn id was — the overlay only ever compares an epoch to the
        // previous one, and two epochs that round to the same double would have to fall inside
        // the same ~2048-wide bucket, which is a 1-in-10^16 event. It is a string anyway so that
        // nobody reading this endpoint has to work out *which* of its `u64`s are safe as
        // numbers: the answer is none of them, uniformly.
        "epoch": turns::epoch().to_string(),
    })))
}

/// The body of `POST {path}/turns`.
#[derive(Deserialize)]
struct TurnRequest {
    /// What the developer typed, plus any `<page-context>` block the picker appended. **One
    /// message, not a transcript** — Claude Code keeps the conversation now, so resending it
    /// would duplicate every previous turn into the session store.
    message: String,
    /// The conversation this message belongs to, absent on the first message of a conversation.
    /// The server minted it on that first message and the overlay has stored it since; it
    /// deliberately survives a `rush dev` rebuild, because the conversation it names lives in
    /// Claude Code's on-disk store rather than in this process.
    #[serde(default)]
    session_id: Option<String>,
}

/// `POST {path}/turns` — start a turn and return its id.
///
/// Returns immediately rather than streaming the response: the agent's own edits reload the
/// page, which would kill a response stream mid-turn. See [`turns`]' module doc.
async fn create_turn(
    State(state): State<AppState>,
    axum::Extension(guard): axum::Extension<Guard>,
    headers: HeaderMap,
    // Deliberately `Bytes`, not `Json<TurnRequest>`: axum runs extractors *before* the handler
    // body, so a typed `Json` extractor would reject a malformed body with `422` before
    // [`admit`] ever ran — and a `422` from a production process confirms the route exists,
    // which is precisely the leak the module doc's layer 3 exists to prevent. `Bytes` cannot
    // reject on content, so the gate always runs first.
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, StatusCode> {
    admit(&state, &guard, &headers)?;
    let req: TurnRequest =
        serde_json::from_slice(&body).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    // A session id supplied by the client ends up in **argv**. Anything that is not exactly a
    // UUID is refused rather than sanitized: the alternative — passing it through — would let a
    // request body inject `--dangerously-skip-permissions` into the invocation.
    //
    // Checked *before* the CLI probe, deliberately. Validating the request is pure and cannot
    // fail open, whereas the probe's answer depends on what happens to be installed on the
    // machine — so ordering it first is what makes "a malformed session id is refused" a
    // property of the endpoint rather than a property of the developer's laptop.
    let (session_id, resume) = match req.session_id {
        Some(id) if cli::is_session_id(&id) => (id, true),
        Some(_) => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        None => (cli::new_session_id(), false),
    };
    let Some(approval) = state.get::<AgentApproval>().cloned() else {
        return Err(StatusCode::FORBIDDEN);
    };
    let prompt = req.message.clone();
    if !tokio::task::spawn_blocking(move || (approval.0)(&prompt))
        .await
        .unwrap_or(false)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if cli::probe().await.is_none() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    let id = turns::create();
    let spec = cli::TurnSpawn {
        session_id: session_id.clone(),
        resume,
        // The CLI is a separate process, so the bridge has to be named by an absolute URL it
        // can dial — and the turn id has to be in it, because `--mcp-config` is the only
        // per-spawn channel we have. See [`mcp_bridge`].
        mcp_url: mcp_bridge::url_for(&state, &guard.base, id),
    };
    // Detached: the HTTP response returns now and the work continues against the turn's event
    // stream, which is what makes the turn survive the browser reconnecting. The unwind guard
    // is not decoration — a panic inside the detached task would otherwise vanish into the
    // JoinHandle nobody holds, leaving the turn permanently un-done: the overlay would sit on
    // a silent, open stream with `state.turnId` set, unable to send anything ever again.
    tokio::spawn(async move {
        use futures_util::FutureExt;
        let run = std::panic::AssertUnwindSafe(agent_loop::run(id, spec, req.message));
        if run.catch_unwind().await.is_err() {
            turns::push(
                id,
                turns::AgentEvent::Error {
                    message: "the agent crashed serving this turn — this is a bug in onrush; \
                              the panel is still usable"
                        .to_string(),
                },
            );
        }
    });
    // Both ids go back: the turn id addresses this turn's event stream, the session id addresses
    // the *conversation* and the overlay must store it before the first byte of output arrives.
    //
    // The turn id ships as a **string**, and that is load-bearing rather than cosmetic. Turn ids
    // are random `u64`s (see `turns::create` for why random), so they routinely exceed
    // `Number.MAX_SAFE_INTEGER` (2^53-1) — a bare JSON number is silently *rounded* by the
    // browser's `JSON.parse` the moment it lands. The overlay then subscribes to a turn id that
    // was never issued, gets a 404 from the event stream, and reports the turn as lost while the
    // agent is in fact running it to completion. Nothing server-side can notice: every test here
    // parses this body with `serde_json`, which handles `u64` exactly, so the bug is invisible
    // to Rust and only reachable from a real browser. The id is opaque to the overlay — it only
    // ever interpolates it back into a URL — so a string costs nothing.
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "turn_id": id.to_string(), "session_id": session_id })),
    ))
}

/// `GET {path}/turns/{id}/events` — the turn's event stream, resumable.
async fn turn_events(
    State(state): State<AppState>,
    axum::Extension(guard): axum::Extension<Guard>,
    // `String`, parsed after the gate — a `Path<u64>` extractor rejects a non-numeric id with
    // a 400 *before* the handler runs, and a 400 from a production process confirms the route
    // exists. Same reasoning as the `Bytes`-not-`Json` bodies below.
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    // `admit_stream`, not `admit`: `EventSource` cannot send the custom header. See that
    // function's doc for what protects this route instead.
    admit_stream(&state, &guard, &headers)?;
    // A non-numeric id and an unknown turn are the same answer on purpose: not found.
    let id: u64 = id.parse().map_err(|_| StatusCode::NOT_FOUND)?;

    // Resent automatically by the browser's `EventSource` on every reconnect — no client code
    // involved. This is what lets a tab that reloaded mid-turn pick up exactly where it left off.
    let after = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    // A turn the server has never heard of (or has pruned) means the process restarted under
    // the tab. 404 rather than an empty stream, so the overlay can say so instead of hanging.
    let sub = turns::subscribe(id, after).ok_or(StatusCode::NOT_FOUND)?;

    let replay = tokio_stream::iter(
        sub.replay
            .into_iter()
            .map(|(seq, e)| Ok(sse_event(seq, &e))),
    );
    // Boxed rather than an either-combinator: the two arms are genuinely different stream
    // types, and a finished turn must contribute an empty stream that ends rather than one
    // that parks.
    let live: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        match sub.live {
            Some(rx) => Box::pin(
                tokio_stream::wrappers::BroadcastStream::new(rx)
                    // A `Lagged` receiver has permanently missed events. The stream must END
                    // here, not skip and continue: `EventSource` only reconnects when the
                    // connection closes, and only the reconnect (with `Last-Event-ID`)
                    // replays the missed events from the ring. An earlier version filtered
                    // the error and kept streaming — leaving a client that looked connected
                    // while silently missing text, diffs, and browser-tool requests forever.
                    .take_while(|msg| msg.is_ok())
                    .filter_map(|msg| msg.ok().map(|(seq, e)| Ok(sse_event(seq, &e)))),
            ),
            None => Box::pin(tokio_stream::empty()),
        };

    Ok(Sse::new(replay.chain(live)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// One event on the wire. The `id` is the replay cursor the browser sends back.
fn sse_event(seq: u64, event: &AgentEvent) -> Event {
    Event::default().id(seq.to_string()).data(
        serde_json::to_string(event)
            .unwrap_or_else(|_| r#"{"type":"error","message":"unserializable event"}"#.into()),
    )
}

/// `DELETE {path}/turns/{id}` — abandon a turn.
///
/// The panel's stop button. Dropping the turn from the registry *is* the cancellation: the
/// driver re-checks `turns::exists` every two seconds and on every line, and kills the child the
/// moment it is gone (see [`turns::remove`]). No second channel to keep in step.
///
/// Without this a wedged `claude` was unabandonable — the wall-clock deadline eventually ends it,
/// but ten minutes of a dead panel is exactly the workflow interruption this feature exists to
/// avoid, and the overlay refuses to start a second turn while the first is open.
async fn cancel_turn(
    State(state): State<AppState>,
    axum::Extension(guard): axum::Extension<Guard>,
    // `String` for the same reason as [`turn_events`]: a `Path<u64>` rejection is a 400 that
    // outruns the dev gate and confirms the route exists in production.
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    admit(&state, &guard, &headers)?;
    let id: u64 = id.parse().map_err(|_| StatusCode::NOT_FOUND)?;
    // A turn that was already finished, pruned, or cancelled is simply not there — the same
    // answer as an id that never existed, which is what the overlay wants to hear either way.
    if turns::remove(id) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

/// The body of `POST {path}/turns/{id}/tool_result`.
#[derive(Deserialize)]
struct ToolResultBody {
    call_id: String,
    result: Value,
}

/// `POST {path}/turns/{id}/tool_result` — the browser's answer to a `browser_tool` event.
async fn tool_result(
    State(state): State<AppState>,
    axum::Extension(guard): axum::Extension<Guard>,
    // `String` for the same reason as [`turn_events`]: a `Path<u64>` rejection is a 400 that
    // outruns the dev gate and confirms the route exists in production.
    Path(id): Path<String>,
    headers: HeaderMap,
    // `Bytes` rather than `Json<ToolResultBody>` for the same reason as [`create_turn`]: a
    // typed extractor rejects before the dev gate can run, leaking the route's existence.
    raw: axum::body::Bytes,
) -> Result<StatusCode, StatusCode> {
    admit(&state, &guard, &headers)?;
    let id: u64 = id.parse().map_err(|_| StatusCode::NOT_FOUND)?;
    let body: ToolResultBody =
        serde_json::from_slice(&raw).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    // A result nobody is waiting for is a duplicate POST or one that lost the race with the
    // loop's timeout. Reported rather than silently accepted, so a client bug is visible.
    if turns::resolve_browser_tool(id, &body.call_id, body.result) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::CONFLICT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn dev_state() -> AppState {
        let repo = onrush_orm::Repo::builder()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let config = onrush_core::Config {
            environment: onrush_core::Environment::Development,
            ..onrush_core::Config::for_test()
        };
        AppState::new(&config, repo, onrush_pubsub::PubSub::new())
    }

    fn dev_guard() -> Guard {
        Guard {
            allow_in_production: false,
            base: "/__rush/dev/agent".into(),
        }
    }

    /// The regression this split exists for: `EventSource` cannot set request headers, so the
    /// stream gate must admit a header-less request that `admit` would refuse. This failed in
    /// the first version — every server-side test set the header (they can), and every real
    /// browser subscription 404'd (it can't).
    #[tokio::test]
    async fn a_same_origin_turn_requires_out_of_band_approval() {
        use tower::ServiceExt;
        let app = AgentServer::new()
            .routes("/__rush/dev/agent")
            .with_state(dev_state().await);
        let response = app
            .oneshot(
                axum::http::Request::post("/__rush/dev/agent/turns")
                    .header("host", "localhost:4321")
                    .header("origin", "http://localhost:4321")
                    .header(AGENT_HEADER, "1")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"message":"change a file"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_stream_gate_does_not_require_the_custom_header() {
        let state = dev_state().await;
        let mut browserish = HeaderMap::new();
        browserish.insert("host", "localhost:4321".parse().unwrap());
        assert!(
            admit_stream(&state, &dev_guard(), &browserish).is_ok(),
            "EventSource sends no custom headers; the stream gate must not demand one"
        );
        assert!(
            admit(&state, &dev_guard(), &browserish).is_err(),
            "every other route still requires X-Rush-Agent"
        );
    }

    /// Both gates refuse a non-loopback Origin — the stream gate has no header requirement, so
    /// the origin check is one of the two things actually protecting it.
    #[tokio::test]
    async fn both_gates_refuse_a_remote_origin() {
        let state = dev_state().await;
        let mut headers = HeaderMap::new();
        headers.insert(AGENT_HEADER, "1".parse().unwrap());
        // A loopback `Host` alongside, so it is unambiguously the *origin* being refused and
        // not the fail-closed host check standing in for it.
        headers.insert("host", "localhost:4321".parse().unwrap());
        headers.insert("origin", "https://evil.example.com".parse().unwrap());
        assert!(admit(&state, &dev_guard(), &headers).is_err());
        assert!(admit_stream(&state, &dev_guard(), &headers).is_err());
    }

    /// The events route, end to end over HTTP: a finished turn replays every event as SSE
    /// frames with `id:` cursors, and a `Last-Event-ID` resume replays only the tail. This is
    /// the closest thing to a browser this repo can run — it exercises the exact
    /// header-and-frame contract `EventSource` depends on.
    // Held across the await deliberately — serializing tests against the process-global turn
    // registry is the point; see `turns::test_serial`'s doc.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn the_events_route_replays_a_turn_and_honours_last_event_id() {
        use tower::ServiceExt;
        let _serial = turns::test_serial();

        let id = turns::create();
        turns::push(
            id,
            AgentEvent::Text {
                text: "hello".into(),
            },
        );
        turns::push(
            id,
            AgentEvent::Text {
                text: " world".into(),
            },
        );
        turns::push(
            id,
            AgentEvent::Done {
                stop_reason: "end_turn".into(),
            },
        );

        let app = AgentServer::new()
            .routes("/__rush/dev/agent")
            .with_state(dev_state().await);

        // Full replay: no Last-Event-ID, as a brand-new EventSource after a page reload.
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/__rush/dev/agent/turns/{id}/events"))
                    .header("host", "localhost:4321")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        // The turn is done, so the live half is empty and the body is finite — collectable.
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("id: 0"), "got: {body}");
        assert!(body.contains("id: 2"), "got: {body}");
        assert!(body.contains("hello"), "got: {body}");
        assert!(body.contains(r#""type":"done""#), "got: {body}");

        // Resume: Last-Event-ID 1 must replay ONLY seq 2 — replaying seq 0/1 would duplicate
        // text the tab already rendered and committed.
        let resp = app
            .oneshot(
                axum::http::Request::get(format!("/__rush/dev/agent/turns/{id}/events"))
                    .header("host", "localhost:4321")
                    .header("last-event-id", "1")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(!body.contains("hello"), "seq 0 must not replay: {body}");
        assert!(!body.contains("id: 1\n"), "seq 1 must not replay: {body}");
        assert!(body.contains("id: 2"), "seq 2 must replay: {body}");
    }

    /// The DNS-rebinding guard: a rebound page's request is same-origin from the browser's
    /// point of view (no Origin header on a GET), but its Host header still names the
    /// attacker's domain — the one thing rebinding cannot forge.
    #[tokio::test]
    async fn a_non_loopback_host_is_refused() {
        let state = dev_state().await;
        let mut headers = HeaderMap::new();
        headers.insert("host", "attacker.example:4321".parse().unwrap());
        assert!(admit_stream(&state, &dev_guard(), &headers).is_err());

        let mut ok = HeaderMap::new();
        ok.insert("host", "localhost:4321".parse().unwrap());
        assert!(admit_stream(&state, &dev_guard(), &ok).is_ok());
        let mut ok_ip = HeaderMap::new();
        ok_ip.insert("host", "127.0.0.1:4321".parse().unwrap());
        assert!(admit_stream(&state, &dev_guard(), &ok_ip).is_ok());
    }

    /// The bypass the conditional form left open: `Host` is mandatory only on HTTP/1.1, so a
    /// check that only fires *when the header is present* is skipped outright by an HTTP/1.0
    /// request (and by an h2c client, whose `:authority` hyper does not copy into `Host`).
    /// Both gates must fail closed.
    #[tokio::test]
    async fn a_request_with_no_host_header_at_all_is_refused() {
        let state = dev_state().await;
        let mut headers = HeaderMap::new();
        headers.insert(AGENT_HEADER, "1".parse().unwrap());
        assert!(
            admit(&state, &dev_guard(), &headers).is_err(),
            "a Host-less request must not skip the loopback check"
        );
        assert!(
            admit_stream(&state, &dev_guard(), &headers).is_err(),
            "…including on the stream, which has no other header requirement"
        );
    }

    #[test]
    fn loopback_origins_are_accepted() {
        for origin in [
            "http://localhost:4321",
            "http://127.0.0.1:4321",
            "https://localhost",
            "http://[::1]:4321",
        ] {
            assert!(is_loopback_origin(origin), "`{origin}` should be loopback");
        }
    }

    /// The case this guard exists for: a page on the open internet trying to drive the
    /// developer's agent. `dev_reload` tolerates this shape because its worst case is a page
    /// reload; here it would spend money and edit files.
    #[test]
    fn remote_origins_are_rejected() {
        for origin in [
            "https://evil.example.com",
            "http://attacker.test:8080",
            // A host that merely *contains* a loopback name must not pass.
            "https://localhost.evil.example.com",
            "https://127.0.0.1.evil.example.com",
        ] {
            assert!(!is_loopback_origin(origin), "`{origin}` should be rejected");
        }
    }
}
