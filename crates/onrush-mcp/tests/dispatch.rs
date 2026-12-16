//! End-to-end tests for the onrush-mcp POST transport + dispatch, driven through axum —
//! the same `oneshot` harness onrush-introspect uses.

mod common;

use std::time::Duration;

use axum::body::{Body, BodyDataStream, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_mcp::{Mcp, ToolDef, ToolResult};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tokio_stream::StreamExt as _;
use tower::ServiceExt;

// A trivial model so the Repo has a schema to connect to; its contents are irrelevant here.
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

/// An app exposing a single `echo` tool that returns its arguments unchanged.
fn echo_app(state: AppState) -> axum::Router {
    let echo = common::echo_tool();
    Mcp::new("test-server")
        .add_tool(echo)
        .routes("/mcp")
        .with_state(state)
}

/// The same server with `Mcp::modern_only()`: no `initialize` handshake, and every request must
/// declare its own `_meta`. The default is dual-era (it also serves legacy clients — see
/// `tests/legacy.rs`), so the tests below that pin *modern-only* refusals use this fixture rather
/// than `echo_app`.
fn modern_only_echo_app(state: AppState) -> axum::Router {
    let echo = common::echo_tool();
    Mcp::new("test-server")
        .add_tool(echo)
        .modern_only()
        .routes("/mcp")
        .with_state(state)
}

/// Send a JSON body and return the raw response. Attaches the standard
/// `Mcp-Method`/`Mcp-Name`/`MCP-Protocol-Version` headers a conforming client sends alongside it
/// (`onrush_mcp::standard_headers`) — tests that want to exercise a *missing/mismatched* header
/// build the request by hand instead of going through this helper.
async fn send(app: &axum::Router, body: Value) -> axum::response::Response {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

/// Send a JSON-RPC request and parse the `200 OK` JSON response.
async fn rpc(app: &axum::Router, body: Value) -> Value {
    let resp = send(app, body).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Send a JSON-RPC request expected to answer a JSON-RPC *error* and return its HTTP status
/// alongside the parsed body — the 2026-07-28 transport maps several error codes to a non-`200`
/// status (`400`/`404`; see `transport::mod::http_status_for`), so error-path tests check both.
async fn rpc_err(app: &axum::Router, body: Value) -> (StatusCode, Value) {
    let resp = send(app, body).await;
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Merge the required per-request `_meta` (current protocol version + empty client
/// capabilities) into `params` — every request needs this now that MCP has no `initialize`
/// handshake (2026-07-28 statelessness).
fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

/// Like [`with_meta`], additionally merging `extra_meta`'s keys into `_meta` — for the tests
/// below that also need `io.modelcontextprotocol/logLevel` or `progressToken` set.
fn with_meta_extra(mut params: Value, extra_meta: Value) -> Value {
    let mut meta = onrush_mcp::request_meta();
    if let (Value::Object(meta_map), Value::Object(extra_map)) = (&mut meta, extra_meta) {
        meta_map.extend(extra_map);
    }
    params["_meta"] = meta;
    params
}

/// Read one full SSE frame (terminated by a blank line) off `stream`, bounded by a 2s timeout —
/// the same technique `onrush-web`'s dev-reload SSE tests use.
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

#[tokio::test]
async fn initialize_always_fails_naming_the_supported_versions() {
    // On a `modern_only()` server `initialize` is kept only long enough to tell a legacy client
    // (or a human) exactly which versions this server does speak. The default server answers the
    // handshake instead — see `tests/legacy.rs`.
    let app = modern_only_echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" } }),
    )
    .await;
    // -32022 is one of the spec's HTTP-`400`-pinned codes, even on this legacy-compat path.
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32022);
    assert_eq!(resp["error"]["data"]["requested"], "2025-06-18");
    assert_eq!(
        resp["error"]["data"]["supported"],
        json!(onrush_mcp::PROTOCOL_VERSION),
        "a modern-only server names only the modern revisions"
    );
}

#[tokio::test]
async fn discover_advertises_versions_capabilities_and_server_info() {
    let app = echo_app(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": with_meta(json!({})) }),
    )
    .await;
    // Pinned against the literal wire strings, not just the constants — a self-reference wouldn't
    // catch a regression to the wrong revision. Both eras, because the default server is dual-era.
    assert_eq!(
        resp["result"]["supportedVersions"],
        json!(["2026-07-28", "2025-11-25"])
    );
    assert_eq!(
        resp["result"]["supportedVersions"],
        json!(onrush_mcp::supported_versions(true))
    );
    assert_eq!(
        resp["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(resp["result"]["resultType"], "complete");
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "test-server"
    );
    assert_eq!(resp["result"]["cacheScope"], "public");
    assert!(resp["result"]["ttlMs"].as_u64().unwrap() > 0);
    // No `.instructions(...)` was configured on this server — the key must be absent entirely,
    // not `null` (guards the `Option` branch in `McpServer::discover_result`).
    assert!(resp["result"].get("instructions").is_none());
}

#[tokio::test]
async fn discover_carries_configured_instructions() {
    let echo = common::echo_tool();
    let app = Mcp::new("instructed-server")
        .instructions("Call `echo` to test the round trip.")
        .add_tool(echo)
        .routes("/mcp")
        .with_state(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(
        resp["result"]["instructions"],
        "Call `echo` to test the round trip."
    );
}

#[tokio::test]
async fn a_request_with_no_meta_is_a_minus_32602_naming_the_fix() {
    // On a `modern_only()` server, absent `_meta` really is a malformed request. The code is
    // fixed by the spec ("a request missing any required field is malformed; the server MUST
    // reject it with JSON-RPC error code -32602"), so the *data* is where the version information
    // goes — `supported` on every one of these, so a client or an operator can tell this is a
    // protocol-revision disagreement without reading onrush's source. (On the *default* dual-era
    // server the same request is served as legacy instead — see `tests/legacy.rs`.)
    let app = modern_only_echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(msg.contains("io.modelcontextprotocol/protocolVersion"));
    assert_eq!(resp["error"]["data"]["supported"][0], "2026-07-28");
}

#[tokio::test]
async fn a_legacy_shaped_request_reports_the_revision_it_asked_for() {
    // The shape a pre-2026-07-28 client sends on every request: its version at
    // `params.protocolVersion`, no `_meta`. A dual-era server would serve this; a `modern_only()`
    // one refuses it, and the refusal has to be actionable — so it names the revision (in the
    // message and in `data.requested`) *and* the setting that turned it away.
    let app = modern_only_echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": { "protocolVersion": "2025-06-18", "capabilities": {} } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(msg.contains("2025-06-18"), "{msg}");
    assert!(msg.contains("modern_only"), "{msg}");
    assert_eq!(resp["error"]["data"]["requested"], "2025-06-18");
    assert_eq!(resp["error"]["data"]["supported"][0], "2026-07-28");
}

#[tokio::test]
async fn a_request_with_an_unsupported_protocol_version_is_a_minus_32022() {
    let app = echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": { "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "1900-01-01",
                    "io.modelcontextprotocol/clientCapabilities": {},
                } } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32022);
    assert_eq!(resp["error"]["data"]["requested"], "1900-01-01");
}

/// `serverInfo.version` is the app's own version when the app sets it (`rush gen mcp` passes
/// `env!("CARGO_PKG_VERSION")`); with no `.version(..)` it is the onrush version.
#[tokio::test]
async fn server_info_version_is_the_apps_when_set() {
    let app = Mcp::new("versioned")
        .version("4.5.6")
        .add_tool(common::echo_tool())
        .routes("/mcp")
        .with_state(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
        "4.5.6"
    );
}

#[tokio::test]
async fn tools_list_returns_registered_tools() {
    let app = echo_app(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "echo");
    assert_eq!(tools[0]["inputSchema"]["type"], "object");
    assert_eq!(resp["result"]["resultType"], "complete");
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    // `tools/list` is a CacheableResult (spec: server/utilities/caching) — it's a static
    // registry identical for every caller, so "public" with a positive TTL.
    assert_eq!(resp["result"]["cacheScope"], "public");
    assert!(resp["result"]["ttlMs"].as_u64().unwrap() > 0);
}

/// Caching spec, `tools/list`: "SHOULD return tools in a deterministic order" — it "enables
/// client-side caching" and "improves LLM prompt-cache hit rates." onrush generates `tools/list`
/// from a `Vec<ToolDef>` built in `.add_tool(...)` registration order (never a `HashMap`, whose
/// iteration order is randomized per-process), so registering three tools in a deliberately
/// non-alphabetical, non-registration-adjacent order must come back in exactly that order —
/// pinned here so a future change that routes registration through a `HashMap`/`HashSet` (which
/// would silently reorder tools per-process, breaking this SHOULD with an otherwise-green suite)
/// gets caught.
#[tokio::test]
async fn tools_list_order_is_deterministic_registration_order_not_alphabetical() {
    let mk = |name: &'static str| {
        ToolDef::from_handler(
            name,
            "a trivial tool",
            json!({ "type": "object", "additionalProperties": true }),
            |_ctx, args| async move { Ok(ToolResult::json(args)) },
        )
    };
    let app = Mcp::new("order-test-server")
        .add_tool(mk("echo"))
        .add_tool(mk("zzz_last"))
        .add_tool(mk("aaa_first"))
        .routes("/mcp")
        .with_state(test_state().await);

    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let names: Vec<&str> = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    // Registration order, not alphabetical (which would be ["aaa_first", "echo", "zzz_last"]) —
    // proves the list isn't accidentally sorted either.
    assert_eq!(names, ["echo", "zzz_last", "aaa_first"]);
}

#[tokio::test]
async fn tools_call_runs_the_handler() {
    let app = echo_app(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": with_meta(json!({ "name": "echo", "arguments": { "hello": "world" } })) }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(
        resp["result"]["structuredContent"],
        json!({ "hello": "world" })
    );
}

#[tokio::test]
async fn tool_handler_reads_the_calling_clients_meta_off_ctx() {
    // The seam §3's per-request `_meta` was parsed for: a handler can read `clientInfo` /
    // `clientCapabilities` off `McpCtx` without the transport threading them through any other
    // way (e.g. a future capability gate reads `ctx.client_capabilities()` here too).
    let whoami = ToolDef::from_handler(
        "whoami",
        "Report the caller's declared clientInfo",
        json!({ "type": "object" }),
        |ctx: onrush_mcp::McpCtx, _args| async move {
            let name = ctx
                .client_info()
                .map(|i| i.name.clone())
                .unwrap_or_else(|| "<none>".to_string());
            let has_experimental = ctx.client_capabilities().experimental.is_some();
            Ok(ToolResult::json(
                json!({ "clientName": name, "hasExperimental": has_experimental }),
            ))
        },
    );
    let app = Mcp::new("whoami-server")
        .add_tool(whoami)
        .routes("/mcp")
        .with_state(test_state().await);
    let mut params = json!({ "name": "whoami", "arguments": {} });
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": onrush_mcp::PROTOCOL_VERSION[0],
        "io.modelcontextprotocol/clientCapabilities": { "experimental": { "foo": true } },
        "io.modelcontextprotocol/clientInfo": { "name": "acme-client", "version": "1.0.0" },
    });
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }),
    )
    .await;
    assert_eq!(
        resp["result"]["structuredContent"]["clientName"],
        "acme-client"
    );
    assert_eq!(resp["result"]["structuredContent"]["hasExperimental"], true);
}

#[tokio::test]
async fn unknown_tool_is_a_minus_32602() {
    let app = echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": with_meta(json!({ "name": "nope", "arguments": {} })) }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn unknown_method_is_a_minus_32601() {
    // The spec pins an unimplemented method to `404` specifically (distinguishing "this modern
    // server doesn't have that method" from a legacy HTTP+SSE server's unrelated `404`).
    let app = echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/frobnicate",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(resp["error"]["code"], -32601);
}

#[tokio::test]
async fn ping_is_gone_in_2026_07_28() {
    // `ping` was a 2025-era method (not present anywhere in the 2026-07-28 schema); onrush no
    // longer special-cases it, so it falls through to the ordinary unknown-method handler.
    let app = echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "ping", "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(resp["error"]["code"], -32601);
}

#[tokio::test]
async fn resources_subscribe_and_unsubscribe_are_gone_in_2026_07_28() {
    // `resources/subscribe`/`resources/unsubscribe` were 2025-era methods, replaced outright by
    // `subscriptions/listen`'s `resourceSubscriptions` opt-in (this batch's §1) — onrush no
    // longer special-cases either name, so both fall through to the ordinary unknown-method
    // handler, exactly like `ping` above. Regression test: nothing should ever reintroduce them.
    let app = echo_app(test_state().await);
    for method in ["resources/subscribe", "resources/unsubscribe"] {
        let (status, resp) = rpc_err(
            &app,
            json!({ "jsonrpc": "2.0", "id": 6, "method": method,
                    "params": with_meta(json!({ "uri": "r://x" })) }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "method: {method}");
        assert_eq!(resp["error"]["code"], -32601, "method: {method}");
    }
}

#[tokio::test]
async fn a_notification_is_acked_with_202_and_no_body() {
    let app = echo_app(test_state().await);
    // No `id` → a notification → 202 Accepted, empty body. Notifications carry no `_meta`
    // requirement (they're fire-and-forget; there's no response to reject through).
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "method": "notifications/message" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    assert!(bytes.is_empty());
}

#[tokio::test]
async fn a_guard_turns_a_call_into_a_tool_error() {
    let state = test_state().await;
    let guarded = Mcp::new("guarded")
        .add_tool(ToolDef::from_handler(
            "echo",
            "echo",
            json!({ "type": "object" }),
            |_ctx, args| async move { Ok(ToolResult::json(args)) },
        ))
        .guard(|_ctx| Err("disabled here".to_string()))
        .routes("/mcp")
        .with_state(state);

    let resp = rpc(
        &guarded,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta(json!({ "name": "echo", "arguments": {} })) }),
    )
    .await;
    // A guard refusal is a tool error, not a JSON-RPC error.
    assert_eq!(resp["result"]["isError"], true);
    assert_eq!(resp["result"]["content"][0]["text"], "disabled here");
}

#[tokio::test]
async fn responses_certify_pipeline_coverage() {
    // MCP mounts live outside browser_pipeline/api_pipeline by design, so `Mcp::routes`
    // must certify its responses to `pipeline_coverage_guard` — otherwise every scaffolded
    // app logs a false CSRF alarm per MCP route and strict coverage 500s all MCP traffic.
    let app = echo_app(test_state().await);
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    assert!(
        resp.extensions()
            .get::<onrush_web::middleware::PipelineCovered>()
            .is_some(),
        "Mcp::routes must mark its responses PipelineCovered"
    );

    // And end to end: with the guard layered app-wide (as `Onrush::serve` does), an MCP
    // POST still answers 200 because the marker short-circuits the guard.
    let guarded = echo_app(test_state().await).layer(axum::middleware::from_fn(
        onrush_web::middleware::pipeline_coverage_guard,
    ));
    let resp = send(
        &guarded,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn logging_set_level_is_gone_in_2026_07_28() {
    // `logging/setLevel` does not exist anywhere in the 2026-07-28 schema (log level moved
    // per-request, into `_meta.io.modelcontextprotocol/logLevel`) — same shape as the `ping`
    // regression test above.
    let app = echo_app(test_state().await);
    let (status, resp) = rpc_err(
        &app,
        json!({ "jsonrpc": "2.0", "id": 6, "method": "logging/setLevel",
                "params": with_meta(json!({ "level": "info" })) }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(resp["error"]["code"], -32601);
}

#[tokio::test]
async fn notifications_roots_list_changed_has_no_special_handling() {
    // `notifications/roots/list_changed` (a client→server notification in earlier revisions,
    // removed in 2026-07-28) was never implemented — it gets exactly the same treatment as any
    // other unrecognized notification: a quiet `202 Accepted`, never a method-not-found error
    // (notifications never get one) and never any server-side effect.
    let app = echo_app(test_state().await);
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    assert!(bytes.is_empty());
}

/// A tool that unconditionally calls the deprecated `ctx.log` — used to prove the spec's MUST
/// NOT ("servers MUST NOT emit `notifications/message` for a request that did not include
/// [`io.modelcontextprotocol/logLevel`]") is enforced by the framework itself, not by handler
/// discipline: this handler tries to violate it on every single call.
#[allow(deprecated)]
fn log_tool() -> ToolDef {
    ToolDef::from_handler(
        "maybe_log",
        "Always calls ctx.log, regardless of whether the caller asked for logs",
        json!({ "type": "object" }),
        |ctx: onrush_mcp::McpCtx, _args| async move {
            ctx.log(
                onrush_mcp::LoggingLevel::Warning,
                Some("test"),
                json!({ "x": 1 }),
            );
            Ok(ToolResult::json(json!({ "done": true })))
        },
    )
}

#[tokio::test]
#[allow(deprecated)] // exercising the deprecated-but-still-functional `.logging()` opt-in
async fn logging_must_not_emit_without_a_requested_log_level_but_does_emit_when_requested() {
    let app = Mcp::new("log-server")
        .logging()
        .add_tool(log_tool())
        .routes("/mcp")
        .with_state(test_state().await);

    // No `_meta.io.modelcontextprotocol/logLevel` at all: the response must be the ordinary
    // single JSON object — no `notifications/message` anywhere, because none was ever emitted.
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta(json!({ "name": "maybe_log", "arguments": {} })) }),
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["result"]["structuredContent"]["done"], true);

    // Same tool, same unconditional `ctx.log` call — but this request opted in at `info` (at or
    // below the emitted `warning`), so this time the response is an SSE stream carrying the
    // queued `notifications/message` before the final result. Proves the absence above wasn't
    // just a broken emitter — the MUST NOT is a real gate, not a tautology.
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": with_meta_extra(
                    json!({ "name": "maybe_log", "arguments": {} }),
                    json!({ "io.modelcontextprotocol/logLevel": "info" }),
                ) }),
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let mut stream = resp.into_body().into_data_stream();
    let first = next_sse_frame(&mut stream).await;
    assert!(first.contains("notifications/message"), "got: {first:?}");
    assert!(first.contains("\"level\":\"warning\""), "got: {first:?}");
    assert!(first.contains("\"logger\":\"test\""), "got: {first:?}");
    let second = next_sse_frame(&mut stream).await;
    assert!(second.contains("\"id\":2"), "got: {second:?}");
    assert!(second.contains("\"done\":true"), "got: {second:?}");
}

/// The spec's Logging Capabilities section is a MUST ("servers that emit log message
/// notifications MUST declare the `logging` capability"): a server that never called
/// `Mcp::logging()` must never emit `notifications/message`, no matter how enthusiastically a
/// handler calls `ctx.log` or how eagerly a request opts in via `_meta.logLevel` — this is the
/// third structural condition `ctx.log` checks, ahead of (and independent from) the per-request
/// opt-in the sibling test above already pins.
#[tokio::test]
async fn logging_stays_a_no_op_on_a_server_that_never_declared_the_capability() {
    // Deliberately no `.logging()` here — otherwise identical to the emitting case above.
    let app = Mcp::new("log-server")
        .add_tool(log_tool())
        .routes("/mcp")
        .with_state(test_state().await);

    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta_extra(
                    json!({ "name": "maybe_log", "arguments": {} }),
                    json!({ "io.modelcontextprotocol/logLevel": "info" }),
                ) }),
    )
    .await;
    // Would be `text/event-stream` carrying `notifications/message` if the server had declared
    // `.logging()` — see the sibling test above. Without it, the response must be the ordinary
    // single JSON object.
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
}

/// `server/discover`'s `capabilities.logging` is present exactly when `Mcp::logging()` was
/// called — never a guess, never independent of what `ctx.log` can actually emit.
#[tokio::test]
#[allow(deprecated)] // exercising the deprecated-but-still-functional `.logging()` opt-in
async fn discover_advertises_the_logging_capability_only_when_declared() {
    let without = Mcp::new("no-logging-server")
        .routes("/mcp")
        .with_state(test_state().await);
    let resp = rpc(
        &without,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert!(
        resp["result"]["capabilities"].get("logging").is_none(),
        "got: {resp:?}"
    );

    let with = Mcp::new("logging-server")
        .logging()
        .routes("/mcp")
        .with_state(test_state().await);
    let resp = rpc(
        &with,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(resp["result"]["capabilities"]["logging"], json!({}));
}

#[tokio::test]
async fn progress_notification_arrives_only_on_its_own_requests_stream() {
    // §2 of this batch: `notifications/progress` continues to flow on the response stream of
    // the request it relates to, never on an unrelated (even concurrently open)
    // `subscriptions/listen` stream.
    let progress_tool = ToolDef::from_handler(
        "with_progress",
        "Emits one notifications/progress before completing",
        json!({ "type": "object" }),
        |ctx: onrush_mcp::McpCtx, _args| async move {
            ctx.progress(0.5, Some(1.0), Some("halfway"));
            Ok(ToolResult::json(json!({ "done": true })))
        },
    );
    let app = Mcp::new("progress-server")
        .add_tool(progress_tool)
        .routes("/mcp")
        .with_state(test_state().await);

    // Open a `subscriptions/listen` stream, opted into everything, *before* the call below —
    // live and listening the whole time the progress-emitting call runs.
    let listen_resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 100, "method": "subscriptions/listen",
                "params": with_meta(json!({ "notifications": {
                    "toolsListChanged": true, "promptsListChanged": true,
                    "resourcesListChanged": true, "resourceSubscriptions": ["r://x"],
                } })) }),
    )
    .await;
    assert_eq!(
        listen_resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let mut listen_stream = listen_resp.into_body().into_data_stream();
    let ack = next_sse_frame(&mut listen_stream).await;
    assert!(ack.contains("notifications/subscriptions/acknowledged"));

    // Now the request that actually emits progress — on its own stream, tagged with `id: 1`.
    let call_resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta_extra(
                    json!({ "name": "with_progress", "arguments": {} }),
                    json!({ "progressToken": "tok-1" }),
                ) }),
    )
    .await;
    assert_eq!(
        call_resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let mut call_stream = call_resp.into_body().into_data_stream();
    let progress_frame = next_sse_frame(&mut call_stream).await;
    assert!(
        progress_frame.contains("notifications/progress"),
        "got: {progress_frame:?}"
    );
    assert!(
        progress_frame.contains("\"progressToken\":\"tok-1\""),
        "got: {progress_frame:?}"
    );
    assert!(
        progress_frame.contains("\"progress\":0.5"),
        "got: {progress_frame:?}"
    );
    let final_frame = next_sse_frame(&mut call_stream).await;
    assert!(final_frame.contains("\"id\":1"), "got: {final_frame:?}");
    assert!(
        final_frame.contains("\"done\":true"),
        "got: {final_frame:?}"
    );

    // The critical negative assertion: the `subscriptions/listen` stream opened above — live
    // the entire time — must never receive the progress notification (or anything else).
    let leaked = tokio::time::timeout(Duration::from_millis(200), listen_stream.next()).await;
    assert!(
        leaked.is_err(),
        "notifications/progress for request id 1 leaked onto the unrelated subscriptions/listen \
         stream: {leaked:?}"
    );
}

#[tokio::test]
async fn progress_is_a_no_op_without_a_progress_token() {
    // A progress notification is meaningless without the token the client used to opt in
    // (spec's own `progressToken` correlation) — calling `ctx.progress` on a request that never
    // set one must not turn the response into an SSE stream at all.
    let progress_tool = ToolDef::from_handler(
        "with_progress",
        "Emits one notifications/progress before completing",
        json!({ "type": "object" }),
        |ctx: onrush_mcp::McpCtx, _args| async move {
            ctx.progress(0.5, None, None);
            Ok(ToolResult::json(json!({ "done": true })))
        },
    );
    let app = Mcp::new("progress-server")
        .add_tool(progress_tool)
        .routes("/mcp")
        .with_state(test_state().await);
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta(json!({ "name": "with_progress", "arguments": {} })) }),
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
}

#[tokio::test]
#[allow(deprecated)] // exercising the deprecated-but-still-functional `.logging()` opt-in
async fn message_notification_arrives_only_on_its_own_requests_stream_never_on_listen() {
    // The sibling case to `progress_notification_arrives_only_on_its_own_requests_stream`:
    // `notifications/message` is just as request-scoped as `notifications/progress` — the
    // server/utilities/logging spec's request-scoping MUST NOT ("MUST NOT be delivered on a
    // `subscriptions/listen` stream or any stream other than the one carrying the response to
    // the request that set the log level") is otherwise only covered by analogy to the progress
    // case. This test calls both `ctx.progress` and `ctx.log` from the same handler and proves
    // an open `subscriptions/listen` stream — live the entire time — receives neither.
    let both_tool = ToolDef::from_handler(
        "with_progress_and_log",
        "Emits notifications/progress and notifications/message before completing",
        json!({ "type": "object" }),
        |ctx: onrush_mcp::McpCtx, _args| async move {
            ctx.progress(0.5, Some(1.0), Some("halfway"));
            ctx.log(
                onrush_mcp::LoggingLevel::Warning,
                Some("test"),
                json!({ "x": 1 }),
            );
            Ok(ToolResult::json(json!({ "done": true })))
        },
    );
    let app = Mcp::new("progress-and-log-server")
        .logging()
        .add_tool(both_tool)
        .routes("/mcp")
        .with_state(test_state().await);

    // Open a `subscriptions/listen` stream, opted into everything, *before* the call below —
    // live and listening the whole time the progress/log-emitting call runs.
    let listen_resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 101, "method": "subscriptions/listen",
                "params": with_meta(json!({ "notifications": {
                    "toolsListChanged": true, "promptsListChanged": true,
                    "resourcesListChanged": true, "resourceSubscriptions": ["r://x"],
                } })) }),
    )
    .await;
    let mut listen_stream = listen_resp.into_body().into_data_stream();
    let ack = next_sse_frame(&mut listen_stream).await;
    assert!(ack.contains("notifications/subscriptions/acknowledged"));

    // The call itself: both `progressToken` and `io.modelcontextprotocol/logLevel` are set, so
    // both `ctx.progress` and `ctx.log` actually emit — on this request's own stream, tagged
    // with `id: 1`, proving the absence on the listen stream below isn't just a broken emitter.
    let call_resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta_extra(
                    json!({ "name": "with_progress_and_log", "arguments": {} }),
                    json!({
                        "progressToken": "tok-1",
                        "io.modelcontextprotocol/logLevel": "info",
                    }),
                ) }),
    )
    .await;
    assert_eq!(
        call_resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let mut call_stream = call_resp.into_body().into_data_stream();
    let progress_frame = next_sse_frame(&mut call_stream).await;
    assert!(
        progress_frame.contains("notifications/progress"),
        "got: {progress_frame:?}"
    );
    let message_frame = next_sse_frame(&mut call_stream).await;
    assert!(
        message_frame.contains("notifications/message"),
        "got: {message_frame:?}"
    );
    assert!(
        message_frame.contains("\"level\":\"warning\""),
        "got: {message_frame:?}"
    );
    let final_frame = next_sse_frame(&mut call_stream).await;
    assert!(final_frame.contains("\"id\":1"), "got: {final_frame:?}");
    assert!(
        final_frame.contains("\"done\":true"),
        "got: {final_frame:?}"
    );

    // The critical negative assertion: the `subscriptions/listen` stream opened above — live
    // the entire time — must never receive `notifications/message` (or `notifications/progress`,
    // or anything else at all).
    let leaked = tokio::time::timeout(Duration::from_millis(200), listen_stream.next()).await;
    assert!(
        leaked.is_err(),
        "notifications/message (or /progress) for request id 1 leaked onto the unrelated \
         subscriptions/listen stream: {leaked:?}"
    );
}

#[tokio::test]
async fn subscriptions_listen_acknowledges_with_the_requests_own_id_and_never_echoes_a_type() {
    // onrush's tool/resource/prompt registries are frozen at build time and there is no
    // resource-update mechanism (matches `capabilities().{tools,resources,prompts}.listChanged`
    // being `false`), so the acknowledgment's `notifications` must always be empty — the spec's
    // "types the server does not support are omitted" applied honestly to a server that supports
    // none of the four yet, never echoing the client's request back as if it were agreed to.
    let app = echo_app(test_state().await);
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 7, "method": "subscriptions/listen",
                "params": with_meta(json!({ "notifications": {
                    "toolsListChanged": true, "resourceSubscriptions": ["file:///a"],
                } })) }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let mut stream = resp.into_body().into_data_stream();
    let ack = next_sse_frame(&mut stream).await;
    assert!(ack.contains("notifications/subscriptions/acknowledged"));
    assert!(ack.contains("\"io.modelcontextprotocol/subscriptionId\":7"));
    assert!(ack.contains("\"notifications\":{}"), "got: {ack:?}");
    // Neither the requested types nor any other must appear — not even as an echo.
    assert!(!ack.contains("toolsListChanged"), "got: {ack:?}");
    assert!(!ack.contains("resourceSubscriptions"), "got: {ack:?}");
    assert!(!ack.contains("resourcesListChanged"), "got: {ack:?}");
}

#[tokio::test]
async fn subscriptions_listen_still_requires_the_standard_headers() {
    // `subscriptions/listen` goes through the same `Mcp-Method`/`_meta` validation as every
    // other request — it is not a special, unchecked path. Built by hand (not via `send`, which
    // always computes a *correct* `Mcp-Method` from the body) with a deliberately wrong header.
    let app = echo_app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 9, "method": "subscriptions/listen",
                        "params": with_meta(json!({})) });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("mcp-method", "tools/list") // deliberately wrong
        .header("mcp-protocol-version", onrush_mcp::PROTOCOL_VERSION[0])
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(parsed["error"]["code"], -32020);
}

/// The ctx carries the JSON-RPC id (numeric or string, stringified) and a curated set of HTTP
/// request facts; headers outside the allowlist are not exposed.
#[tokio::test]
async fn ctx_exposes_request_id_and_curated_request_facts() {
    use axum::extract::ConnectInfo;
    use onrush_web::observe::RequestId;

    let probe = ToolDef::from_handler(
        "probe",
        "Report request facts",
        json!({ "type": "object", "additionalProperties": true }),
        |ctx, _args| async move {
            Ok(ToolResult::json(json!({
                "request_id": ctx.request_id(),
                "accept_language": ctx.accept_language(),
                "client_ip": ctx.client_ip().map(|ip| ip.to_string()),
                "http_request_id": ctx.http_request_id(),
                "ua": ctx.header("User-Agent"),
                "authorization": ctx.header("authorization"),
                "cookie": ctx.header("cookie"),
            })))
        },
    );
    let app = Mcp::new("test-server")
        .add_tool(probe)
        .routes("/mcp")
        .with_state(test_state().await);

    for (id, expected) in [(json!(7), "7"), (json!("abc"), "abc")] {
        let body = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "probe", "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": onrush_mcp::PROTOCOL_VERSION[0],
                    "io.modelcontextprotocol/clientInfo": { "name": "t", "version": "1" },
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        });
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("accept-language", "pl-PL,pl;q=0.9")
            .header("user-agent", "probe/1")
            .header("cookie", "secret=1");
        for (name, value) in onrush_mcp::standard_headers(&body) {
            req = req.header(name, value);
        }
        let mut req = req
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        req.extensions_mut().insert(RequestId("req-123".into()));
        req.extensions_mut().insert(ConnectInfo(
            "203.0.113.9:4000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let facts = &v["result"]["structuredContent"];
        assert_eq!(facts["request_id"], expected, "{v}");
        assert_eq!(facts["accept_language"], "pl-PL,pl;q=0.9");
        assert_eq!(facts["client_ip"], "203.0.113.9");
        assert_eq!(facts["http_request_id"], "req-123");
        assert_eq!(facts["ua"], "probe/1");
        assert!(facts["authorization"].is_null());
        assert!(facts["cookie"].is_null());
    }
}
