//! End-to-end tests for Multi Round-Trip Requests (MRTR): a `tools/call` that returns
//! `InputRequiredResult`, the client-side retry, capability gating, and the `requestState`
//! attacks — driven through the real POST transport via axum `oneshot`, the same harness
//! `dispatch.rs` uses.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_mcp::{
    CacheScope, ElicitParams, InputRequest, InputRequiredResult, Mcp, McpResourceDef,
    ResourceContents, ToolDef, ToolOutcome, ToolResult,
};
use onrush_web::AppState;
use onrush_web::session::{Session, USER_ID_KEY, cookie_name};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn test_state() -> AppState {
    // No models needed for these tests — an empty schema is enough to connect.
    onrush_test::app_state().build().await
}

/// A tool that asks the client to elicit the caller's name (unless this is a retry carrying an
/// answer already), exercising the full MRTR round trip a real tool would use.
fn greet_tool() -> ToolDef {
    ToolDef::from_handler(
        "greet",
        "Greet the caller by name, asking for it via elicitation if not already known",
        json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        |ctx, _args| async move {
            if ctx.request_state::<Value>()?.is_some() {
                let name = ctx
                    .input_response("who")
                    .and_then(|r| r.get("content"))
                    .and_then(|c| c.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("friend");
                return Ok(ToolOutcome::Complete(ToolResult::json(json!({
                    "greeting": format!("Hello, {name}!")
                }))));
            }
            let request_state = ctx.mint_request_state(json!({ "step": "await_name" }))?;
            Ok(ToolOutcome::InputRequired(
                InputRequiredResult::new()
                    .request(
                        "who",
                        InputRequest::Elicit(ElicitParams::form(
                            "What's your name?",
                            json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
                        )),
                    )
                    .request_state(request_state),
            ))
        },
    )
}

/// A second tool sharing `greet`'s behaviour under a different name, so a test can mint
/// `requestState` under one tool and retry under another (the "state minted for one request
/// rejected on another" attack) without hand-building a mismatched salient payload.
fn greet2_tool() -> ToolDef {
    let mut t = greet_tool();
    t.name = "greet2".to_string();
    t
}

/// A tool whose minted `requestState` is already expired the instant it's returned.
fn expiring_tool() -> ToolDef {
    ToolDef::from_handler(
        "expiring",
        "Mints a requestState with a zero TTL",
        json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        |ctx, _args| async move {
            let request_state = ctx.mint_request_state_with_ttl(json!({}), 0)?;
            Ok(ToolOutcome::InputRequired(
                InputRequiredResult::new()
                    .request(
                        "who",
                        InputRequest::Elicit(ElicitParams::form(
                            "Name?",
                            json!({ "type": "object" }),
                        )),
                    )
                    .request_state(request_state),
            ))
        },
    )
}

/// A resource sharing `greet_tool`'s round-trip shape (ask for a name via elicitation unless
/// this is a retry carrying the answer) but that also opts into wide caching via
/// [`McpResourceDef::cache`], to prove that opt-in never survives an MRTR retry — see
/// `mrtr_retry_of_a_cacheable_resource_forces_the_safe_default_caching_hints`.
fn cacheable_greeting_resource() -> McpResourceDef {
    McpResourceDef::from_handler("greeting://caller", "greeting", |ctx, _m| async move {
        if ctx.request_state::<Value>()?.is_some() {
            let name = ctx
                .input_response("who")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("friend");
            return Ok(onrush_mcp::ResourceOutcome::Complete(
                ResourceContents::text("greeting://caller", format!("Hello, {name}!")),
            ));
        }
        let request_state = ctx.mint_request_state(json!({ "step": "await_name" }))?;
        Ok(onrush_mcp::ResourceOutcome::InputRequired(
            InputRequiredResult::new()
                .request(
                    "who",
                    InputRequest::Elicit(ElicitParams::form(
                        "What's your name?",
                        json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
                    )),
                )
                .request_state(request_state),
        ))
    })
    .cache(3_600_000, CacheScope::Public)
}

fn app(state: AppState) -> axum::Router {
    Mcp::new("mrtr-test-server")
        .add_tool(greet_tool())
        .add_tool(greet2_tool())
        .add_tool(expiring_tool())
        .add_mcp_resource(cacheable_greeting_resource())
        .routes("/mcp")
        .with_state(state)
}

/// `_meta` declaring the current protocol version and, when `elicitation` is `true`, the
/// `elicitation` client capability (required before a server may send an `elicitation/create`
/// `inputRequests` entry — MRTR Server Requirement #7).
fn meta(elicitation: bool) -> Value {
    let mut m = onrush_mcp::request_meta();
    if elicitation {
        m["io.modelcontextprotocol/clientCapabilities"]["elicitation"] = json!({});
    }
    m
}

fn call_body(id: i64, tool: &str, extra: Value, elicitation: bool) -> Value {
    let mut params = json!({ "name": tool, "arguments": {} });
    params["_meta"] = meta(elicitation);
    if let Value::Object(extra) = extra {
        for (k, v) in extra {
            params[k] = v;
        }
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params })
}

fn resource_body(id: i64, uri: &str, extra: Value, elicitation: bool) -> Value {
    let mut params = json!({ "uri": uri });
    params["_meta"] = meta(elicitation);
    if let Value::Object(extra) = extra {
        for (k, v) in extra {
            params[k] = v;
        }
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": "resources/read", "params": params })
}

async fn rpc(app: &axum::Router, body: Value) -> (StatusCode, Value) {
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
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Sign a session cookie header authenticating as user `id`.
fn session_header(state: &AppState, id: i64) -> (&'static str, String) {
    let session = Session::empty();
    session.put(USER_ID_KEY, id.to_string());
    let cookie = session.sign(state.secret());
    (
        "cookie",
        format!("{}={cookie}", cookie_name(state.hardened_cookies())),
    )
}

async fn rpc_as(app: &axum::Router, state: &AppState, id: i64, body: Value) -> (StatusCode, Value) {
    let (name, value) = session_header(state, id);
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header(name, value);
    for (hname, hvalue) in onrush_mcp::standard_headers(&body) {
        req = req.header(hname, hvalue);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn happy_path_round_trip_completes_on_retry_with_a_different_id() {
    let state = test_state().await;
    let app = app(state);

    // First attempt: the tool has nothing to go on, so it asks for the caller's name.
    let (status, first) = rpc(&app, call_body(1, "greet", json!({}), true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["result"]["resultType"], "input_required");
    assert_eq!(
        first["result"]["inputRequests"]["who"]["method"],
        "elicitation/create"
    );
    assert_eq!(
        first["result"]["inputRequests"]["who"]["params"]["mode"],
        "form"
    );
    assert_eq!(
        first["result"]["inputRequests"]["who"]["params"]["message"],
        "What's your name?"
    );
    let request_state = first["result"]["requestState"]
        .as_str()
        .expect("requestState is a string")
        .to_string();
    // An input_required result carries no caching hints (only "complete" results do).
    assert!(first["result"].get("ttlMs").is_none());
    assert!(first["result"].get("cacheScope").is_none());

    // Client gathers the input and retries the *same* tool call as an independent request —
    // a different JSON-RPC id, per the spec.
    let retry_body = call_body(
        2,
        "greet",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Ada" } } },
            "requestState": request_state,
        }),
        true,
    );
    let (status, second) = rpc(&app, retry_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["id"], 2);
    assert_eq!(second["result"]["resultType"], "complete");
    assert_eq!(
        second["result"]["structuredContent"]["greeting"],
        "Hello, Ada!"
    );
}

/// Caching spec, Cache Key: results produced by retrying a request through MRTR (a request
/// carrying `inputResponses`/`requestState`) "MUST NOT be cached, as they depend on inputs that
/// are not part of the cache key" — even when the resource itself opted into wide caching via
/// [`McpResourceDef::cache`]. `cacheable_greeting_resource` opts into
/// `(3_600_000, CacheScope::Public)`; this asserts the *retry leg* still gets the crate's safe
/// default (`ttlMs: 0`, `cacheScope: "private"`) despite that override.
#[tokio::test]
async fn mrtr_retry_of_a_cacheable_resource_forces_the_safe_default_caching_hints() {
    let state = test_state().await;
    let app = app(state);

    // First attempt: no requestState yet, so the resource asks for the caller's name. An
    // input_required result carries no caching hints at all (asserted elsewhere), so nothing to
    // check here beyond getting a requestState to retry with.
    let (status, first) = rpc(&app, resource_body(1, "greeting://caller", json!({}), true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["result"]["resultType"], "input_required");
    let request_state = first["result"]["requestState"]
        .as_str()
        .expect("requestState is a string")
        .to_string();

    // The retry completes — and despite the resource's `.cache(3_600_000, CacheScope::Public)`
    // override, the caching hints must be the safe default because this leg's content depends
    // on `inputResponses`, which is not part of any cache key.
    let retry_body = resource_body(
        2,
        "greeting://caller",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Ada" } } },
            "requestState": request_state,
        }),
        true,
    );
    let (status, second) = rpc(&app, retry_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["result"]["resultType"], "complete");
    assert_eq!(second["result"]["contents"][0]["text"], "Hello, Ada!");
    assert_eq!(second["result"]["ttlMs"], 0);
    assert_eq!(second["result"]["cacheScope"], "private");
}

#[tokio::test]
async fn a_missing_client_capability_is_rejected_before_the_inputrequests_are_sent() {
    let state = test_state().await;
    let app = app(state);

    // No `elicitation` capability declared — the server must not send an
    // `elicitation/create` inputRequests entry (MRTR Server Requirement #7).
    let (status, resp) = rpc(&app, call_body(1, "greet", json!({}), false)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32021);
    assert_eq!(
        resp["error"]["data"]["requiredCapabilities"]["elicitation"],
        json!({})
    );
    // The rejection happens before any inputRequests reach the wire.
    assert!(resp.get("result").is_none());
}

#[tokio::test]
async fn tampered_requeststate_is_rejected_end_to_end() {
    let state = test_state().await;
    let app = app(state);

    let (_, first) = rpc(&app, call_body(1, "greet", json!({}), true)).await;
    let request_state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();
    // Flip one character of the token — still shaped like `payload.mac`, just wrong.
    let mut chars: Vec<char> = request_state.chars().collect();
    chars[0] = if chars[0] == 'A' { 'B' } else { 'A' };
    let request_state: String = chars.into_iter().collect();

    let retry_body = call_body(
        2,
        "greet",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Ada" } } },
            "requestState": request_state,
        }),
        true,
    );
    let (status, resp) = rpc(&app, retry_body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("requestState")
    );
}

#[tokio::test]
async fn requeststate_minted_for_one_tool_is_rejected_when_retried_against_another() {
    let state = test_state().await;
    let app = app(state);

    // Mint under `greet`...
    let (_, first) = rpc(&app, call_body(1, "greet", json!({}), true)).await;
    let request_state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();

    // ...but retry against `greet2`, a different tool name (different salient parameters).
    let retry_body = call_body(
        2,
        "greet2",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Ada" } } },
            "requestState": request_state,
        }),
        true,
    );
    let (status, resp) = rpc(&app, retry_body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn expired_requeststate_is_rejected_end_to_end() {
    let state = test_state().await;
    let app = app(state);

    let (_, first) = rpc(&app, call_body(1, "expiring", json!({}), true)).await;
    let request_state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();

    let retry_body = call_body(
        2,
        "expiring",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Ada" } } },
            "requestState": request_state,
        }),
        true,
    );
    let (status, resp) = rpc(&app, retry_body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);
}

#[tokio::test]
async fn requeststate_minted_for_one_principal_is_rejected_for_another() {
    let state = test_state().await;
    let app = app(state.clone());

    // User 1 starts the round trip...
    let (_, first) = rpc_as(&app, &state, 1, call_body(1, "greet", json!({}), true)).await;
    let request_state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();

    // ...but user 2 tries to redeem it.
    let retry_body = call_body(
        2,
        "greet",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Mallory" } } },
            "requestState": request_state.clone(),
        }),
        true,
    );
    let (status, resp) = rpc_as(&app, &state, 2, retry_body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(resp["error"]["code"], -32602);

    // The genuine principal (user 1) can still redeem it — proves the rejection above is a
    // real principal check, not the state being broken outright.
    let retry_body = call_body(
        3,
        "greet",
        json!({
            "inputResponses": { "who": { "action": "accept", "content": { "name": "Ada" } } },
            "requestState": request_state,
        }),
        true,
    );
    let (status, resp) = rpc_as(&app, &state, 1, retry_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["result"]["resultType"], "complete");
    assert_eq!(
        resp["result"]["structuredContent"]["greeting"],
        "Hello, Ada!"
    );
}
