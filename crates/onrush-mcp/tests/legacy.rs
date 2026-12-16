//! End-to-end tests for **dual-era** operation: serving a legacy (2025-11-25, `initialize`
//! handshake) client alongside modern (2026-07-28, per-request `_meta`) ones.
//!
//! The spec's [versioning page] calls a server that does both *dual-era*, rates a legacy client
//! against a modern-only server as **"Fails"** ("legacy clients have no fall-forward mechanism"),
//! and rates it against a dual-era server as **"Works. The server answers `initialize` and serves
//! the client according to the negotiated legacy revision."** These tests pin the second row, and
//! pin the first for a server that opted into `Mcp::modern_only()`.
//!
//! The legacy client here is not hypothetical: `legacy_initialize_body` is the **verbatim** request
//! Claude's connector sent to a production onrush app (issue #150), down to the extension it
//! advertises. If this file passes and that client still can't connect, one of these fixtures is
//! lying about what the client does.
//!
//! [versioning page]: https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning

mod common;

use common::echo_tool;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, BodyDataStream, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_mcp::{Mcp, McpCtx, ToolDef, ToolResult};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tokio_stream::StreamExt as _;
use tower::ServiceExt as _;

/// A cloneable in-memory `tracing` writer, so a test can assert on what got logged — the target
/// buffer [`ThreadLocalWriter`] routes a capturing thread's output to.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).to_string()
    }
}

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

thread_local! {
    /// The current thread's active capture buffer, if [`capture_logs`] registered one —
    /// [`ThreadLocalWriter`] reads this on every `tracing` event.
    static CAPTURE: std::cell::RefCell<Option<LogBuffer>> = const { std::cell::RefCell::new(None) };
}

/// The writer [`capture_logs`] installs, **once**, as this binary's permanent global `tracing`
/// default. Routes to whichever [`LogBuffer`] the *emitting* thread currently has in [`CAPTURE`];
/// with none registered (every test that isn't capturing), the event is simply dropped.
///
/// This binary's tests run in parallel by default (unlike
/// `onrush-web/tests/dev_diagnostics.rs`, whose tests additionally serialize on a mutex), and
/// most of them exercise a rejection path that itself logs — so most of them hit the very
/// `tracing::warn!` callsite a capturing test cares about. `tracing`'s callsite `Interest` cache
/// is process-wide, not per-thread or per-subscriber: installing and tearing down a subscriber
/// *per test* (`tracing::subscriber::set_default`, `dev_diagnostics.rs`'s pattern, safe there
/// only because it's also serialized) would race that cache against every other test hitting the
/// same callsite concurrently, and can silently cache it "disabled" out from under a live
/// capture. A single subscriber that's installed once and never swapped has nothing to race —
/// only the per-thread *destination* changes, via [`CAPTURE`], never the subscriber itself.
#[derive(Clone, Default)]
struct ThreadLocalWriter;

impl std::io::Write for ThreadLocalWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURE.with(|cell| match cell.borrow_mut().as_mut() {
            Some(buffer) => buffer.write(buf),
            None => Ok(buf.len()),
        })
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Clears this thread's [`CAPTURE`] registration when the capturing test is done, so a leftover
/// buffer can't outlive its test and swallow some *later* test's log on the same thread.
struct CaptureGuard;

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE.with(|cell| *cell.borrow_mut() = None);
    }
}

/// Capture this thread's `tracing::WARN`-and-above output for the life of the returned guard —
/// see [`ThreadLocalWriter`]'s doc for why capture is scoped per-thread against one permanent
/// subscriber rather than a fresh one per test.
///
/// Per-thread capture leans on `#[tokio::test]`'s default current-thread runtime: every future
/// the test drives is polled on the test's own thread, so every event lands in this buffer. A
/// `flavor = "multi_thread"` test would emit on worker threads this registration never sees —
/// its positive assertions would then fail loudly (an empty buffer), not silently pass.
fn capture_logs() -> (LogBuffer, CaptureGuard) {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(ThreadLocalWriter::default)
            .with_ansi(false)
            .finish();
        // `Once` already guarantees a single caller; ignore a (here, impossible) "already set"
        // error rather than panicking a test over subscriber setup.
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
    let buffer = LogBuffer::default();
    CAPTURE.with(|cell| *cell.borrow_mut() = Some(buffer.clone()));
    (buffer, CaptureGuard)
}

#[derive(toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
}

async fn test_state() -> AppState {
    onrush_test::app_state().register::<Note>().build().await
}

/// The default server: dual-era, because `modern_only()` was not called.
fn app(state: AppState) -> axum::Router {
    Mcp::new("legacy-test")
        .add_tool(echo_tool())
        .instructions("be helpful")
        .routes("/mcp")
        .with_state(state)
}

/// A server that opted out of legacy support.
fn modern_only_app(state: AppState) -> axum::Router {
    Mcp::new("legacy-test")
        .add_tool(echo_tool())
        .modern_only()
        .routes("/mcp")
        .with_state(state)
}

/// A dual-era server that also requires the 2026-07-28 request-metadata headers on every
/// *modern* request. `require_request_metadata()` composed with legacy support being on (the
/// default) is exactly the case #157's follow-up comment flagged: before that composition was
/// defined, this flag made every legacy client unreachable, because its era has no
/// `Mcp-Method`/`Mcp-Name`/`MCP-Protocol-Version` header to satisfy it with.
fn strict_modern_app(state: AppState) -> axum::Router {
    Mcp::new("legacy-test")
        .add_tool(echo_tool())
        .require_request_metadata()
        .routes("/mcp")
        .with_state(state)
}

/// POST a body the way a **legacy** client does — no `Mcp-Method`/`Mcp-Name` (they don't exist in
/// that era), and `MCP-Protocol-Version` only once `version` is `Some` — a legacy client sends it
/// on every request *after* `initialize`, never on `initialize` itself. Returns the raw response,
/// for callers that need its headers or an SSE body; [`post`] wraps this for the common
/// JSON-response case.
async fn send(app: &axum::Router, body: &Value, version: Option<&str>) -> axum::response::Response {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(v) = version {
        req = req.header("mcp-protocol-version", v);
    }
    app.clone()
        .oneshot(
            req.body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// [`send`], with the response collected into a status + parsed-JSON pair — what most tests below
/// want, since most requests answer with a plain `application/json` body rather than SSE.
async fn post(app: &axum::Router, body: &Value, version: Option<&str>) -> (StatusCode, Value) {
    let resp = send(app, body, version).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    if bytes.is_empty() {
        return (status, Value::Null);
    }
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Read one full SSE frame (terminated by a blank line) off `stream`, bounded by a 2s timeout —
/// mirrors `tests/dispatch.rs`'s helper of the same name.
async fn next_sse_frame(stream: &mut BodyDataStream) -> String {
    let mut buf = String::new();
    while !buf.contains("\n\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("an SSE frame within 2s")
            .expect("stream still open")
            .expect("chunk read ok");
        buf.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    buf
}

/// The verbatim `initialize` Claude's connector (`claude-ai 0.1.0`) sends — captured from a
/// production onrush deployment in issue #150. Kept exactly as received, extension and all.
fn legacy_initialize_body() -> Value {
    json!({
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {
                "extensions": {
                    "io.modelcontextprotocol/ui": { "mimeTypes": ["text/html;profile=mcp-app"] }
                }
            },
            "clientInfo": { "name": "claude-ai", "version": "0.1.0" }
        },
        "jsonrpc": "2.0",
        "id": 0
    })
}

#[tokio::test]
async fn the_real_captured_client_completes_the_whole_handshake_and_calls_a_tool() {
    // The end-to-end case this feature exists for, driven by the exact bytes the failing client
    // sent: initialize -> initialized -> tools/list -> tools/call.
    let app = app(test_state().await);

    // 1. `initialize` is answered, not refused.
    let (status, resp) = post(&app, &legacy_initialize_body(), None).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let result = &resp["result"];
    assert_eq!(result["protocolVersion"], "2025-11-25");
    assert_eq!(result["serverInfo"]["name"], "legacy-test");
    assert_eq!(result["instructions"], "be helpful");
    assert!(result["capabilities"]["tools"].is_object());
    // Modern-only envelope fields have no business in a legacy client's first look at the server.
    assert!(result.get("resultType").is_none(), "{result}");
    assert!(result.get("ttlMs").is_none(), "{result}");

    // 2. `notifications/initialized` — "the server MUST return HTTP status code 202 Accepted with
    //    no body".
    let (status, body) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, Value::Null, "202 must carry no body");

    // 3. `tools/list` with no `_meta` and none of the modern headers.
    let (status, resp) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["tools"][0]["name"], "echo");

    // 4. `tools/call` — the shape a legacy client sends, and the shape it expects back.
    let (status, resp) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                 "params": { "name": "echo", "arguments": { "hello": "world" } } }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(resp["result"]["structuredContent"]["hello"], "world");
    assert!(resp["result"]["content"].is_array());
}

#[tokio::test]
async fn a_legacy_initialize_negotiates_down_to_the_newest_supported_revision() {
    // Legacy version negotiation is not the modern rule: "If the server supports the requested
    // protocol version, it MUST respond with the same version. Otherwise, the server MUST respond
    // with another protocol version it supports." An unknown request is answered, not refused —
    // the client then decides whether it can speak what came back.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
                       "params": { "protocolVersion": "2024-11-05", "capabilities": {} } });
    let (status, resp) = post(&app, &body, None).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["protocolVersion"], "2025-11-25");
}

#[tokio::test]
async fn discover_advertises_both_eras() {
    // A dual-era server's `supportedVersions` names both, so a client that gets turned away on one
    // revision can see the other — mirroring the versioning page's own worked example,
    // `"supported": ["2026-07-28", "2025-11-25"]`.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                       "params": { "_meta": onrush_mcp::request_meta() } });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(
        resp["result"]["supportedVersions"],
        json!(["2026-07-28", "2025-11-25"])
    );
}

#[tokio::test]
async fn a_modern_client_is_unaffected_by_legacy_support_being_on() {
    // Dual-era must not cost the modern path anything: a request carrying `_meta` takes the same
    // route it always did, envelope fields and all.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                       "params": { "_meta": onrush_mcp::request_meta() } });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["resultType"], "complete");
    assert_eq!(resp["result"]["tools"][0]["name"], "echo");
}

#[tokio::test]
async fn a_legacy_request_naming_an_unsupported_revision_is_refused_with_the_supported_list() {
    // "If the server receives a request with an invalid or unsupported `MCP-Protocol-Version`, it
    // MUST respond with `400 Bad Request`" — carrying the list, which is the client's only
    // recovery mechanism.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let (status, resp) = post(&app, &body, Some("2025-03-26")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32022);
    assert_eq!(resp["error"]["data"]["requested"], "2025-03-26");
    assert_eq!(
        resp["error"]["data"]["supported"],
        json!(["2026-07-28", "2025-11-25"])
    );
}

#[tokio::test]
async fn a_legacy_request_without_the_version_header_is_still_served() {
    // The header is a client MUST, and the spec's "assume 2025-03-26" fallback is conditioned on
    // the server having "no other way to identify the version". onrush serves exactly one legacy
    // revision, so there is no ambiguity to resolve — refusing here would turn a client's minor
    // omission into a dead connection for no diagnostic gain.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let (status, resp) = post(&app, &body, None).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["tools"][0]["name"], "echo");
}

#[tokio::test]
async fn modern_only_refuses_the_handshake_and_names_only_modern_versions() {
    // The opt-out, and the spec's "Legacy client / Modern server -> Fails" row. The refusal still
    // names what the server supports: a legacy client has no fall-forward mechanism, and "this
    // message may be the only diagnostic they can surface to users".
    let app = modern_only_app(test_state().await);
    let (status, resp) = post(&app, &legacy_initialize_body(), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32022);
    assert_eq!(resp["error"]["data"]["requested"], "2025-11-25");
    assert_eq!(resp["error"]["data"]["supported"], json!(["2026-07-28"]));
}

#[tokio::test]
async fn modern_only_still_rejects_a_legacy_request_body() {
    // Not just the handshake: with the opt-out set, a `_meta`-less request gets the ordinary
    // missing-`_meta` refusal rather than being served under a synthesized version.
    let app = modern_only_app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let (status, resp) = post(&app, &body, Some("2025-11-25")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn a_legacy_client_is_refused_an_mrtr_result_naming_the_missing_capability() {
    // The documented fidelity gap, pinned so it stays a known degradation rather than a surprise:
    // client capabilities are declared once at `initialize` and this server keeps no session, so a
    // legacy request declares none — and MRTR, which is modern-only anyway, refuses to issue an
    // `input_required` result to a client that never claimed it could handle one. This covers only
    // the *populated*-`inputRequests` half of that refusal; the `requestState`-only half — a
    // legacy client can't consume that shape either, capability or no — is issue #175's gap,
    // pinned separately by `a_legacy_tools_call_is_refused_for_a_request_state_only_mrtr_result`
    // below.
    let needs_input = ToolDef::from_handler(
        "needs_input",
        "Always asks for elicitation",
        json!({ "type": "object" }),
        |_ctx: McpCtx, _args| async move {
            Ok(onrush_mcp::ToolOutcome::InputRequired(
                onrush_mcp::InputRequiredResult::new().request(
                    "ask",
                    onrush_mcp::InputRequest::Elicit(onrush_mcp::ElicitParams::form(
                        "why?",
                        json!({ "type": "object" }),
                    )),
                ),
            ))
        },
    );
    let app = Mcp::new("legacy-mrtr")
        .add_tool(needs_input)
        .routes("/mcp")
        .with_state(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": "needs_input", "arguments": {} } });
    let (status, resp) = post(&app, &body, Some("2025-11-25")).await;
    // A refusal naming the missing capability, not a result the client couldn't parse. Naming it
    // is the point: `check_capabilities` runs *before* the era check in
    // `McpServer::input_required` precisely so a legacy caller whose result does ask for a
    // capability keeps this more specific diagnostic — swap that order and this assertion, not
    // just the code check, is what fails.
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32021);
    assert_eq!(
        resp["error"]["data"]["requiredCapabilities"]["elicitation"],
        json!({}),
        "{resp}"
    );
}

/// A tool whose handler always returns a `requestState`-only `InputRequiredResult` — no
/// `inputRequests` entry, just "come back later with this token". Issue #175: this is exactly the
/// shape `mrtr::check_capabilities_allows_an_empty_input_requests_map` correctly lets a *modern*
/// client through — it needs no declared capability — but that same emptiness let it walk past
/// the guard undetected for a legacy one too, wire shape and all: no `content`, no `isError`, a
/// `resultType: "input_required"` a 2025-11-25 `CallToolResult` schema has no field for.
fn needs_input_state_only_tool() -> ToolDef {
    ToolDef::from_handler(
        "needs_input_state_only",
        "Always returns a requestState-only InputRequiredResult",
        json!({ "type": "object" }),
        |ctx: McpCtx, _args| async move {
            let request_state = ctx.mint_request_state(json!({ "step": 1 }))?;
            Ok(onrush_mcp::ToolOutcome::InputRequired(
                onrush_mcp::InputRequiredResult::new().request_state(request_state),
            ))
        },
    )
}

/// [`needs_input_state_only_tool`]'s `resources/read` sibling — `ResourceOutcome::InputRequired`
/// wraps the identical `InputRequiredResult`, so it hits the identical gap (issue #175).
fn needs_input_state_only_resource() -> onrush_mcp::McpResourceDef {
    onrush_mcp::McpResourceDef::from_handler(
        "state-only://needs-input",
        "needs-input-state-only",
        |ctx: McpCtx, _m| async move {
            let request_state = ctx.mint_request_state(json!({ "step": 1 }))?;
            Ok(onrush_mcp::ResourceOutcome::InputRequired(
                onrush_mcp::InputRequiredResult::new().request_state(request_state),
            ))
        },
    )
}

/// The `prompts/get` sibling — MRTR's third and last permitted method, with the same
/// `requestState`-only hole (issue #175): a 2025-11-25 `GetPromptResult` requires `messages`,
/// which the bare shape lacks just as it lacks `CallToolResult`'s `content`.
fn needs_input_state_only_prompt() -> onrush_mcp::PromptDef {
    onrush_mcp::PromptDef::from_handler("needs_input_state_only", |ctx: McpCtx, _args| async move {
        let request_state = ctx.mint_request_state(json!({ "step": 1 }))?;
        Ok(onrush_mcp::PromptOutcome::InputRequired(
            onrush_mcp::InputRequiredResult::new().request_state(request_state),
        ))
    })
}

fn state_only_mrtr_app(state: AppState) -> axum::Router {
    Mcp::new("legacy-mrtr-state-only")
        .add_tool(needs_input_state_only_tool())
        .add_mcp_resource(needs_input_state_only_resource())
        .add_prompt(needs_input_state_only_prompt())
        .routes("/mcp")
        .with_state(state)
}

#[tokio::test]
async fn a_legacy_tools_call_is_refused_for_a_request_state_only_mrtr_result() {
    // The gap issue #175 reports: unlike
    // `a_legacy_client_is_refused_an_mrtr_result_naming_the_missing_capability` above, this
    // handler's `InputRequiredResult` asks for no capability at all — before the fix,
    // `check_capabilities` waved it through with `Ok(())` and the bare
    // `{requestState, resultType: "input_required"}` reached the wire, missing the `content` a
    // legacy `CallToolResult` requires. Same refusal as the populated-`inputRequests` case now:
    // `-32021`, so a legacy client never sees a result its own schema can't parse.
    let app = state_only_mrtr_app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": "needs_input_state_only", "arguments": {} } });
    let (status, resp) = post(&app, &body, Some("2025-11-25")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32021);
    assert!(resp.get("result").is_none(), "{resp}");
}

#[tokio::test]
async fn a_legacy_resources_read_is_refused_for_a_request_state_only_mrtr_result() {
    // `resources/read`'s share of the same gap: `ResourceOutcome::InputRequired` goes through the
    // same `McpServer::input_required` as `tools/call`'s does, so it needs the same era check —
    // confirmed here rather than assumed, since a `ReadResourceResult`'s required `contents` field
    // is just as absent from the bare `requestState`-only shape as `CallToolResult`'s `content` is.
    let app = state_only_mrtr_app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read",
                       "params": { "uri": "state-only://needs-input" } });
    let (status, resp) = post(&app, &body, Some("2025-11-25")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32021);
    assert!(resp.get("result").is_none(), "{resp}");
}

#[tokio::test]
async fn a_legacy_prompts_get_is_refused_for_a_request_state_only_mrtr_result() {
    // `prompts/get` closes the set: MRTR permits exactly three methods, and a fix pinned on only
    // two of them would repeat the "written honestly, tested partially" shape that let issue #175
    // through in the first place. A 2025-11-25 `GetPromptResult` requires `messages`, which the
    // bare `{requestState, resultType: "input_required"}` shape lacks.
    let app = state_only_mrtr_app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "prompts/get",
                       "params": { "name": "needs_input_state_only", "arguments": {} } });
    let (status, resp) = post(&app, &body, Some("2025-11-25")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32021);
    assert!(resp.get("result").is_none(), "{resp}");
}

#[tokio::test]
async fn a_modern_tools_call_still_gets_the_full_input_required_result_for_a_request_state_only_mrtr_tool()
 {
    // The fix must not touch the modern path: an empty `inputRequests` map beside a `requestState`
    // is a legal, unremarkable `InputRequiredResult` for a client that actually speaks MRTR — this
    // is `check_capabilities_allows_an_empty_input_requests_map` proven end-to-end rather than just
    // at the unit level, through the exact `McpServer::input_required` call site the legacy fix
    // changed.
    let app = state_only_mrtr_app(test_state().await);
    let mut params = json!({ "name": "needs_input_state_only", "arguments": {} });
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["resultType"], "input_required");
    assert!(resp["result"]["requestState"].is_string(), "{resp}");
    assert!(resp["result"].get("inputRequests").is_none(), "{resp}");
}

#[tokio::test]
async fn a_modern_resources_read_still_gets_the_full_input_required_result_for_a_request_state_only_mrtr_resource()
 {
    let app = state_only_mrtr_app(test_state().await);
    let mut params = json!({ "uri": "state-only://needs-input" });
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read", "params": params });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["resultType"], "input_required");
    assert!(resp["result"]["requestState"].is_string(), "{resp}");
    assert!(resp["result"].get("inputRequests").is_none(), "{resp}");
}

#[tokio::test]
async fn a_modern_prompts_get_still_gets_the_full_input_required_result_for_a_request_state_only_mrtr_prompt()
 {
    // The third method's modern half: a wrongly hardcoded `is_legacy` at the `prompts/get` call
    // site would slip past the legacy test above, but not this one.
    let app = state_only_mrtr_app(test_state().await);
    let mut params = json!({ "name": "needs_input_state_only", "arguments": {} });
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "prompts/get", "params": params });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["resultType"], "input_required");
    assert!(resp["result"]["requestState"].is_string(), "{resp}");
    assert!(resp["result"].get("inputRequests").is_none(), "{resp}");
}

#[tokio::test]
async fn a_legacy_requests_meta_carrying_only_a_progress_token_is_still_served() {
    // Issue #157: `_meta` is not new in 2026-07-28 — a legacy client has used it since
    // 2024-11-05 for `progressToken`. Detection must key off whether `_meta` carries the
    // *modern* required keys (`protocolVersion`/`clientCapabilities`), not off `_meta`'s mere
    // presence — otherwise a legacy client's first request carrying a progress token gets
    // handed to the modern parser and refused for missing keys it was never meant to send.
    let app = app(test_state().await);
    let (status, resp) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                 "params": { "_meta": { "progressToken": "p1" } } }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
}

#[tokio::test]
async fn a_legacy_requests_empty_meta_object_is_still_served() {
    // The other shape a legacy `_meta` can take: present, but with nothing in it (no progress
    // token opted in). Still legacy — an empty object carries neither modern required key.
    let app = app(test_state().await);
    let (status, resp) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                 "params": { "_meta": {} } }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["tools"][0]["name"], "echo");
}

#[tokio::test]
async fn a_broken_modern_meta_naming_client_capabilities_but_no_protocol_version_still_gets_the_keyed_error()
 {
    // The trap the #157 fix must not fall into: `_meta` naming `clientCapabilities` but not
    // `protocolVersion` is a **malformed modern** request, not a legacy one — a legacy `_meta`
    // never carries a modern namespaced key at all. It must fail with the same keyed `-32602`
    // an ordinary modern request missing `protocolVersion` gets, not be silently reinterpreted
    // as legacy and served under capabilities the client never actually declared.
    let app = app(test_state().await);
    let (status, resp) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                 "params": { "_meta": {
                     "io.modelcontextprotocol/clientCapabilities": {}
                 } } }),
        Some("2026-07-28"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("io.modelcontextprotocol/protocolVersion"),
        "the error must name the specific missing key: {resp}"
    );
}

#[tokio::test]
async fn a_legacy_clients_progress_token_reaches_the_handlers_context() {
    // Not just "the request succeeds" — the whole point of a legacy `_meta.progressToken` is
    // that `McpCtx::progress` picks it up and emits `notifications/progress` carrying it back.
    let progress_tool = ToolDef::from_handler(
        "with_progress",
        "Emits one notifications/progress before completing",
        json!({ "type": "object" }),
        |ctx: McpCtx, _args| async move {
            ctx.progress(0.5, Some(1.0), Some("halfway"));
            Ok(ToolResult::json(json!({ "done": true })))
        },
    );
    let app = Mcp::new("legacy-progress-test")
        .add_tool(progress_tool)
        .routes("/mcp")
        .with_state(test_state().await);

    let resp = send(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                 "params": { "name": "with_progress", "arguments": {},
                              "_meta": { "progressToken": "legacy-tok" } } }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream",
        "a call that emits progress answers on an SSE stream, same as a modern client's"
    );
    let mut stream = resp.into_body().into_data_stream();
    let progress_frame = next_sse_frame(&mut stream).await;
    assert!(
        progress_frame.contains("notifications/progress"),
        "got: {progress_frame:?}"
    );
    assert!(
        progress_frame.contains("\"progressToken\":\"legacy-tok\""),
        "the token from the legacy request's `_meta` must be the one echoed back: \
         {progress_frame:?}"
    );
    let final_frame = next_sse_frame(&mut stream).await;
    assert!(
        final_frame.contains("\"done\":true"),
        "got: {final_frame:?}"
    );
}

#[tokio::test]
async fn require_request_metadata_does_not_make_legacy_clients_unreachable() {
    // Issue #157's follow-up: `require_request_metadata()` demands `Mcp-Method` on every
    // request, but that header is a 2026-07-28 addition — a legacy client has no way to send
    // it. Before this fix, `initialize` succeeded (exempt from the check) and the client's very
    // next request, `tools/list`, was refused with -32020 for a header it structurally cannot
    // send. The flag now applies to modern requests only, so the whole handshake-through-call
    // sequence a legacy client actually performs must work exactly as it does without the flag.
    let app = strict_modern_app(test_state().await);

    let (status, resp) = post(&app, &legacy_initialize_body(), None).await;
    assert_eq!(status, StatusCode::OK, "{resp}");

    let (status, resp) = post(
        &app,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
        Some("2025-11-25"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["result"]["tools"][0]["name"], "echo");
}

#[tokio::test]
async fn require_request_metadata_still_holds_a_modern_client_to_the_headers() {
    // The fix above must not neuter the flag for the clients it was built for: a *modern*
    // request that omits a required header is still refused. `post`/`send` never set
    // `Mcp-Method`, which under `Strictness::Required` is itself the missing header.
    let app = strict_modern_app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                       "params": { "_meta": onrush_mcp::request_meta() } });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32020, "{resp}");
}

#[tokio::test]
async fn a_modern_client_missing_both_meta_keys_still_gets_the_keyed_diagnostic() {
    // The caveat in the #157 fix: an absent/empty `_meta` can't tell a legacy client apart from
    // a modern one that simply forgot `_meta` — both look the same there. Left alone, that
    // ambiguity would route this to the legacy path's `-32022 Unsupported protocol version`,
    // which is a worse diagnostic for exactly the client the keyed `-32602` was written for. The
    // `MCP-Protocol-Version` header breaks the tie: no legacy client ever sends a *modern*
    // revision in it (the header didn't exist in its era), so this must still get
    // `RequestMeta::parse`'s keyed error naming `protocolVersion`.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                       "params": { "_meta": {} } });
    let (status, resp) = post(&app, &body, Some("2026-07-28")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32602, "{resp}");
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("io.modelcontextprotocol/protocolVersion"),
        "the error must name the specific missing key: {resp}"
    );
}

#[tokio::test]
async fn a_meta_that_is_not_an_object_is_rejected_not_served_as_legacy() {
    // The second caveat: `_meta: null` or `_meta: 42` isn't legacy-shaped — a legacy `_meta` is
    // always an object, even an empty one — it's malformed. Classifying it as legacy anyway (the
    // pre-fix behavior) served it `200`, silently accepting garbage the modern parser would
    // reject outright.
    let app = app(test_state().await);
    for meta in [Value::Null, json!(42)] {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                           "params": { "_meta": meta } });
        let (status, resp) = post(&app, &body, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        assert_eq!(resp["error"]["code"], -32602, "{resp}");
    }
}

#[tokio::test]
async fn a_rejection_is_logged_with_its_code_and_method_but_never_the_params() {
    // Issue #164: a rejected request used to log nothing, so telling the four causes apart from
    // the server side needed a client-side traffic capture (the round trip #157 actually cost).
    // Pin that a rejection now logs enough to diagnose it — and, just as important, that the
    // arguments a `tools/call` carries (application data, not a diagnostic) never appear.
    let (logs, _guard) = capture_logs();
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": "echo",
                                   "arguments": { "hello": "do-not-log-me" } } });
    // A legacy-shaped call naming a protocol revision this server doesn't serve at all — refused
    // before it ever reaches the tool, with `-32022`.
    let (status, resp) = post(&app, &body, Some("2025-03-26")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    assert_eq!(resp["error"]["code"], -32022, "{resp}");

    let logs = logs.contents();
    assert!(
        logs.contains("-32022"),
        "expected the code in the log: {logs}"
    );
    assert!(
        logs.contains("tools/call"),
        "expected the method in the log: {logs}"
    );
    assert!(
        !logs.contains("do-not-log-me") && !logs.contains("hello"),
        "the request's `params` must never reach the log: {logs}"
    );
}

/// A tool that hands back whatever JSON value `arguments.value` carries. Its bare shapes —
/// string, array, number, bool, null — are what 2025-11-25 rejects as `structuredContent`;
/// an object is the one shape both eras accept.
fn value_tool() -> ToolDef {
    ToolDef::from_handler(
        "value",
        "Echo back arguments.value verbatim",
        json!({ "type": "object", "properties": { "value": {} } }),
        |_ctx: McpCtx, args| async move { Ok(ToolResult::json(args["value"].clone())) },
    )
}

fn value_app(state: AppState) -> axum::Router {
    Mcp::new("legacy-structured-content-test")
        .add_tool(value_tool())
        .routes("/mcp")
        .with_state(state)
}

/// POST a `tools/call` for the `value` tool carrying `value`, in the given era, and return its
/// `result`.
async fn call_value(app: &axum::Router, value: Value, legacy: bool) -> Value {
    let mut params = json!({ "name": "value", "arguments": { "value": value } });
    let version = if legacy {
        "2025-11-25"
    } else {
        params["_meta"] = onrush_mcp::request_meta();
        "2026-07-28"
    };
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let (status, resp) = post(app, &body, Some(version)).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    resp["result"].clone()
}

#[tokio::test]
async fn a_legacy_client_gets_no_structured_content_for_a_bare_string_result() {
    // The bug this fix exists for: Claude Desktop's schema validator rejects a bare-string
    // `structuredContent` outright, so a legacy caller must not receive one at all — the text
    // block still carries the value.
    let app = value_app(test_state().await);
    let result = call_value(&app, json!("boom"), true).await;
    assert!(result.get("structuredContent").is_none(), "{result}");
    assert_eq!(result["content"][0]["text"], "boom");
    assert_eq!(result["isError"], false);
}

#[tokio::test]
async fn a_modern_client_still_gets_the_bare_string_as_structured_content() {
    // The fix must not touch the modern path: 2026-07-28 explicitly permits a bare value, and
    // `protocol.rs`'s own `tool_result_does_not_double_encode_a_string` pins the same fact at
    // the unit level.
    let app = value_app(test_state().await);
    let result = call_value(&app, json!("boom"), false).await;
    assert_eq!(result["structuredContent"], "boom");
    assert_eq!(result["content"][0]["text"], "boom");
}

#[tokio::test]
async fn a_legacy_client_gets_no_structured_content_for_a_bare_array_result() {
    // The production report (`list_reports`) hit this shape specifically: 2025-11-25 says
    // "object", and an array is not one either.
    let app = value_app(test_state().await);
    let result = call_value(&app, json!([1, 2, 3]), true).await;
    assert!(result.get("structuredContent").is_none(), "{result}");
    assert_eq!(result["content"][0]["text"], "[1,2,3]");
}

#[tokio::test]
async fn a_modern_client_still_gets_the_bare_array_as_structured_content() {
    let app = value_app(test_state().await);
    let result = call_value(&app, json!([1, 2, 3]), false).await;
    assert_eq!(result["structuredContent"], json!([1, 2, 3]));
}

#[tokio::test]
async fn a_legacy_client_gets_no_structured_content_for_a_bare_scalar_or_null_result() {
    // `ToolResult::json` never double-quotes a string and passes every other `Value` variant
    // straight through, so a number/bool/null are just as reachable as a string or array — and
    // just as illegal as `structuredContent` under 2025-11-25's "must be an object" rule.
    let app = value_app(test_state().await);
    for (value, text) in [
        (json!(42), "42"),
        (json!(true), "true"),
        (Value::Null, "null"),
    ] {
        let result = call_value(&app, value.clone(), true).await;
        assert!(
            result.get("structuredContent").is_none(),
            "value {value:?}: {result}"
        );
        assert_eq!(
            result["content"][0]["text"], text,
            "value {value:?} must still reach the client as text: {result}"
        );
    }
}

#[tokio::test]
async fn an_object_valued_result_is_identical_for_both_eras() {
    // The one shape that was always legal for a legacy client must be completely unaffected by
    // this fix — same `structuredContent`, same everything else in the result.
    let app = value_app(test_state().await);
    let object = json!({ "id": 1, "title": "T" });
    let legacy_result = call_value(&app, object.clone(), true).await;
    let modern_result = call_value(&app, object.clone(), false).await;
    assert_eq!(
        legacy_result, modern_result,
        "legacy vs modern result for an object value"
    );
    assert_eq!(legacy_result["structuredContent"], object);
}
