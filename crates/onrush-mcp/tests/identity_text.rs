//! K7: the user id text the built-in Authorization Server carries (code, access and refresh
//! `sub`) and the Actor an MCP call resolves from it.
//!
//! i64 bytes are frozen: a signed-in user `42` is the `sub` `"42"` in all three credentials.
//! A uuid user is carried only in canonical lowercase hyphenated form.

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush_core::{Actor, Config};
use onrush_mcp::{Mcp, OAuth, ToolDef, ToolResult};
use onrush_web::session::{COOKIE_NAME, USER_ID_KEY};
use onrush_web::{AppState, Session};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CLIENT: &str = "test-client";
const REDIRECT: &str = "https://app.example/callback";
const VERIFIER: &str = "onrush-test-pkce-verifier-0123456789-abcdefghij";

/// Reports the caller as the framework sees it: the kind-agnostic id's canonical text.
fn whoami_any_tool() -> ToolDef {
    ToolDef::from_handler(
        "whoami_any",
        "Report the caller, whatever its id kind",
        json!({ "type": "object" }),
        |ctx, _args| async move {
            let actor = ctx.actor();
            Ok(ToolResult::json(json!({
                "user": actor.user_any_id().map(|id| id.to_string()),
                "anonymous": actor == Actor::Anonymous,
            })))
        },
    )
    .with_scope(onrush_mcp::ToolScope::Read)
}

async fn test_state() -> AppState {
    onrush_test::app_state().build().await
}

fn app(state: AppState) -> axum::Router {
    Mcp::new("identity-text-test")
        .add_tool(common::whoami_tool())
        .add_tool(whoami_any_tool())
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(CLIENT, [REDIRECT])
                .allow_refresh(),
        )
        .routes("/mcp")
        .with_state(state)
}

/// A signed session cookie whose user id text is exactly `text`.
fn cookie_with(text: &str) -> String {
    let session = Session::empty();
    session.put(USER_ID_KEY, text);
    let signed = session.sign(&Config::for_test().secret_key_base);
    format!("{COOKIE_NAME}={signed}")
}

async fn send(app: &axum::Router, req: Request<Body>) -> Response {
    app.clone().oneshot(req).await.unwrap()
}

async fn json_body(resp: Response) -> Value {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let query = location.split_once('?')?.1;
    serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .ok()?
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// The JSON claims inside a `base64url(json).mac` credential (code, access or refresh).
fn claims_of(credential: &str) -> Value {
    let payload = credential.split_once('.').unwrap().0;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

async fn authorize(app: &axum::Router, cookie: &str) -> Response {
    let ch = URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()));
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", ch.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
        ("state", "xyz"),
    ])
    .unwrap();
    send(
        app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn exchange(app: &axum::Router, code: &str) -> Response {
    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", REDIRECT),
        ("client_id", CLIENT),
        ("code_verifier", VERIFIER),
    ])
    .unwrap();
    send(
        app,
        Request::builder()
            .method("POST")
            .uri("/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap(),
    )
    .await
}

/// `(code, access_token, refresh_token)` for a session carrying `text`.
async fn grant_for(app: &axum::Router, text: &str) -> (String, String, String) {
    let resp = authorize(app, &cookie_with(text)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").expect("a code");
    let tok = json_body(exchange(app, &code).await).await;
    (
        code,
        tok["access_token"].as_str().unwrap().to_string(),
        tok["refresh_token"].as_str().unwrap().to_string(),
    )
}

async fn call_whoami_with(app: &axum::Router, access: &str) -> Value {
    call_tool_with(app, "whoami", access).await
}

async fn call_tool_with(app: &axum::Router, tool: &str, access: &str) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": {}, "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {access}"));
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    json_body(
        send(
            app,
            req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await,
    )
    .await
}

#[tokio::test]
async fn golden_i64_user_is_sub_42_in_code_access_and_refresh() {
    let app = app(test_state().await);
    let (code, access, refresh) = grant_for(&app, "42").await;
    assert_eq!(claims_of(&code)["sub"], "42");
    assert_eq!(claims_of(&access)["sub"], "42");
    assert_eq!(claims_of(&refresh)["sub"], "42");
    // …and the token still authenticates as user 42.
    let body = call_whoami_with(&app, &access).await;
    assert_eq!(body["result"]["structuredContent"]["user"], 42);
}

const UUID: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";

#[tokio::test]
async fn a_uuid_session_goes_through_authorize_code_token_and_a_tool_sees_it() {
    let app = app(test_state().await);
    let (code, access, refresh) = grant_for(&app, UUID).await;
    // The same canonical text, in all three credentials.
    assert_eq!(claims_of(&code)["sub"], UUID);
    assert_eq!(claims_of(&access)["sub"], UUID);
    assert_eq!(claims_of(&refresh)["sub"], UUID);

    let body = call_tool_with(&app, "whoami_any", &access).await;
    assert_eq!(body["result"]["structuredContent"]["user"], UUID);
    assert_eq!(body["result"]["structuredContent"]["anonymous"], false);
    // The i64 accessor fails closed for a uuid user.
    let body = call_whoami_with(&app, &access).await;
    assert_eq!(body["result"]["structuredContent"]["user"], Value::Null);
}

#[tokio::test]
async fn a_non_canonical_uuid_session_cannot_authorize() {
    let app = app(test_state().await);
    let urn = format!("urn:uuid:{UUID}");
    let braced = format!("{{{UUID}}}");
    let upper = UUID.to_uppercase();
    let simple = UUID.replace('-', "");
    for bad in [urn, braced, upper, simple, "not-an-id".to_string()] {
        let resp = authorize(&app, &cookie_with(&bad)).await;
        assert_eq!(resp.status(), StatusCode::FOUND, "{bad}");
        let location = resp.headers()[header::LOCATION].to_str().unwrap();
        assert!(
            !location.starts_with(REDIRECT),
            "{bad:?} must be sent to log in, not handed a code: {location}"
        );
    }
}

#[tokio::test]
async fn a_token_with_a_non_canonical_uuid_subject_is_anonymous() {
    use onrush_mcp::auth::token::{issue, verify};
    let app = app(test_state().await);
    let secret = Config::for_test().secret_key_base;
    // A real token (right audience, scope and expiry) whose only change is its subject.
    let (_code, real, _refresh) = grant_for(&app, "42").await;
    let template = verify(&secret, &real).expect("a valid token");
    for sub in [
        format!("{{{UUID}}}"),
        format!("urn:uuid:{UUID}"),
        UUID.to_uppercase(),
        UUID.replace('-', ""),
    ] {
        let mut claims = template.clone();
        claims.sub = sub.clone();
        let access = issue(&secret, &claims);
        let body = call_tool_with(&app, "whoami_any", &access).await;
        assert_eq!(
            body["result"]["structuredContent"]["anonymous"], true,
            "{sub:?} must not name a user: {body}"
        );
    }
}
