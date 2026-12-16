//! Issue #187: a session cookie stolen *before* an app-level revocation (e.g. a password
//! change, via `onrush_auth::revoke_sessions`) must not still authenticate *after* it — neither
//! at the built-in Authorization Server's `/authorize`/`/authorize/consent` (which would stamp a
//! fresh `auth_time` from a revoked cookie, exactly the gap #182 documented but could not close),
//! nor on a plain session-authenticated `tools/call` that never goes through the AS at all.
//!
//! Both paths resolve the caller through `onrush_web::authz::actor_from_session_checked`, which
//! — only when the app has installed a `SharedSessionAuthVerifier` via `AppState::manage` —
//! consults it before trusting the session cookie's user id. `onrush-mcp` deliberately never
//! depends on `onrush-auth` (see `crates/onrush-mcp/src/auth/builtin_as.rs`'s module doc and
//! issue #187 itself), so these tests use a small self-contained fake verifier rather than
//! `onrush_auth::SessionRevocationVerifier` — they prove the *hook* is consulted at every call
//! site; the `auth_version`-comparison logic of the real, `onrush-auth`-provided implementation
//! has its own tests in that crate (`crates/onrush-auth/src/lib.rs`,
//! `tests::revocation::checked_actor_resolution`).

mod common;

use common::whoami_tool;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush_core::{AnyId, Config};
use onrush_mcp::{Mcp, OAuth};
use onrush_orm::Repo;
use onrush_web::authz::SessionAuthVerifier;
use onrush_web::session::{Session, cookie_name};
use onrush_web::{AppState, SharedSessionAuthVerifier};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CLIENT: &str = "test-client";
const REDIRECT: &str = "https://app.example/callback";
// A PKCE verifier (>= 43 chars); its S256 challenge is computed at runtime.
const PKCE_VERIFIER: &str = "onrush-test-pkce-verifier-0123456789-abcdefghij";

/// A fake [`SessionAuthVerifier`]: rejects exactly the user ids a test has [`revoke`](Self::revoke)d,
/// everyone else passes. Stands in for `onrush_auth::SessionRevocationVerifier` (see this file's
/// module docs for why) — it exercises only whether each call site *consults* an installed
/// verifier and *honors* its answer, not the `auth_version` comparison itself.
#[derive(Clone, Default)]
struct RevocationList(Arc<Mutex<HashSet<AnyId>>>);

impl RevocationList {
    fn revoke(&self, user_id: impl Into<AnyId>) {
        self.0.lock().unwrap().insert(user_id.into());
    }
}

#[async_trait]
impl SessionAuthVerifier for RevocationList {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        !self.0.lock().unwrap().contains(&user_id)
    }
}

async fn test_state(verifier: Option<SharedSessionAuthVerifier>) -> AppState {
    let state = onrush_test::app_state().build().await;
    match verifier {
        Some(v) => state.manage(v),
        None => state,
    }
}

/// An app with the built-in AS (auto-consenting static client), for `/authorize` tests.
fn oauth_app(state: AppState) -> axum::Router {
    Mcp::new("revocation-as-test")
        .add_tool(whoami_tool())
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(CLIENT, [REDIRECT]),
        )
        .routes("/mcp")
        .with_state(state)
}

/// An app with the built-in AS *and* dynamic client registration, for `/authorize/consent`
/// tests (only a CIMD-resolved or dynamically-registered client goes through interactive
/// consent — a statically enrolled one auto-consents, see `oauth_app`).
#[allow(deprecated)] // exercising the deprecated-but-still-functional DCR opt-in
fn dcr_app(state: AppState) -> axum::Router {
    Mcp::new("revocation-consent-test")
        .add_tool(whoami_tool())
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .allow_dynamic_registration(),
        )
        .routes("/mcp")
        .with_state(state)
}

/// An app with **no** OAuth configured at all — the built-in AS is off, so a `tools/call`
/// resolves its actor from a plain session cookie via `make_ctx`'s fallback branch.
fn session_only_app(state: AppState) -> axum::Router {
    Mcp::new("revocation-session-test")
        .add_tool(whoami_tool())
        .routes("/mcp")
        .with_state(state)
}

fn challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(PKCE_VERIFIER.as_bytes()))
}

/// A signed session cookie for a logged-in user (no `auth_version` machinery here —
/// `onrush-mcp` doesn't know that concept; the fake verifier keys purely on user id).
fn logged_in_cookie(user_id: impl Into<AnyId>) -> String {
    let session = Session::empty();
    session.put_user_id(user_id);
    let signed = session.sign(&Config::for_test().secret_key_base);
    format!("{}={signed}", cookie_name(false))
}

async fn send(app: &axum::Router, req: Request<Body>) -> Response {
    app.clone().oneshot(req).await.unwrap()
}

async fn text_body(resp: Response) -> String {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn json_body(resp: Response) -> Value {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn location_of(resp: &Response) -> String {
    resp.headers()
        .get(header::LOCATION)
        .expect("a Location header")
        .to_str()
        .unwrap()
        .to_string()
}

/// Run `/authorize` for the statically-enrolled `CLIENT` (auto-consents), with `cookie`.
async fn authorize(app: &axum::Router, cookie: &str) -> Response {
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge().as_str()),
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

async fn register(app: &axum::Router, body: Value) -> Response {
    let req = Request::builder()
        .method("POST")
        .uri("/register")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    send(app, req).await
}

fn form_field(html: &str, name: &str) -> Option<String> {
    let marker = format!("name=\"{name}\" value=\"");
    let start = html.find(&marker)? + marker.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

async fn post_consent(app: &axum::Router, fields: &[(&str, &str)], cookie: &str) -> Response {
    let form = serde_urlencoded::to_string(fields).unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/authorize/consent")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie)
        .body(Body::from(form))
        .unwrap();
    send(app, req).await
}

async fn call_whoami(app: &axum::Router, cookie: &str) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "whoami", "arguments": {}, "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie);
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    json_body(send(app, req).await).await
}

// --- `/authorize` (auto-consent, statically enrolled client) ------------------------------

#[tokio::test]
async fn no_verifier_installed_authorize_behaves_exactly_as_before_187() {
    // Backward-compat baseline: nothing managed ⇒ actor_from_session_checked is identical to
    // actor_from_session_unchecked, so a signed-in session mints a code, full stop.
    let app = oauth_app(test_state(None).await);
    let resp = authorize(&app, &logged_in_cookie(42)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert!(location_of(&resp).contains("code="));
}

#[tokio::test]
async fn a_session_revoked_after_it_was_minted_cannot_authorize_a_code() {
    let verifier = RevocationList::default();
    let app = oauth_app(test_state(Some(Arc::new(verifier.clone()))).await);
    let cookie = logged_in_cookie(42);

    // Before the "password change": the session authorizes normally.
    let resp = authorize(&app, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert!(
        location_of(&resp).contains("code="),
        "must mint a code before revocation"
    );

    // The password change: revoke every session for user 42.
    verifier.revoke(42);

    // The SAME session cookie, replayed after the revocation, must not mint a fresh code —
    // this is the property #187 exists for: no fresh `auth_time` from a revoked cookie.
    let resp = authorize(&app, &cookie).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = location_of(&resp);
    assert!(
        !location.contains("code="),
        "a revoked session must not mint a code, got redirect to {location}"
    );
    assert!(
        location.starts_with("/login"),
        "a revoked session is sent to log in again, same as never having logged in"
    );
}

#[tokio::test]
async fn a_revoked_uuid_session_cannot_authorize_a_code() {
    // K7: the verifier is asked about a uuid user like any other, and its "no" is final.
    let user: onrush_core::uuid::Uuid = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60".parse().unwrap();
    let verifier = RevocationList::default();
    let app = oauth_app(test_state(Some(Arc::new(verifier.clone()))).await);
    let cookie = logged_in_cookie(user);
    assert!(location_of(&authorize(&app, &cookie).await).contains("code="));

    verifier.revoke(user);
    // An integer user with other digits is untouched.
    assert!(location_of(&authorize(&app, &logged_in_cookie(42)).await).contains("code="));
    let location = location_of(&authorize(&app, &cookie).await);
    assert!(location.starts_with("/login"), "{location}");
}

// --- `/authorize/consent` (interactive approval, dynamically-registered client) -----------

#[tokio::test]
async fn a_session_revoked_between_rendering_and_approving_consent_is_rejected() {
    let verifier = RevocationList::default();
    let app = dcr_app(test_state(Some(Arc::new(verifier.clone()))).await);

    let reg = json_body(register(&app, json!({ "redirect_uris": [REDIRECT] })).await).await;
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let ch = challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", REDIRECT),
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
    assert_eq!(resp.status(), StatusCode::OK, "an interactive consent page");
    let csrf = form_field(&text_body(resp).await, "csrf").expect("a csrf token in the page");

    // Revoke user 7 between rendering the consent page and approving it — e.g. the user
    // changed their password in another tab while this one sat open.
    verifier.revoke(7);

    let resp = post_consent(
        &app,
        &[
            ("client_id", client_id.as_str()),
            ("redirect_uri", REDIRECT),
            ("code_challenge", ch.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("csrf", csrf.as_str()),
            ("decision", "approve"),
        ],
        &logged_in_cookie(7),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "a revoked session must not be allowed to approve consent and mint a code"
    );
}

// --- Plain session-authenticated `tools/call` (no OAuth configured at all) ----------------

#[tokio::test]
async fn no_verifier_installed_a_plain_session_call_behaves_exactly_as_before_187() {
    let app = session_only_app(test_state(None).await);
    let body = call_whoami(&app, &logged_in_cookie(42)).await;
    assert_eq!(body["result"]["structuredContent"]["user"], 42);
}

#[tokio::test]
async fn a_revoked_session_cannot_authenticate_a_plain_tool_call() {
    // This is the case #187's "broad fix" decision exists to cover: a tool call reached
    // *without* ever going through the built-in AS's `/authorize` at all. If the hook only
    // lived in `handle_authorize`/`handle_consent`, this call would still succeed after
    // revocation.
    let verifier = RevocationList::default();
    let app = session_only_app(test_state(Some(Arc::new(verifier.clone()))).await);
    let cookie = logged_in_cookie(42);

    let body = call_whoami(&app, &cookie).await;
    assert_eq!(body["result"]["structuredContent"]["user"], 42);

    verifier.revoke(42);

    let body = call_whoami(&app, &cookie).await;
    // Pin down *why* `user` reads `Value::Null` below: the call must still succeed as the
    // tool it is (a JSON-RPC result, not an error, not an empty body) — a broken endpoint
    // would also make a bare `body["result"]["structuredContent"]["user"]` index read as
    // `Value::Null` (indexing through an absent key never panics), which would let this test
    // pass for the wrong reason and stop distinguishing "resolved anonymous" from "endpoint
    // stopped responding."
    assert!(
        body.get("error").is_none(),
        "expected no JSON-RPC error from a revoked-but-still-a-valid-request call, got: {body}"
    );
    assert!(
        body["result"]["structuredContent"].is_object(),
        "expected the tool to actually run and return structured content, got: {body}"
    );
    assert_eq!(
        body["result"]["structuredContent"]["user"],
        Value::Null,
        "a revoked session must resolve to an anonymous caller, not the identity it named"
    );
}
