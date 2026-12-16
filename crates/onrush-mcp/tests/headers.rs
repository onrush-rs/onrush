//! End-to-end wire-format tests for the Streamable HTTP transport's 2026-07-28 request-metadata
//! headers: `MCP-Protocol-Version`, `Mcp-Method`, `Mcp-Name`, and `x-mcp-header`-declared
//! `Mcp-Param-{Name}` (SEP-2243) — plus the removal of the `GET`/`DELETE` server-to-client
//! machinery (2026-07-28 dropped protocol-level sessions and the standalone SSE stream) and the
//! Security & Endpoint section's `Origin` validation.

mod common;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use onrush_mcp::{
    Mcp, McpCtx, McpResourceDef, PromptDef, PromptMessage, ResourceContents, ToolDef, ToolResult,
};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt as _;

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

/// An app exposing `echo` (no `x-mcp-header` params) and `execute_sql` (one `x-mcp-header`
/// param, mirroring the spec's own worked example), plus a static resource (`note://static`)
/// and a prompt (`greet`) so the `Mcp-Name` MUST can be exercised on `resources/read` and
/// `prompts/get`, not just `tools/call`.
fn app(state: AppState) -> Router {
    build(state, false)
}

/// The same app with [`Mcp::require_request_metadata`] on: every request-metadata header the
/// spec's Standard Request Headers table calls for is mandatory, so an absent one is a
/// `HeaderMismatch` rather than "no assertion made". Used by every `*_when_required` test below.
fn strict_app(state: AppState) -> Router {
    build(state, true)
}

fn build(state: AppState, require_request_metadata: bool) -> Router {
    let echo = common::echo_tool();
    let execute_sql = ToolDef::from_handler(
        "execute_sql",
        "Execute SQL in a region",
        json!({
            "type": "object",
            "properties": {
                "region": { "type": "string", "x-mcp-header": "Region" },
                "query": { "type": "string" },
            },
            "required": ["region", "query"],
        }),
        |_ctx: McpCtx, args| async move { Ok(ToolResult::json(args)) },
    );
    // A second `x-mcp-header` tool whose annotated property sits two `properties` levels deep
    // (`target.region`) — pins the "nested object properties are permitted as long as every step
    // in the chain is a `properties` key" half of the reachability rule end to end, alongside
    // `execute_sql`'s flat case.
    let execute_sql_nested = ToolDef::from_handler(
        "execute_sql_nested",
        "Execute SQL against a nested target",
        json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "object",
                    "properties": {
                        "region": { "type": "string", "x-mcp-header": "Region" },
                    },
                },
                "query": { "type": "string" },
            },
            "required": ["target", "query"],
        }),
        |_ctx: McpCtx, args| async move { Ok(ToolResult::json(args)) },
    );
    let note =
        McpResourceDef::from_handler("note://static", "Static Note", |_ctx, _m| async move {
            Ok(ResourceContents::text("note://static", "hello"))
        });
    let greet = PromptDef::from_handler("greet", |_ctx: McpCtx, _args| async move {
        Ok(vec![PromptMessage::user("hi")])
    });
    let mcp = Mcp::new("headers-test")
        .add_tool(echo)
        .add_tool(execute_sql)
        .add_tool(execute_sql_nested)
        .add_mcp_resource(note)
        .add_prompt(greet);
    let mcp = if require_request_metadata {
        mcp.require_request_metadata()
    } else {
        mcp
    };
    mcp.routes("/mcp").with_state(state)
}

/// Attach `param_headers(schema, arguments)`'s computed `Mcp-Param-{Name}` headers to `req` —
/// the real production call site [`onrush_mcp::param_headers`] gets, exercised the same way a
/// conforming client would build the header set for `req`'s body.
fn with_param_headers(mut req: Request<Body>, schema: &Value, arguments: &Value) -> Request<Body> {
    for (name, value) in onrush_mcp::param_headers(schema, arguments) {
        req.headers_mut().insert(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(&value).unwrap(),
        );
    }
    req
}

fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

/// Build a raw POST request, optionally attaching extra/overriding headers on top of whatever
/// `onrush_mcp::standard_headers(&body)` would compute — so a test can omit or corrupt exactly
/// one header while leaving the rest spec-correct.
fn post_with(body: &Value, overrides: &[(&str, Option<&str>)]) -> Request<Body> {
    let mut headers: Vec<(String, String)> = onrush_mcp::standard_headers(body)
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    for (name, value) in overrides {
        headers.retain(|(k, _)| k != name);
        if let Some(v) = value {
            headers.push(((*name).to_string(), (*v).to_string()));
        }
    }
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(k, v);
    }
    req.body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

/// Build a raw POST request carrying the spec-correct standard headers plus arbitrary extra
/// headers (e.g. `Origin`/`Host`) `standard_headers` doesn't compute — for tests that need to
/// control a header outside the `Mcp-*` set `post_with` targets.
fn post_with_extra_headers(body: &Value, extra: &[(&str, &str)]) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (k, v) in onrush_mcp::standard_headers(body) {
        req = req.header(k, v);
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    req.body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

async fn json_of(resp: axum::response::Response) -> Value {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn get_on_the_mcp_endpoint_is_405() {
    // 2026-07-28 removed the standalone server-to-client `GET` stream; the spec's backward
    // compatibility section prescribes `405` for a legacy client that still tries one.
    let app = app(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn delete_on_the_mcp_endpoint_is_405() {
    // Likewise for the session-teardown `DELETE` — there are no protocol-level sessions left to
    // tear down.
    let app = app(test_state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/mcp")
                .header("mcp-session-id", "deadbeefdeadbeefdeadbeefdeadbeef")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn a_request_with_a_correct_header_set_succeeds() {
    // Sanity check that `post_with`'s baseline (no overrides) is itself spec-correct, so every
    // failing test below is actually isolating the one header it breaks.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app.oneshot(post_with(&body, &[])).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_request_carrying_none_of_the_metadata_headers_succeeds() {
    // The regression this whole `*_only_when_required` group exists for: a real-world MCP client
    // that doesn't implement SEP-2243 sends none of these headers, and used to get a `400
    // HeaderMismatch` on every POST — an authenticated, otherwise-perfect request rejected for
    // asserting nothing. `_meta` (the body's own copy of the same information) still carries the
    // protocol version, so nothing is actually unknown here.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with(
            &body,
            &[
                ("mcp-method", None),
                ("mcp-name", None),
                ("mcp-protocol-version", None),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_of(resp).await;
    assert!(v["result"]["tools"].is_array());
}

#[tokio::test]
async fn missing_mcp_method_header_is_accepted_but_400_when_required() {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-method", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = strict_app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-method", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Mcp-Method")
    );
}

#[tokio::test]
async fn mcp_method_header_disagreeing_with_body_is_400_header_mismatch() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-method", Some("tools/call"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn missing_mcp_name_header_on_tools_call_is_accepted_but_400_when_required() {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "echo", "arguments": {} })) });
    let resp = app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-name", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = strict_app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-name", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(v["error"]["message"].as_str().unwrap().contains("Mcp-Name"));
}

#[tokio::test]
async fn mcp_name_header_disagreeing_with_body_is_400_header_mismatch() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "echo", "arguments": {} })) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-name", Some("not-echo"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn missing_mcp_name_header_on_resources_read_is_accepted_but_400_when_required() {
    // The Standard Request Headers table names `Mcp-Name` on `resources/read` too, not just
    // `tools/call` — pins the other half of `check_method_and_name`'s method-name guard.
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read",
                        "params": with_meta(json!({ "uri": "note://static" })) });
    let resp = app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-name", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = strict_app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-name", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(v["error"]["message"].as_str().unwrap().contains("Mcp-Name"));
}

#[tokio::test]
async fn mcp_name_header_disagreeing_with_resources_read_uri_is_400_header_mismatch() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/read",
                        "params": with_meta(json!({ "uri": "note://static" })) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-name", Some("note://other"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn missing_mcp_name_header_on_prompts_get_is_accepted_but_400_when_required() {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "prompts/get",
                        "params": with_meta(json!({ "name": "greet" })) });
    let resp = app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-name", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = strict_app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-name", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(v["error"]["message"].as_str().unwrap().contains("Mcp-Name"));
}

#[tokio::test]
async fn mcp_name_header_disagreeing_with_prompts_get_name_is_400_header_mismatch() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "prompts/get",
                        "params": with_meta(json!({ "name": "greet" })) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-name", Some("not-greet"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn missing_protocol_version_header_is_accepted_but_400_when_required() {
    // The spec's own guidance for this one is that a server receiving no header assumes a default
    // version rather than rejecting — and the body's `_meta` carries the authoritative copy.
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-protocol-version", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = strict_app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-protocol-version", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MCP-Protocol-Version")
    );
}

#[tokio::test]
async fn protocol_version_header_disagreeing_with_meta_is_400_header_mismatch() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with(
            &body,
            &[("mcp-protocol-version", Some("2025-06-18"))],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn x_mcp_header_matching_the_body_succeeds() {
    // Mirrors the spec's own `execute_sql`/`Mcp-Param-Region` worked example end to end.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "execute_sql",
                            "arguments": { "region": "us-west1", "query": "SELECT 1" } })) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-param-region", Some("us-west1"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_of(resp).await;
    assert_eq!(v["result"]["isError"], false);
    assert_eq!(v["result"]["structuredContent"]["region"], "us-west1");
}

#[tokio::test]
async fn x_mcp_header_disagreeing_with_the_body_is_400_header_mismatch() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "execute_sql",
                            "arguments": { "region": "us-west1", "query": "SELECT 1" } })) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-param-region", Some("us-east1"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Mcp-Param-Region")
    );
}

#[tokio::test]
async fn x_mcp_header_missing_when_the_body_has_a_value_is_accepted_but_400_when_required() {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "execute_sql",
                            "arguments": { "region": "us-west1", "query": "SELECT 1" } })) });
    let resp = app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-param-region", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = strict_app(test_state().await)
        .oneshot(post_with(&body, &[("mcp-param-region", None)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Mcp-Param-Region")
    );
}

#[tokio::test]
async fn a_disagreeing_header_is_still_rejected_when_the_rest_are_absent() {
    // The security property the headers exist for survives the leniency: leniency is about
    // *absence*, never about a header that lies. A request carrying only `Mcp-Method`, set to the
    // wrong value, is rejected exactly as before.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with(
            &body,
            &[
                ("mcp-method", Some("tools/call")),
                ("mcp-protocol-version", None),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn a_param_header_sent_for_an_absent_argument_is_rejected_even_when_lenient() {
    // The `(Some(_), None)` arm is not leniency's business either: the header asserts a value the
    // body has nothing to match it against, which is a disagreement, not an omission.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "execute_sql",
                            "arguments": { "query": "SELECT 1" } })) });
    let resp = app
        .oneshot(post_with(&body, &[("mcp-param-region", Some("us-west1"))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_of(resp).await;
    assert_eq!(v["error"]["code"], -32020);
}

#[tokio::test]
async fn x_mcp_header_base64_sentinel_round_trips_a_non_ascii_value() {
    // The Value Encoding rules require Base64-wrapping a non-ASCII value; the server must decode
    // it before comparing.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "execute_sql",
                            "arguments": { "region": "caf\u{e9}-west1", "query": "SELECT 1" } })) });
    let encoded = onrush_mcp::encode_header_value("caf\u{e9}-west1");
    assert!(
        encoded.starts_with("=?base64?") && encoded.ends_with("?="),
        "a non-ASCII value must be Base64-wrapped: {encoded}"
    );
    let resp = app
        .oneshot(post_with(&body, &[("mcp-param-region", Some(&encoded))]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn x_mcp_header_matches_a_nested_argument_path() {
    // § Schema Extension: "Nested object properties are permitted as long as every step in the
    // chain is a `properties` key" — `target.region` is two levels deep. Exercised end to end
    // with the real client-side computation (`onrush_mcp::param_headers`), not a hand-built
    // header.
    let schema = json!({
        "type": "object",
        "properties": {
            "target": {
                "type": "object",
                "properties": {
                    "region": { "type": "string", "x-mcp-header": "Region" },
                },
            },
            "query": { "type": "string" },
        },
        "required": ["target", "query"],
    });
    let app = app(test_state().await);
    let arguments = json!({ "target": { "region": "us-west1" }, "query": "SELECT 1" });
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": with_meta(json!({ "name": "execute_sql_nested",
                            "arguments": arguments })) });
    let req = with_param_headers(post_with(&body, &[]), &schema, &arguments);
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_of(resp).await;
    assert_eq!(
        v["result"]["structuredContent"]["target"]["region"],
        "us-west1"
    );
}

#[tokio::test]
async fn a_post_with_a_mismatched_origin_header_is_403_forbidden() {
    // Security & Endpoint §1: "servers MUST validate the Origin header on all incoming
    // connections to prevent DNS rebinding attacks... If the Origin header is present and
    // invalid, servers MUST respond with HTTP 403 Forbidden." Runs before any JSON-RPC
    // processing, so a well-formed, otherwise-valid request is still rejected.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with_extra_headers(
            &body,
            &[("origin", "https://evil.example"), ("host", "localhost")],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_post_with_an_origin_matching_the_host_succeeds() {
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with_extra_headers(
            &body,
            &[("origin", "http://localhost"), ("host", "localhost")],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_post_with_neither_origin_nor_sec_fetch_site_passes_origin_validation() {
    // A non-browser MCP client (every other test in this file) carries neither header — there is
    // no ambient cookie such a client could be tricked into forging, so origin validation always
    // passes it through. Named explicitly here rather than left as an implication of the rest of
    // the suite still passing.
    let app = app(test_state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                        "params": with_meta(json!({})) });
    let resp = app
        .oneshot(post_with_extra_headers(&body, &[]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn self_consistent_rebound_origin_is_rejected() {
    let app = app(test_state().await);
    let body =
        json!({"jsonrpc":"2.0", "id":1, "method":"tools/list", "params":with_meta(json!({}))});
    for browser in 0..3 {
        let mut headers = vec![("host", "evil.example")];
        if browser > 0 {
            headers.push(("origin", "http://evil.example"));
        }
        if browser > 1 {
            headers.push(("sec-fetch-site", "same-origin"));
        }
        let response = app
            .clone()
            .oneshot(post_with_extra_headers(&body, &headers))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
