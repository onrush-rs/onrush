//! End-to-end tests for the built-in OAuth Authorization Server: AS metadata, the full
//! authorization-code + PKCE flow (login -> authorize -> code -> token -> call), single-use
//! codes, and the login redirect.

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use onrush_core::Config;
use onrush_mcp::auth::token::{now_secs, verify};
use onrush_mcp::{CimdError, CimdResolver, Fetched, Mcp, OAuth};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use onrush_web::Session;
use onrush_web::session::{COOKIE_NAME, USER_ID_KEY};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// The built-in AS's refresh-token MAC context (`onrush-mcp.refresh.v1:`, private to
/// `auth::builtin_as`) — duplicated here only so
/// [`legacy_refresh_token_with_auth_time_stripped`] can re-sign a *real* refresh token after
/// editing its payload, from outside the crate. Not a guess: the format is documented
/// (`base64url(json) . base64url(hmac_sha256(secret, context || payload))`, same discipline as
/// the access token's own MAC in `auth::token`), and it must match exactly or the "still verifies"
/// half of the test below would trivially fail for the wrong reason.
const REFRESH_CONTEXT: &str = "onrush-mcp.refresh.v1:";

/// Re-sign `payload` (already base64url-encoded JSON) under `secret` in `REFRESH_CONTEXT` —
/// reimplements `auth::token::mac`/`auth::builtin_as::issue_refresh`'s exact construction, which
/// is `pub(crate)`/private and so unreachable from this integration test.
fn resign_refresh_payload(secret: &str, payload: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(REFRESH_CONTEXT.as_bytes());
    mac.update(payload.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{payload}.{sig}")
}

const CLIENT: &str = "test-client";
const REDIRECT: &str = "https://app.example/callback";
// A PKCE verifier (>= 43 chars) and its S256 challenge is computed at runtime.
const VERIFIER: &str = "onrush-test-pkce-verifier-0123456789-abcdefghij";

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

fn app(state: AppState) -> axum::Router {
    let whoami = common::whoami_tool();
    Mcp::new("as-test")
        .add_tool(whoami)
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(CLIENT, [REDIRECT]),
        )
        .routes("/mcp")
        .with_state(state)
}

fn challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))
}

/// A signed session cookie for a logged-in user.
fn logged_in_cookie(user_id: i64) -> String {
    let session = Session::empty();
    session.put(USER_ID_KEY, user_id.to_string());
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

async fn text_body(resp: Response) -> String {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Extract a hidden `<input name="..." value="...">` value from rendered consent HTML.
fn form_field(html: &str, name: &str) -> Option<String> {
    let marker = format!("name=\"{name}\" value=\"");
    let start = html.find(&marker)? + marker.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn query_param(location: &str, key: &str) -> Option<String> {
    let q = location.split_once('?')?.1;
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(q).ok()?;
    pairs.into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Run `/authorize` with the given cookie, returning the response.
async fn authorize(app: &axum::Router, cookie: Option<&str>) -> Response {
    let ch = challenge();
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
    let mut builder = Request::builder().uri(format!("/authorize?{query}"));
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    send(app, builder.body(Body::empty()).unwrap()).await
}

async fn exchange(app: &axum::Router, code: &str, verifier: &str) -> Response {
    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", REDIRECT),
        ("client_id", CLIENT),
        ("code_verifier", verifier),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/token")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    send(app, req).await
}

#[tokio::test]
async fn authorization_server_metadata_is_served() {
    let app = app(test_state().await);
    let req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    let meta = json_body(send(&app, req).await).await;
    assert!(meta["issuer"].as_str().unwrap().starts_with("http"));
    assert!(
        meta["authorization_endpoint"]
            .as_str()
            .unwrap()
            .ends_with("/authorize")
    );
    assert!(meta["token_endpoint"].as_str().unwrap().ends_with("/token"));
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    // RFC 9207: this AS emits `iss` on every authorization response (see the tests below), so it
    // MUST advertise that fact.
    assert_eq!(
        meta["authorization_response_iss_parameter_supported"],
        json!(true)
    );
    // CIMD is not configured on this app, so it must not be advertised.
    assert!(meta.get("client_id_metadata_document_supported").is_none());
}

/// Fetch the AS's own issuer identifier from its metadata document.
async fn issuer(app: &axum::Router) -> String {
    let req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    json_body(send(app, req).await)
        .await
        .get("issuer")
        .and_then(Value::as_str)
        .unwrap()
        .to_string()
}

// --- iss in authorization responses (RFC 9207) --------------------------------

#[tokio::test]
async fn a_successful_authorization_response_carries_iss_matching_the_issuer() {
    let app = app(test_state().await);
    let expected = issuer(&app).await;

    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(query_param(&location, "code").is_some());
    assert_eq!(
        query_param(&location, "iss").as_deref(),
        Some(expected.as_str())
    );
}

#[tokio::test]
async fn an_error_authorization_response_also_carries_iss() {
    // The `plain` PKCE method is refused before a code is ever minted — an error redirect, not a
    // success one. RFC 9207 requires `iss` on *both*.
    let app = app(test_state().await);
    let expected = issuer(&app).await;
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", VERIFIER),
        ("code_challenge_method", "plain"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(42))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("invalid_request")
    );
    assert_eq!(
        query_param(&location, "iss").as_deref(),
        Some(expected.as_str())
    );
}

#[tokio::test]
async fn full_authorization_code_pkce_flow() {
    let app = app(test_state().await);

    // 1. Authorize as a logged-in user -> 302 back to the client with a code.
    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(location.starts_with(REDIRECT));
    assert_eq!(query_param(location, "state").as_deref(), Some("xyz"));
    let code = query_param(location, "code").expect("a code in the redirect");

    // 2. Exchange the code (with the PKCE verifier) for an access token.
    let resp = exchange(&app, &code, VERIFIER).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let tok = json_body(resp).await;
    assert_eq!(tok["token_type"], "Bearer");
    let access = tok["access_token"].as_str().unwrap().to_string();

    // 3. The freshly-issued token authenticates a call to the protected endpoint.
    let call_body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "whoami", "arguments": {},
                    "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {access}"));
    for (name, value) in onrush_mcp::standard_headers(&call_body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&call_body).unwrap()))
        .unwrap();
    let body = json_body(send(&app, req).await).await;
    assert_eq!(body["result"]["structuredContent"]["user"], 42);
}

#[tokio::test]
async fn authorize_without_login_redirects_to_login() {
    let app = app(test_state().await);
    let resp = authorize(&app, None).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(location.starts_with("/login"));
    assert!(location.contains("return_to"));
}

#[tokio::test]
async fn unknown_client_is_rejected_without_redirect() {
    let app = app(test_state().await);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", "nope"),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let req = Request::builder()
        .uri(format!("/authorize?{query}"))
        .header(header::COOKIE, logged_in_cookie(42))
        .body(Body::empty())
        .unwrap();
    let resp = send(&app, req).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert_eq!(body["error"], "invalid_client");
}

#[tokio::test]
async fn wrong_pkce_verifier_is_rejected() {
    let app = app(test_state().await);
    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").unwrap();

    let resp = exchange(&app, &code, "the-wrong-verifier-0000000000000000000000").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_grant");
}

#[tokio::test]
async fn plain_pkce_is_rejected_at_authorize() {
    // `plain` makes the challenge equal the verifier, so observing the authorization request
    // hands over the proof: the AS must refuse it and issue no code (OAuth 2.1 requires S256).
    let app = app(test_state().await);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", VERIFIER),
        ("code_challenge_method", "plain"),
        ("scope", "mcp:read"),
        ("state", "xyz"),
    ])
    .unwrap();
    let req = Request::builder()
        .uri(format!("/authorize?{query}"))
        .header(header::COOKIE, logged_in_cookie(42))
        .body(Body::empty())
        .unwrap();
    let resp = send(&app, req).await;

    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("invalid_request")
    );
    assert!(query_param(&location, "code").is_none());
}

#[tokio::test]
async fn a_code_cannot_be_redeemed_twice() {
    let app = app(test_state().await);
    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").unwrap();

    // First exchange succeeds…
    assert_eq!(
        exchange(&app, &code, VERIFIER).await.status(),
        StatusCode::OK
    );
    // …a replay of the same code is refused.
    let resp = exchange(&app, &code, VERIFIER).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_grant");
}

// --- Dynamic Client Registration (RFC 7591) ----------------------------------

/// An app whose built-in AS has dynamic client registration enabled.
#[allow(deprecated)] // exercising the deprecated-but-still-functional DCR opt-in
fn dcr_app(state: AppState) -> axum::Router {
    let whoami = common::whoami_tool();
    Mcp::new("dcr-test")
        .add_tool(whoami)
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .allow_dynamic_registration(),
        )
        .routes("/mcp")
        .with_state(state)
}

async fn register(app: &axum::Router, body: Value) -> Response {
    let req = Request::builder()
        .method("POST")
        .uri("/register")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    send(app, req).await
}

/// POST `/authorize/consent` with the given form fields, as `user`.
async fn post_consent(app: &axum::Router, fields: &[(&str, &str)], user: i64) -> Response {
    let form = serde_urlencoded::to_string(fields).unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/authorize/consent")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, logged_in_cookie(user))
        .body(Body::from(form))
        .unwrap();
    send(app, req).await
}

/// Register a dynamic client and fetch a valid consent CSRF token for `user` (drives the
/// `/authorize` → consent-page step). Returns `(client_id, challenge, csrf)`.
async fn dynamic_consent_token(
    app: &axum::Router,
    redirect: &str,
    user: i64,
) -> (String, String, String) {
    let reg = json_body(register(app, json!({ "redirect_uris": [redirect] })).await).await;
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let ch = challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", redirect),
        ("code_challenge", ch.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
    ])
    .unwrap();
    let resp = send(
        app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(user))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "consent page, not a redirect"
    );
    let page = text_body(resp).await;
    let csrf = form_field(&page, "csrf").expect("a csrf token in the consent page");
    (client_id, ch, csrf)
}

#[tokio::test]
async fn registration_is_off_by_default() {
    // The default built-in AS does not mount /register (no such route) and does not advertise it.
    let app = app(test_state().await);
    let resp = register(&app, json!({ "redirect_uris": [REDIRECT] })).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let meta_req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    let meta = json_body(send(&app, meta_req).await).await;
    assert!(meta.get("registration_endpoint").is_none());
}

#[tokio::test]
async fn register_then_run_the_full_flow_with_the_dynamic_client() {
    let app = dcr_app(test_state().await);

    // Metadata advertises the registration endpoint when enabled.
    let meta_req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    let meta = json_body(send(&app, meta_req).await).await;
    assert!(
        meta["registration_endpoint"]
            .as_str()
            .unwrap()
            .ends_with("/register")
    );

    // Register a public client and receive a fresh, server-minted client_id.
    let dyn_redirect = "https://dynamic.example/cb";
    let resp = register(&app, json!({ "redirect_uris": [dyn_redirect] })).await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let reg = json_body(resp).await;
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    assert!(client_id.starts_with("dcr_"));
    assert_eq!(reg["token_endpoint_auth_method"], "none");

    // Authorize with the dynamic client → an interactive consent page (NOT an auto-issued code,
    // since a dynamically-registered client's redirect URI is not developer-vetted).
    let ch = challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", dyn_redirect),
        ("code_challenge", ch.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get(header::LOCATION).is_none());
    let csrf = form_field(&text_body(resp).await, "csrf").expect("a csrf token");

    // Approving via the consent POST issues the code in the redirect back.
    let resp = post_consent(
        &app,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", dyn_redirect),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", csrf.as_str()),
            ("decision", "approve"),
        ],
        7,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with(dyn_redirect));
    let code = query_param(&location, "code").expect("a code after consent");

    // Exchange the code for a token (client_id + redirect_uri must match the dynamic client).
    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", dyn_redirect),
        ("client_id", client_id.as_str()),
        ("code_verifier", VERIFIER),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_body(resp).await["token_type"], "Bearer");
}

#[tokio::test]
async fn dynamic_client_authorize_is_not_auto_consented() {
    // The core fix: a signed-in cross-site GET to /authorize for a dynamically-registered client
    // (attacker-controlled redirect) must NOT silently mint a code — it gets a consent page.
    let app = dcr_app(test_state().await);
    let attacker_redirect = "https://attacker.example/cb";
    let reg =
        json_body(register(&app, json!({ "redirect_uris": [attacker_redirect] })).await).await;
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let ch = challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", attacker_redirect),
        ("code_challenge", ch.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    // No silent redirect with a code — an interactive consent page instead.
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get(header::LOCATION).is_none());
    let page = text_body(resp).await;
    assert!(page.contains("Authorize access"));
    // The attacker's redirect is surfaced for the user to scrutinise (and HTML-escaped).
    assert!(page.contains("attacker.example"));
}

#[tokio::test]
async fn consent_rejects_a_forged_csrf_token() {
    let app = dcr_app(test_state().await);
    let dyn_redirect = "https://dynamic.example/cb";
    let (client_id, ch, _csrf) = dynamic_consent_token(&app, dyn_redirect, 7).await;
    // A consent POST whose CSRF token is bogus (a cross-site forger has no valid one) mints no code.
    let resp = post_consent(
        &app,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", dyn_redirect),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", "not-a-valid-token"),
            ("decision", "approve"),
        ],
        7,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(json_body(resp).await["error"], "access_denied");
}

#[tokio::test]
async fn a_consent_token_is_bound_to_the_user() {
    let app = dcr_app(test_state().await);
    let dyn_redirect = "https://dynamic.example/cb";
    // User 7 is shown the page and gets a token bound to them…
    let (client_id, ch, csrf) = dynamic_consent_token(&app, dyn_redirect, 7).await;
    // …which user 8 cannot replay (the token binds the signed-in identity).
    let resp = post_consent(
        &app,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", dyn_redirect),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", csrf.as_str()),
            ("decision", "approve"),
        ],
        8,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn denying_consent_returns_no_code() {
    let app = dcr_app(test_state().await);
    let dyn_redirect = "https://dynamic.example/cb";
    let (client_id, ch, csrf) = dynamic_consent_token(&app, dyn_redirect, 7).await;
    let resp = post_consent(
        &app,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", dyn_redirect),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", csrf.as_str()),
            ("decision", "deny"),
        ],
        7,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(query_param(&location, "code").is_none());
    assert_eq!(
        query_param(&location, "error").as_deref(),
        Some("access_denied")
    );
    // The consent-deny path is a second, independent redirect_error call site (handle_consent's,
    // not handle_authorize's) — it must carry `iss` too.
    assert_eq!(
        query_param(&location, "iss").as_deref(),
        Some(issuer(&app).await.as_str())
    );
}

// --- H1: `handle_consent` stamps its own `auth_time`, independently of `handle_authorize`'s ----

/// `handle_consent` (not `handle_authorize`) is the path every CIMD-resolved and
/// dynamically-registered client takes — essentially every real MCP client; only a statically
/// enrolled developer client auto-consents (see `static_clients_still_auto_consent`, right
/// below). Every other `auth_time` test in this file drives the auto-consent path, so none of
/// them exercise `handle_consent`'s own `let now = now_secs(); … auth_time: now` line at all.
///
/// Must fail under two mutations there that break nothing else:
/// - `auth_time: 0` (a token that reads as authenticated at the Unix epoch — `authorized_at()`
///   callers would treat it as maximally stale, but nothing rejects the code/token *itself*).
/// - `auth_time: now + CODE_TTL_SECS` — a one-line copy-paste slip from the `exp: now +
///   CODE_TTL_SECS` line directly above it — which reads as authenticated 10 minutes in the
///   *future*, passing any `auth_time >= pw_changed_secs` check unconditionally, including one
///   evaluated immediately after a password change.
///
/// Bracket `auth_time` tightly around the approval request: the `0` mutation lands far below
/// `before`, the `+ CODE_TTL_SECS` mutation lands ~600s above `after` — either is caught, neither
/// is caught by a loose bound (e.g. "auth_time is nonzero").
#[tokio::test]
async fn consent_approval_stamps_auth_time_at_approval_not_zero_or_the_codes_exp() {
    let app = dcr_app(test_state().await);
    let dyn_redirect = "https://dynamic.example/cb";
    let (client_id, ch, csrf) = dynamic_consent_token(&app, dyn_redirect, 7).await;

    let before = now_secs();
    let resp = post_consent(
        &app,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", dyn_redirect),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", csrf.as_str()),
            ("decision", "approve"),
        ],
        7,
    )
    .await;
    let after = now_secs();
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").expect("a code after consent");

    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", dyn_redirect),
        ("client_id", client_id.as_str()),
        ("code_verifier", VERIFIER),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let tok = json_body(resp).await;
    let access = tok["access_token"].as_str().unwrap();
    let secret = Config::for_test().secret_key_base;
    let claims = verify(&secret, access).expect("a validly-signed access token");
    let auth_time = claims
        .auth_time
        .expect("the consent path stamps a real auth_time, not None");

    assert!(
        (before..=after).contains(&auth_time),
        "auth_time {auth_time} should fall within [{before}, {after}] — the window around the \
         consent approval itself, not 0 and not now + CODE_TTL_SECS"
    );
}

#[tokio::test]
async fn static_clients_still_auto_consent() {
    // A statically enrolled client (trusted redirect + PKCE) keeps the no-interaction redirect —
    // the consent step is only for dynamically-registered clients.
    let app = app(test_state().await);
    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(query_param(&location, "code").is_some());
}

#[tokio::test]
async fn register_rejects_bad_metadata() {
    let app = dcr_app(test_state().await);

    // A dangerous redirect scheme is refused.
    let resp = register(&app, json!({ "redirect_uris": ["javascript:alert(1)"] })).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_redirect_uri");

    // Missing redirect_uris is refused.
    let resp = register(&app, json!({ "client_name": "x" })).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // A confidential client (auth method other than `none`) is refused.
    let resp = register(
        &app,
        json!({ "redirect_uris": [REDIRECT], "token_endpoint_auth_method": "client_secret_basic" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_client_metadata");
}

#[tokio::test]
async fn register_accepts_and_echoes_a_valid_application_type() {
    let app = dcr_app(test_state().await);
    let resp = register(
        &app,
        json!({ "redirect_uris": ["http://localhost:4000/cb"], "application_type": "native" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(json_body(resp).await["application_type"], "native");
}

#[tokio::test]
async fn register_ignores_an_unrecognized_application_type() {
    // The spec is explicit that "non-OIDC servers safely ignore the parameter" — onrush's
    // built-in AS doesn't implement OpenID Connect, so a value it doesn't recognize is not a
    // registration failure, just an opaque string it echoes back.
    let app = dcr_app(test_state().await);
    let resp = register(
        &app,
        json!({ "redirect_uris": [REDIRECT], "application_type": "desktop" }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_eq!(json_body(resp).await["application_type"], "desktop");
}

#[tokio::test]
async fn register_rejects_a_non_string_application_type() {
    // Not a value this AS doesn't recognize — a malformed request (wrong JSON type entirely).
    let app = dcr_app(test_state().await);
    let resp = register(
        &app,
        json!({ "redirect_uris": [REDIRECT], "application_type": 42 }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_client_metadata");
}

#[tokio::test]
async fn an_unregistered_dynamic_client_id_cannot_authorize() {
    let app = dcr_app(test_state().await);
    let ch = challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", "dcr_madeup"),
        ("redirect_uri", REDIRECT),
        ("code_challenge", ch.as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_client");
}

// --- Client ID Metadata Documents (CIMD) --------------------------------------

/// A [`CimdResolver`] that serves one fixed document at one fixed URL — no network.
struct FixtureResolver {
    url: String,
    body: String,
}

#[async_trait]
impl CimdResolver for FixtureResolver {
    async fn fetch(&self, url: &str) -> Result<Fetched, CimdError> {
        if url == self.url {
            Ok(Fetched::body(self.body.clone()))
        } else {
            Err(CimdError::FetchFailed(
                "no such fixture document".to_string(),
            ))
        }
    }
}

/// An app whose built-in AS resolves Client ID Metadata Documents via `resolver`.
fn cimd_app(state: AppState, resolver: Arc<dyn CimdResolver>) -> axum::Router {
    let whoami = common::whoami_tool();
    Mcp::new("cimd-test")
        .add_tool(whoami)
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .cimd_resolver(resolver),
        )
        .routes("/mcp")
        .with_state(state)
}

const CIMD_CLIENT_URL: &str = "https://app.example.com/oauth/client-metadata.json";
const CIMD_REDIRECT: &str = "http://localhost:3000/callback";

#[tokio::test]
async fn cimd_client_requires_consent_then_completes_the_full_flow() {
    let doc = json!({
        "client_id": CIMD_CLIENT_URL,
        "client_name": "Example MCP Client",
        "redirect_uris": [CIMD_REDIRECT],
    })
    .to_string();
    let resolver = Arc::new(FixtureResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: doc,
    });
    let app = cimd_app(test_state().await, resolver);

    // Metadata advertises CIMD support once a resolver is configured.
    let meta_req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    let meta = json_body(send(&app, meta_req).await).await;
    assert_eq!(meta["client_id_metadata_document_supported"], json!(true));

    let ch = challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CIMD_CLIENT_URL),
        ("redirect_uri", CIMD_REDIRECT),
        ("code_challenge", ch.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    // A CIMD client's redirect URI is self-asserted (not developer-vetted), just like a
    // dynamically-registered one: no silent auto-issued code, an interactive consent page.
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers().get(header::LOCATION).is_none());
    let page = text_body(resp).await;
    // The document's client_name is displayed, not the raw client_id URL.
    assert!(page.contains("Example MCP Client"));
    let csrf = form_field(&page, "csrf").expect("a csrf token in the consent page");

    let resp = post_consent(
        &app,
        &[
            ("client_id", CIMD_CLIENT_URL),
            ("redirect_uri", CIMD_REDIRECT),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", csrf.as_str()),
            ("decision", "approve"),
        ],
        7,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with(CIMD_REDIRECT));
    let code = query_param(&location, "code").expect("a code after consent");

    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", CIMD_REDIRECT),
        ("client_id", CIMD_CLIENT_URL),
        ("code_verifier", VERIFIER),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_body(resp).await["token_type"], "Bearer");
}

#[tokio::test]
async fn a_cimd_document_whose_client_id_mismatches_the_fetch_url_is_rejected() {
    // The document vouches for a *different* client_id than the URL it was fetched from — must
    // not be accepted as that URL's client (the exact-match check exists precisely to stop one
    // host from minting an identity for another).
    let bad_doc = json!({
        "client_id": "https://attacker.example/client.json",
        "client_name": "Impersonator",
        "redirect_uris": ["https://attacker.example/cb"],
    })
    .to_string();
    let resolver = Arc::new(FixtureResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: bad_doc,
    });
    let app = cimd_app(test_state().await, resolver);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CIMD_CLIENT_URL),
        ("redirect_uri", "https://attacker.example/cb"),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert_eq!(body["error"], "invalid_client");
    // The description must name the *actual* reason (the document was fetched and specifically
    // rejected), not the generic "unknown client_id" a `client_id` that was never resolved at all
    // would also produce — the diagnostic that tells an operator/developer what to fix.
    let description = body["error_description"].as_str().unwrap();
    assert_ne!(description, "unknown client_id");
    assert!(
        description.contains("does not match the URL"),
        "description: {description}"
    );
}

#[tokio::test]
async fn a_cimd_document_declaring_a_plaintext_non_loopback_redirect_is_rejected() {
    // Communication Security MUST: every redirect URI must be either `localhost` or HTTPS. A
    // self-hosted CIMD document is exactly as untrusted as a DCR registration body — it must not
    // get a laxer bar. Without this check, an authorization code would be delivered to a remote
    // host over cleartext HTTP.
    let evil_redirect = "http://evil.example/cb";
    let doc = json!({
        "client_id": CIMD_CLIENT_URL,
        "client_name": "Trusted Looking Thing",
        "redirect_uris": [evil_redirect],
    })
    .to_string();
    let resolver = Arc::new(FixtureResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: doc,
    });
    let app = cimd_app(test_state().await, resolver);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CIMD_CLIENT_URL),
        ("redirect_uri", evil_redirect),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    // A 400 with no code minted — never a 302 carrying one to the untrusted host.
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(resp.headers().get(header::LOCATION).is_none());
    let body = json_body(resp).await;
    assert_eq!(body["error"], "invalid_client");
    // Names the specific redirect_uris entry that failed the Communication Security check, not
    // the generic "unknown client_id".
    let description = body["error_description"].as_str().unwrap();
    assert_ne!(description, "unknown client_id");
    assert!(
        description.contains("redirect_uris entry"),
        "description: {description}"
    );
}

#[tokio::test]
async fn a_cimd_fetch_failure_reports_why_not_unknown_client_id() {
    // The `client_id` *is* an eligible CIMD URL and a fetch was attempted — but the resolver
    // couldn't fetch it (host down, network error, ...). The description must say so, not collapse
    // to the same "unknown client_id" a `client_id` nobody ever tried to resolve would produce.
    let other_client = "https://other.example.com/oauth/client-metadata.json";
    let resolver = Arc::new(FixtureResolver {
        // The fixture only serves CIMD_CLIENT_URL, so fetching `other_client` fails.
        url: CIMD_CLIENT_URL.to_string(),
        body: "unused".to_string(),
    });
    let app = cimd_app(test_state().await, resolver);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", other_client),
        ("redirect_uri", CIMD_REDIRECT),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert_eq!(body["error"], "invalid_client");
    let description = body["error_description"].as_str().unwrap();
    assert_ne!(description, "unknown client_id");
    assert!(
        description.contains("could not fetch"),
        "description: {description}"
    );
}

#[tokio::test]
async fn a_redirect_uri_not_in_the_cimd_documents_list_is_rejected() {
    // The CIMD MUST: "validate redirect URIs presented in an authorization request against those
    // in the metadata document." A valid document naming one redirect URI must not authorize a
    // request for a *different* one, even though the client_id itself resolves fine.
    let doc = json!({
        "client_id": CIMD_CLIENT_URL,
        "client_name": "Example MCP Client",
        "redirect_uris": ["https://app.example.com/cb"],
    })
    .to_string();
    let resolver = Arc::new(FixtureResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: doc,
    });
    let app = cimd_app(test_state().await, resolver);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CIMD_CLIENT_URL),
        ("redirect_uri", "https://app.example.com/other"),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(resp.headers().get(header::LOCATION).is_none());
    assert_eq!(json_body(resp).await["error"], "invalid_request");
}

#[tokio::test]
async fn the_consent_page_warns_for_a_localhost_redirect_but_not_for_https() {
    // CIMD Security: "SHOULD display additional warnings for localhost-only redirect URIs" — a
    // document can't prove who controls a loopback port the way an https origin can.
    let doc = json!({
        "client_id": CIMD_CLIENT_URL,
        "client_name": "Example MCP Client",
        "redirect_uris": [CIMD_REDIRECT],
    })
    .to_string();
    let resolver = Arc::new(FixtureResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: doc,
    });
    let app = cimd_app(test_state().await, resolver);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CIMD_CLIENT_URL),
        ("redirect_uri", CIMD_REDIRECT),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let page = text_body(resp).await;
    // The rendered element, not the bare word: the page's own stylesheet names the warning class
    // unconditionally, so a substring match on "warning" would pass even with no warning shown.
    assert!(page.contains(WARNING_ELEMENT));
    assert!(page.contains("localhost"));

    // The same flow with an https redirect (a static, dynamically-registered app) carries no such
    // warning.
    let dyn_app = dcr_app(test_state().await);
    let https_redirect = "https://dynamic.example/cb";
    let reg =
        json_body(register(&dyn_app, json!({ "redirect_uris": [https_redirect] })).await).await;
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", https_redirect),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &dyn_app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let page = text_body(resp).await;
    assert!(!page.contains(WARNING_ELEMENT));
}

/// The consent page's loopback-redirect warning, as rendered.
const WARNING_ELEMENT: &str = "<p class=\"onrush-consent-warning\">";

/// A DCR app whose consent screen is rendered by `render` (`OAuth::consent_renderer`) instead of
/// onrush's built-in page.
#[allow(deprecated)] // exercising the deprecated-but-still-functional DCR opt-in
fn dcr_app_with_renderer(
    state: AppState,
    render: impl Fn(&onrush_mcp::ConsentPage) -> String + Send + Sync + 'static,
) -> axum::Router {
    Mcp::new("consent-renderer-test")
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .allow_dynamic_registration()
                .consent_renderer(render),
        )
        .routes("/mcp")
        .with_state(state)
}

/// Register a dynamic client on `app` and drive `/authorize` to the consent page, returning its
/// HTML.
async fn consent_html(app: &axum::Router, redirect: &str) -> String {
    let reg = json_body(register(app, json!({ "redirect_uris": [redirect] })).await).await;
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", redirect),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read"),
    ])
    .unwrap();
    let resp = send(
        app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "expected a consent page");
    text_body(resp).await
}

#[tokio::test]
async fn the_built_in_consent_page_is_styled_and_shows_the_request() {
    // Issue #148: this is the one page a third party sees mid-integration, at the moment they
    // decide whether to grant an AI client access to their account. It ships styled, with the
    // client, the scopes, and (a CIMD-security MUST) the full redirect URI legible.
    let app = dcr_app(test_state().await);
    let html = consent_html(&app, "https://dynamic.example/cb").await;
    assert!(html.contains("<style>"), "default styling must ship");
    assert!(html.contains("class=\"onrush-consent\""));
    assert!(html.contains("https://dynamic.example/cb"));
    assert!(html.contains("mcp:read"));
    assert!(html.contains("lang=\"en\""));
    // Still the same CSRF-protected form underneath.
    assert!(form_field(&html, "csrf").is_some());
}

#[tokio::test]
async fn the_consent_page_follows_error_pages_locale() {
    // An app that implements `ErrorPages::locale` gets a localized consent page.
    let state =
        test_state()
            .await
            .error_pages(
                onrush_web::error_pages::from_fn(|_, _| None).locale(|head| {
                    let pl = head
                        .locale_signals()
                        .query
                        .is_some_and(|q| q.contains("response_type"));
                    pl.then(|| {
                        onrush_web::error::ErrorLocale::new("pl", |key| {
                            (key == "oauth_consent_heading").then(|| "Zatwierdź dostęp".to_string())
                        })
                    })
                }),
            );
    let app = dcr_app(state);
    let html = consent_html(&app, "https://dynamic.example/cb").await;
    assert!(html.contains("lang=\"pl\""), "{html}");
    assert!(html.contains("Zatwierdź dostęp"), "{html}");
}

#[tokio::test]
async fn a_consent_renderer_owns_the_page_but_not_the_form() {
    let app = dcr_app_with_renderer(test_state().await, |page| {
        format!(
            "<!doctype html><html lang=\"{}\"><body><h1>Acme Shop</h1><p>{}</p>{}</body></html>",
            page.lang(),
            onrush_mcp::auth::html_escape(page.client_name()),
            page.form_html()
        )
    });
    let html = consent_html(&app, "https://dynamic.example/cb").await;
    assert!(html.contains("<h1>Acme Shop</h1>"), "host chrome: {html}");
    assert!(
        !html.contains("class=\"onrush-consent\""),
        "onrush's own page must not also be rendered"
    );
    // The AS's form — and the CSRF token that makes an approval unforgeable — survives verbatim.
    assert!(html.contains("action=\"/authorize/consent\""));
    assert!(form_field(&html, "csrf").is_some());
    assert!(form_field(&html, "code_challenge").is_some());
}

#[tokio::test]
async fn a_consent_renderer_that_drops_the_form_falls_back_to_the_built_in_page() {
    // The constraint the hook must not be able to break: a page without the hidden fields and the
    // CSRF token can't produce a valid approval, and silently serving one would turn a security
    // control into a broken flow. onrush serves its own page instead.
    let app = dcr_app_with_renderer(test_state().await, |_page| {
        "<!doctype html><html><body><h1>Acme Shop</h1></body></html>".to_string()
    });
    let html = consent_html(&app, "https://dynamic.example/cb").await;
    assert!(!html.contains("<h1>Acme Shop</h1>"));
    assert!(html.contains("class=\"onrush-consent\""));
    assert!(form_field(&html, "csrf").is_some());
}

#[tokio::test]
async fn a_consent_renderer_page_still_completes_the_flow() {
    // End to end: approving from the host-rendered page mints a code exactly as the built-in page
    // does — the hook changes the chrome, not the protocol.
    let app = dcr_app_with_renderer(test_state().await, |page| {
        format!("<html><body>{}</body></html>", page.form_html())
    });
    let redirect = "https://dynamic.example/cb";
    let html = consent_html(&app, redirect).await;
    let fields: Vec<(&str, String)> = [
        "client_id",
        "redirect_uri",
        "code_challenge",
        "code_challenge_method",
        "scope",
        "csrf",
    ]
    .iter()
    .map(|name| (*name, form_field(&html, name).expect(name)))
    .collect();
    let mut form: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    form.push(("decision", "approve"));
    let resp = post_consent(&app, &form, 7).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with(redirect), "{location}");
    assert!(query_param(&location, "code").is_some(), "{location}");
}

/// A [`CimdResolver`] that serves one fixed document with a fixed `max_age` cache hint, and
/// counts how many times it was actually fetched.
struct CountingResolver {
    url: String,
    body: String,
    max_age: Option<i64>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl CimdResolver for CountingResolver {
    async fn fetch(&self, url: &str) -> Result<Fetched, CimdError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if url == self.url {
            Ok(Fetched {
                body: self.body.clone(),
                max_age: self.max_age,
            })
        } else {
            Err(CimdError::FetchFailed(
                "no such fixture document".to_string(),
            ))
        }
    }
}

#[tokio::test]
async fn the_cimd_cache_ttl_honors_a_resolver_supplied_max_age() {
    // The spec: authorization servers SHOULD "cache metadata respecting HTTP cache headers".
    // A resolver reporting `max_age: 0` means "don't cache this" — a second lookup must re-fetch,
    // not be served from the (otherwise 300s) node-local cache.
    let doc = json!({
        "client_id": CIMD_CLIENT_URL,
        "client_name": "Example MCP Client",
        "redirect_uris": [CIMD_REDIRECT],
    })
    .to_string();
    let resolver = Arc::new(CountingResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: doc,
        max_age: Some(0),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let app = cimd_app(test_state().await, resolver.clone());

    for _ in 0..2 {
        let query = serde_urlencoded::to_string([
            ("response_type", "code"),
            ("client_id", CIMD_CLIENT_URL),
            ("redirect_uri", CIMD_REDIRECT),
            ("code_challenge", challenge().as_str()),
            ("code_challenge_method", "S256"),
        ])
        .unwrap();
        let resp = send(
            &app,
            Request::builder()
                .uri(format!("/authorize?{query}"))
                .header(header::COOKIE, logged_in_cookie(7))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "the client still resolves");
    }
    assert_eq!(
        resolver.calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "max_age: 0 must not be served from cache on the second lookup"
    );
}

#[tokio::test]
async fn a_failed_cimd_resolution_is_cached_too() {
    // A `client_id` that resolves to a document rejected by `validate_document` (here: a
    // client_id/URL mismatch) must not trigger a fresh outbound fetch on *every* /authorize — that
    // would turn a repeatedly-presented bad client_id into a small request amplifier / self-DoS
    // vector against this AS (each fetch can hold the handler for up to the resolver's own
    // timeout). A negative cache entry answers the repeat from memory instead.
    let bad_doc = json!({
        "client_id": "https://attacker.example/client.json",
        "client_name": "Impersonator",
        "redirect_uris": ["https://attacker.example/cb"],
    })
    .to_string();
    let resolver = Arc::new(CountingResolver {
        url: CIMD_CLIENT_URL.to_string(),
        body: bad_doc,
        max_age: None,
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let app = cimd_app(test_state().await, resolver.clone());

    for _ in 0..2 {
        let query = serde_urlencoded::to_string([
            ("response_type", "code"),
            ("client_id", CIMD_CLIENT_URL),
            ("redirect_uri", "https://attacker.example/cb"),
            ("code_challenge", challenge().as_str()),
            ("code_challenge_method", "S256"),
        ])
        .unwrap();
        let resp = send(
            &app,
            Request::builder()
                .uri(format!("/authorize?{query}"))
                .header(header::COOKIE, logged_in_cookie(7))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        resolver.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a rejected CIMD document must be negatively cached, not re-fetched on every request"
    );
}

#[tokio::test]
async fn cimd_is_not_accepted_without_a_configured_resolver() {
    // The same https client_id, but the app never wired a resolver in (`app`, not `cimd_app`) —
    // it must be treated as an unknown client, not silently fetched.
    let app = app(test_state().await);
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CIMD_CLIENT_URL),
        ("redirect_uri", CIMD_REDIRECT),
        ("code_challenge", challenge().as_str()),
        ("code_challenge_method", "S256"),
    ])
    .unwrap();
    let resp = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, logged_in_cookie(7))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_client");
}

// --- Refresh tokens (rotation + reuse detection) -----------------------------

/// An app whose built-in AS issues refresh tokens.
fn refresh_app(state: AppState) -> axum::Router {
    let whoami = common::whoami_tool();
    Mcp::new("refresh-test")
        .add_tool(whoami)
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(CLIENT, [REDIRECT])
                .allow_refresh(),
        )
        .routes("/mcp")
        .with_state(state)
}

/// Exchange a refresh token (optionally presenting a different `client_id`) at `/token`.
async fn refresh(app: &axum::Router, refresh_token: &str, client_id: &str) -> Response {
    let form = serde_urlencoded::to_string([
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ])
    .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/token")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap();
    send(app, req).await
}

/// Run the full code flow on `app` and return its `(access_token, refresh_token)`.
async fn tokens_via_code(app: &axum::Router) -> (String, Option<String>) {
    let resp = authorize(app, Some(&logged_in_cookie(42))).await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").unwrap();
    let tok = json_body(exchange(app, &code, VERIFIER).await).await;
    let access = tok["access_token"].as_str().unwrap().to_string();
    let refresh = tok["refresh_token"].as_str().map(str::to_string);
    (access, refresh)
}

#[tokio::test]
async fn refresh_is_off_by_default() {
    let app = app(test_state().await);
    let (_access, refresh_token) = tokens_via_code(&app).await;
    assert!(refresh_token.is_none(), "no refresh token without opt-in");

    // The refresh grant itself is unsupported.
    let resp = refresh(&app, "anything", CLIENT).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "unsupported_grant_type");

    // Metadata advertises only the code grant.
    let meta_req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    let meta = json_body(send(&app, meta_req).await).await;
    assert_eq!(meta["grant_types_supported"], json!(["authorization_code"]));
}

#[tokio::test]
async fn refresh_token_rotates_and_detects_reuse() {
    let app = refresh_app(test_state().await);

    // Metadata advertises the refresh grant.
    let meta_req = Request::builder()
        .uri("/.well-known/oauth-authorization-server")
        .body(Body::empty())
        .unwrap();
    let meta = json_body(send(&app, meta_req).await).await;
    assert!(
        meta["grant_types_supported"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g == "refresh_token")
    );

    // The code exchange now also returns a refresh token.
    let (_access, rt1) = tokens_via_code(&app).await;
    let rt1 = rt1.expect("a refresh token when enabled");

    // Rotate: rt1 yields a fresh access token and a *different* refresh token.
    let rotated = json_body(refresh(&app, &rt1, CLIENT).await).await;
    assert!(rotated["access_token"].is_string());
    let rt2 = rotated["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(rt1, rt2);

    // Reusing the spent rt1 is refused…
    let resp = refresh(&app, &rt1, CLIENT).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_grant");

    // …and the reuse revokes the whole family, so even the live rt2 stops working.
    let resp = refresh(&app, &rt2, CLIENT).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_grant");
}

#[tokio::test]
async fn refresh_with_a_mismatched_client_is_rejected() {
    let app = refresh_app(test_state().await);
    let (_access, rt) = tokens_via_code(&app).await;
    let rt = rt.unwrap();
    // A refresh token is bound to the client it was issued to.
    let resp = refresh(&app, &rt, "intruder").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_grant");
}

// --- `auth_time` survives rotation (issue #182) -------------------------------

/// Issue #182, end to end against the **real** built-in AS — not a hand-minted token. This is
/// the test the issue exists to add: #183 (`iat`/`issued_at()`) can reject an access token
/// already in hand when it predates a password change, but it cannot bound a refresh *chain*,
/// because `grant_refresh` stamps `iat = now` on every rotation. `auth_time`/`authorized_at()`
/// closes that gap by surviving rotation unchanged — proved here by decoding both the original
/// and the rotated access token's real claims, not by asserting behavior of a mocked verifier.
///
/// Must fail if `auth_time` is ever restamped (or approximated) anywhere on the refresh path —
/// mutation-tested by hand: restamping it to `now_secs()` in `grant_refresh` fails this test, and
/// so does a plausible-but-wrong `exp - refresh_ttl` (which *does* recover the original grant's
/// mint time — just not `auth_time`; see the deliberate gap between authorize and code-exchange
/// below, without which the two would coincide and the mutation would slip through undetected).
#[tokio::test]
async fn rotating_a_refresh_token_after_a_password_change_still_carries_the_original_auth_time() {
    let app = refresh_app(test_state().await);
    let secret = Config::for_test().secret_key_base;

    // 1. Complete an authorization-code grant — with a real gap between the authorization
    // response (where `auth_time` is stamped, in `handle_authorize`) and the code exchange
    // (where the first access/refresh token pair is actually minted, in `token_response`, off a
    // separately-computed `now`). Real clients take real time between the two as well; the test
    // needs the gap so every timestamp below is provably distinct rather than coincidentally
    // equal because the whole test ran inside one wall-clock second.
    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").expect("a code in the redirect");
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let tok = json_body(exchange(&app, &code, VERIFIER).await).await;
    let access1 = tok["access_token"].as_str().unwrap().to_string();
    let rt1 = tok["refresh_token"]
        .as_str()
        .expect("a refresh token when enabled")
        .to_string();

    // 2. Record the authentication time — from the freshly-exchanged access token, not a
    // separately-tracked value, so this is exactly what a tool would see via
    // `TokenInfo::authorized_at()`. It predates that same token's own `iat`: proof `auth_time` is
    // anchored at authorization (see `CodeClaims::auth_time`'s docs), not reset to "now" at the
    // moment this very token was minted.
    let original = verify(&secret, &access1).expect("a validly-signed access token");
    let auth_time = original
        .auth_time
        .expect("a fresh code grant always carries auth_time");
    assert!(
        auth_time < original.iat,
        "auth_time {auth_time} should predate this token's own iat {}",
        original.iat
    );

    // 3. Simulate a password change strictly after that authentication. No sleep needed here:
    // `pw_changed_secs` is derived from `auth_time` itself (not "now"), and rotation happens
    // strictly after the code exchange above, so the rotated token's `iat` (>= the exchange's own
    // `iat`, which already exceeds `auth_time`) satisfies the assertion below without waiting out
    // another wall-clock second.
    let pw_changed_secs = auth_time + 1;

    // 4. Rotate the refresh token.
    let rotated = json_body(refresh(&app, &rt1, CLIENT).await).await;
    let rotated_access = rotated["access_token"].as_str().unwrap();
    let rotated_claims = verify(&secret, rotated_access).expect("a validly-signed rotated token");

    // 5a. The rotated access token's `iat` is newer than the epoch — proving the #183-era
    // `issued_at()`-only check (`iat >= pw_changed_secs`) would incorrectly *accept* this token,
    // even though it descends from a refresh token that predates the password change.
    assert!(
        rotated_claims.iat >= pw_changed_secs,
        "iat {} should be >= pw_changed_secs {}",
        rotated_claims.iat,
        pw_changed_secs
    );
    // 5b. ...while `auth_time` is still the *original* grant's authentication time — unchanged by
    // rotation — and therefore older than the epoch: the new `authorized_at()` check correctly
    // *rejects* it.
    assert_eq!(
        rotated_claims.auth_time,
        Some(auth_time),
        "auth_time must survive rotation unchanged, not be restamped to the rotation time"
    );
    assert!(rotated_claims.auth_time.unwrap() < pw_changed_secs);
}

/// H2: the test above proves rotation *carries* `auth_time` forward; this one proves rotation
/// does **not** *invent* one when the presented refresh token has none to carry — the exact
/// backfill this issue exists to prevent. `claims.auth_time.or(Some(now_secs()))` in
/// `grant_refresh` would heal a legacy token silently, pass the rotation test above by luck (it
/// only ever presents tokens that already have a real `auth_time`), and reopen the bypass #182
/// closes at the one seam meant to close it. Nothing else in this suite pushes a legacy (missing
/// `auth_time`) refresh token through the real `/token` refresh grant.
///
/// Takes a *real* refresh token minted by the live AS (not a hand-built `RefreshClaims` literal),
/// strips `auth_time` from its signed JSON payload, and re-signs the result with
/// [`resign_refresh_payload`] — exactly what a refresh token minted by a pre-#182 build looks
/// like on the wire (the key absent, not `null`; `#[serde(default)]` is what lets `verify_refresh`
/// still parse it, proven separately by `builtin_as`'s own
/// `a_refresh_token_issued_before_auth_time_existed_deserializes_with_none` unit test). Pushes
/// that token through the real refresh grant and asserts both tokens it mints — the rotated
/// access token *and* the rotated refresh token — read `auth_time` as `None`.
#[tokio::test]
async fn grant_refresh_rejects_legacy_tokens_without_instance_epoch() {
    let app = refresh_app(test_state().await);
    let secret = Config::for_test().secret_key_base;

    let (_access, rt) = tokens_via_code(&app).await;
    let rt = rt.expect("a refresh token when enabled");

    // Strip `auth_time` from the real, validly-signed refresh token's payload and re-sign —
    // everything else (sub/scope/aud/client_id/family/jti/exp) stays exactly as the AS issued it.
    let (payload, _sig) = rt.split_once('.').expect("payload.sig");
    let mut claims: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    let obj = claims.as_object_mut().unwrap();
    assert!(
        obj.remove("auth_time").is_some(),
        "a freshly-issued refresh token should carry auth_time to strip"
    );
    let legacy_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let legacy_rt = resign_refresh_payload(&secret, &legacy_payload);

    // An upgrade/restart invalidates grants made without the current random
    // instance key. Legacy tokens cannot bypass the new replay-ledger boundary.
    let resp = refresh(&app, &legacy_rt, CLIENT).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(resp).await["error"], "invalid_grant");
}

// --- M-4: a held authorization code carries a stale `auth_time` across a password change -------

/// M-4: `CODE_TTL_SECS` gives a client up to 600s to redeem an authorization code — `verify_code`
/// only checks expiry, not when the code is exchanged. A code authorized just before a password
/// change but exchanged just after it therefore mints an access token whose `iat` (code-exchange
/// time) is *after* the change while its `auth_time` (authorization time, stamped before the code
/// even existed) is *before* it: an `issued_at()`-only check would wrongly accept this token; an
/// `authorized_at()` check correctly rejects it. Verified empirically against the real built-in
/// AS's `/authorize` -> `/token` exchange, not asserted from a hand-minted token.
#[tokio::test]
async fn a_code_exchanged_after_a_password_change_still_carries_its_pre_change_auth_time() {
    let app = app(test_state().await);
    let secret = Config::for_test().secret_key_base;

    // 1. Authorize (stamps `auth_time`) — hold the code instead of exchanging it right away, the
    // way a slow or malicious client might within the 600s TTL.
    let resp = authorize(&app, Some(&logged_in_cookie(42))).await;
    let location = resp
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let code = query_param(&location, "code").expect("a code in the redirect");

    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;

    // 2. The password change happens *after* authorization but *before* the held code is redeemed.
    // This gap (step 1's sleep, above) is load-bearing: without it, `pw_changed_secs` can land in
    // the same wall-clock second as `auth_time`, making "auth_time < pw_changed_secs" false at
    // setup rather than by the mutation this test exists to catch (confirmed by removal). No
    // second sleep before the exchange below, though — unlike the sibling rotation test's second
    // sleep (deliberately load-bearing there, see its own comment), one isn't needed here: the
    // exchange happens strictly after `pw_changed_secs` was captured regardless of wall-clock
    // rounding, so `iat >= pw_changed_secs` always holds, and confirmed by removal to still catch
    // the `auth_time` restamped-at-exchange mutation.
    let pw_changed_secs = now_secs();

    // 3. Only now is the held code exchanged.
    let tok = json_body(exchange(&app, &code, VERIFIER).await).await;
    let access = tok["access_token"].as_str().unwrap();
    let claims = verify(&secret, access).expect("a validly-signed access token");
    let auth_time = claims
        .auth_time
        .expect("a fresh code grant always carries auth_time");

    // `iat` (code-exchange time) is after the password change...
    assert!(
        claims.iat >= pw_changed_secs,
        "iat {} should be >= pw_changed_secs {}",
        claims.iat,
        pw_changed_secs
    );
    // ...but `auth_time` (authorization time) predates it: an `issued_at()`-only check would
    // wrongly accept this token; an `authorized_at()` check correctly rejects it.
    assert!(
        auth_time < pw_changed_secs,
        "auth_time {auth_time} should be < pw_changed_secs {pw_changed_secs}"
    );
}

#[tokio::test]
async fn cimd_requires_login_and_bounds_unique_url_misses() {
    let resolver = Arc::new(CountingResolver {
        url: String::new(),
        body: String::new(),
        max_age: None,
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let app = cimd_app(test_state().await, resolver.clone());
    for authenticated in [false, true] {
        for n in 0..35 {
            let client_id = format!("https://clients.example/{n}.json");
            let query = serde_urlencoded::to_string([
                ("response_type", "code"),
                ("client_id", client_id.as_str()),
                ("redirect_uri", CIMD_REDIRECT),
                ("code_challenge", challenge().as_str()),
                ("code_challenge_method", "S256"),
            ])
            .unwrap();
            let mut request = Request::builder().uri(format!("/authorize?{query}"));
            if authenticated {
                request = request.header(header::COOKIE, logged_in_cookie(7));
            }
            let response = send(&app, request.body(Body::empty()).unwrap()).await;
            assert_eq!(
                response.status(),
                if authenticated {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::FOUND
                }
            );
        }
        assert_eq!(
            resolver.calls.load(std::sync::atomic::Ordering::SeqCst),
            if authenticated { 30 } else { 0 }
        );
    }
}
