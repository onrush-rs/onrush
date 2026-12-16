//! End-to-end tests for the OAuth Resource Server: the Bearer challenge, protected-resource
//! discovery, audience binding, scope enforcement, and token-derived actor/scopes/claims in
//! McpCtx (issue #180 covers `McpCtx::token`/`TokenInfo` specifically — credential-epoch
//! binding).

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use onrush_core::Config;
use onrush_mcp::auth::token::{TokenClaims, issue, now_secs};
use onrush_mcp::{
    AuthError, Mcp, OAuth, TokenVerifier, ToolDef, ToolResult, VerifiedToken, VerifyCtx,
};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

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

/// A `whoami` tool that echoes the call's actor, scopes, and the verified token's `iat` and
/// `auth_time` (`None` serializes as JSON `null`, which is exactly the "no wrong value" issue
/// #180/#182 asks a non-OAuth call, or a claim-less token, to see).
fn whoami_tool() -> ToolDef {
    ToolDef::from_handler(
        "whoami",
        "Report the caller's identity, scopes, token iat, and token auth_time",
        json!({ "type": "object" }),
        |ctx, _args| async move {
            let iat = ctx.token().and_then(|t| t.issued_at());
            let auth_time = ctx.token().and_then(|t| t.authorized_at());
            Ok(ToolResult::json(json!({
                "user": ctx.actor().user_id_as::<i64>(),
                "scopes": ctx.scopes(),
                "iat": iat,
                "auth_time": auth_time,
            })))
        },
    )
    // A read: these tests are about the token's claims, not its scopes.
    .with_scope(onrush_mcp::ToolScope::Read)
}

/// A token-protected endpoint exposing [`whoami_tool`].
fn app(state: AppState) -> axum::Router {
    Mcp::new("oauth-test")
        .add_tool(whoami_tool())
        .oauth(OAuth::builtin().require_scope("mcp:read"))
        .routes("/mcp")
        .with_state(state)
}

/// The same [`whoami_tool`], but with no `.oauth(...)` configured at all — a session-cookie (or,
/// here, entirely anonymous) endpoint. `ctx.token()` must read `None` for every call through
/// this router: there is no Bearer token to have claims in the first place.
fn app_without_oauth(state: AppState) -> axum::Router {
    Mcp::new("no-oauth-test")
        .add_tool(whoami_tool())
        .routes("/mcp")
        .with_state(state)
}

/// A tool standing in for an app's `require_admin`: the exact credential-epoch-binding pattern
/// `McpCtx::token`'s docs show — reject a token minted before `pw_changed_secs`, fail closed
/// (reject, don't guess) when there's no token or no `iat` at all.
fn epoch_gated_tool(pw_changed_secs: i64) -> ToolDef {
    ToolDef::from_handler(
        "sensitive_action",
        "Only callable with a credential minted after the last password change",
        json!({ "type": "object" }),
        move |ctx, _args| async move {
            let issued_at = ctx.token().and_then(|t| t.issued_at());
            match issued_at {
                Some(iat) if iat >= pw_changed_secs => Ok(ToolResult::json(json!({ "ok": true }))),
                _ => Ok(ToolResult::error(
                    "this credential predates the last password change",
                )),
            }
        },
    )
    // A read: these tests are about the token's claims, not its scopes.
    .with_scope(onrush_mcp::ToolScope::Read)
}

/// An endpoint exposing [`epoch_gated_tool`], bound to a `pw_changed_secs` epoch chosen by the
/// test.
fn app_with_epoch_gate(state: AppState, pw_changed_secs: i64) -> axum::Router {
    Mcp::new("epoch-gate-test")
        .add_tool(epoch_gated_tool(pw_changed_secs))
        .oauth(OAuth::builtin().require_scope("mcp:read"))
        .routes("/mcp")
        .with_state(state)
}

/// Like [`epoch_gated_tool`], but checking `authorized_at()` (`auth_time`) instead of
/// `issued_at()` (`iat`) — issue #182's pattern, which bounds a refresh chain because
/// `auth_time` doesn't reset on rotation the way `iat` does. Fails closed the same way: no
/// token, or a token with no `auth_time` at all (a legacy refresh token predating this field, or
/// an external IdP that never sends it), is treated as stale too.
fn auth_time_gated_tool(pw_changed_secs: i64) -> ToolDef {
    ToolDef::from_handler(
        "sensitive_action",
        "Only callable with a credential whose *authentication* postdates the last password change",
        json!({ "type": "object" }),
        move |ctx, _args| async move {
            let auth_time = ctx.token().and_then(|t| t.authorized_at());
            match auth_time {
                Some(t) if t >= pw_changed_secs => Ok(ToolResult::json(json!({ "ok": true }))),
                _ => Ok(ToolResult::error(
                    "this credential's authentication predates the last password change",
                )),
            }
        },
    )
    // A read: these tests are about the token's claims, not its scopes.
    .with_scope(onrush_mcp::ToolScope::Read)
}

/// An endpoint exposing [`auth_time_gated_tool`], bound to a `pw_changed_secs` epoch chosen by
/// the test.
fn app_with_auth_time_gate(state: AppState, pw_changed_secs: i64) -> axum::Router {
    Mcp::new("auth-time-gate-test")
        .add_tool(auth_time_gated_tool(pw_changed_secs))
        .oauth(OAuth::builtin().require_scope("mcp:read"))
        .routes("/mcp")
        .with_state(state)
}

async fn post(app: &axum::Router, body: Value, bearer: Option<&str>) -> Response {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    if let Some(t) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

async fn get(app: &axum::Router, uri: &str) -> Response {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    app.clone().oneshot(req).await.unwrap()
}

async fn json_body(resp: Response) -> Value {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn mint(secret: &str, audience: &str, scope: &str, sub: &str, exp_offset: i64) -> String {
    mint_with_iat(secret, audience, scope, sub, exp_offset, now_secs())
}

/// Like [`mint`], with control over the token's `iat` — for the epoch-binding tests, which need
/// tokens minted at specific, known instants relative to a simulated password change. Never sets
/// `auth_time` (see [`mint_with_claims`] for a token that does).
fn mint_with_iat(
    secret: &str,
    audience: &str,
    scope: &str,
    sub: &str,
    exp_offset: i64,
    iat: i64,
) -> String {
    mint_with_claims(secret, audience, scope, sub, exp_offset, iat, None)
}

/// Like [`mint_with_iat`], with control over `auth_time` too — for asserting that
/// `TokenInfo::authorized_at()` carries exactly this value through to a tool, independent of
/// `iat`.
#[allow(clippy::too_many_arguments)]
fn mint_with_claims(
    secret: &str,
    audience: &str,
    scope: &str,
    sub: &str,
    exp_offset: i64,
    iat: i64,
    auth_time: Option<i64>,
) -> String {
    issue(
        secret,
        &TokenClaims {
            sub: sub.into(),
            scope: scope.into(),
            aud: audience.into(),
            exp: now_secs() + exp_offset,
            iat,
            auth_time,
            client_id: None,
            rev: None,
        },
    )
}

/// Read the canonical resource (audience) the server advertises.
async fn audience(app: &axum::Router) -> String {
    let meta = json_body(get(app, "/.well-known/oauth-protected-resource").await).await;
    meta["resource"].as_str().unwrap().to_string()
}

/// Merge the required per-request `_meta` into `params` — every request needs this now that
/// MCP has no `initialize` handshake (2026-07-28 statelessness).
fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

fn call_whoami() -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": with_meta(json!({ "name": "whoami", "arguments": {} })) })
}

const SECRET: &str = "test-secret-key-base-must-be-32+chars-long";

fn secret() -> String {
    Config::for_test().secret_key_base
}

#[tokio::test]
async fn missing_bearer_is_a_401_challenge_with_discovery_pointer() {
    let app = app(test_state().await);
    let resp = post(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let www = resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(www.contains("Bearer"));
    assert!(www.contains("error=\"invalid_token\""));
    assert!(www.contains("resource_metadata="));
    assert!(www.contains("/.well-known/oauth-protected-resource"));
}

#[tokio::test]
async fn protected_resource_metadata_is_served() {
    let app = app(test_state().await);
    let resp = get(&app, "/.well-known/oauth-protected-resource").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let meta = json_body(resp).await;
    assert!(meta["resource"].as_str().unwrap().ends_with("/mcp"));
    assert!(!meta["authorization_servers"].as_array().unwrap().is_empty());
    assert_eq!(meta["scopes_supported"], json!(["mcp:read"]));
    assert_eq!(meta["bearer_methods_supported"], json!(["header"]));
}

#[tokio::test]
async fn a_valid_token_authenticates_and_populates_actor_and_scopes() {
    let app = app(test_state().await);
    let aud = audience(&app).await;
    let token = mint(&secret(), &aud, "mcp:read mcp:write", "42", 600);

    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(body["result"]["structuredContent"]["user"], 42);
    let scopes = body["result"]["structuredContent"]["scopes"]
        .as_array()
        .unwrap();
    assert!(scopes.iter().any(|s| s == "mcp:read"));
}

#[tokio::test]
async fn wrong_audience_is_rejected() {
    let app = app(test_state().await);
    let token = mint(&secret(), "https://someone-else/mcp", "mcp:read", "42", 600);
    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn missing_required_scope_is_a_403() {
    let app = app(test_state().await);
    let aud = audience(&app).await;
    // The token is valid + audience-bound, but lacks the required `mcp:read` scope.
    let token = mint(&secret(), &aud, "mcp:other", "42", 600);
    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let www = resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(www.contains("insufficient_scope"));
}

#[tokio::test]
async fn expired_token_is_rejected() {
    let app = app(test_state().await);
    let aud = audience(&app).await;
    let token = mint(&secret(), &aud, "mcp:read", "42", -1);
    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_token_signed_with_the_wrong_secret_is_rejected() {
    let app = app(test_state().await);
    let aud = audience(&app).await;
    let token = mint(SECRET, &aud, "mcp:read", "42", 600); // not the app secret
    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// issue #180: a tool sees the `iat` of the token that authenticated it — the verified value,
/// not something re-derived from the raw header.
#[tokio::test]
async fn a_tool_sees_the_iat_of_the_token_that_authenticated_it() {
    let app = app(test_state().await);
    let aud = audience(&app).await;
    // Pin `iat` to a value with no relation to "now", so this can only pass if the number a tool
    // sees really did travel from this token's own claims — not, say, the moment the server
    // happened to receive the request.
    let minted_at = now_secs() - 12_345;
    let token = mint_with_iat(&secret(), &aud, "mcp:read", "42", 600, minted_at);

    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["structuredContent"]["iat"], json!(minted_at));
}

/// issue #182: a tool sees the `auth_time` of the token that authenticated it, independent of
/// `iat` — the whole reason `TokenInfo::authorized_at()` exists rather than reusing `issued_at()`.
#[tokio::test]
async fn a_tool_sees_the_auth_time_of_the_token_that_authenticated_it() {
    let app = app(test_state().await);
    let aud = audience(&app).await;
    // Pin `iat` and `auth_time` to two *different* values with no relation to "now" or each
    // other, so this can only pass if the number a tool sees really is `auth_time`, not `iat`
    // (which the pre-#182 accessor would report) mislabeled.
    let minted_at = now_secs() - 100;
    let authenticated_at = now_secs() - 99_999;
    let token = mint_with_claims(
        &secret(),
        &aud,
        "mcp:read",
        "42",
        600,
        minted_at,
        Some(authenticated_at),
    );

    let resp = post(&app, call_whoami(), Some(&token)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["structuredContent"]["iat"], json!(minted_at));
    assert_eq!(
        body["result"]["structuredContent"]["auth_time"],
        json!(authenticated_at)
    );
}

/// issue #180/#182: a tool called with no OAuth at all sees `None` (JSON `null`) for both the
/// token's `iat` and `auth_time` — never a wrong value (a stale zero, or the current time) that
/// an epoch check might mistake for a real, trustworthy claim.
#[tokio::test]
async fn a_tool_called_without_oauth_sees_no_token_claims() {
    let app = app_without_oauth(test_state().await);
    // No `Authorization` header at all — this endpoint has no `.oauth(...)`, so there is no
    // Bearer challenge to fail; the call reaches the tool as an anonymous caller.
    let resp = post(&app, call_whoami(), None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["structuredContent"]["user"], Value::Null);
    assert_eq!(body["result"]["structuredContent"]["iat"], Value::Null);
    assert_eq!(
        body["result"]["structuredContent"]["auth_time"],
        Value::Null
    );
}

/// issue #180's motivating pattern, end to end: a token minted before a simulated password
/// change is rejected by app-side logic; one minted after is accepted. This is exactly what
/// `McpCtx::token`'s docs promise `iat` is for — onrush carries the claim, the app owns the
/// epoch comparison.
#[tokio::test]
async fn the_epoch_binding_pattern_rejects_a_stale_credential_and_accepts_a_fresh_one() {
    let pw_changed_secs = now_secs();
    let app = app_with_epoch_gate(test_state().await, pw_changed_secs);
    let aud = audience(&app).await;
    let call = || {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta(json!({ "name": "sensitive_action", "arguments": {} })) })
    };

    // Minted before the password change: the app's `require_admin`-style check must refuse it.
    let stale = mint_with_iat(&secret(), &aud, "mcp:read", "42", 600, pw_changed_secs - 60);
    let resp = post(&app, call(), Some(&stale)).await;
    assert_eq!(resp.status(), StatusCode::OK); // a tool-level rejection, not a transport error
    let body = json_body(resp).await;
    assert_eq!(body["result"]["isError"], true);

    // Minted after: the same check accepts it.
    let fresh = mint_with_iat(&secret(), &aud, "mcp:read", "42", 600, pw_changed_secs + 60);
    let resp = post(&app, call(), Some(&fresh)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(body["result"]["structuredContent"]["ok"], true);
}

/// issue #182's motivating pattern, end to end via `McpCtx`/`authorized_at()` — the
/// `iat`-equivalent of the test above, but also covering the case #180's version couldn't even
/// express: a token whose `iat` looks fresh but whose `auth_time` is stale (or absent, the
/// legacy-refresh-token case) must still be refused. `oauth_as.rs`'s
/// `rotating_a_refresh_token_after_a_password_change_still_carries_the_original_auth_time` proves
/// the built-in AS produces exactly such a token on rotation; this test proves the app-side check
/// pattern the docs show actually catches it.
#[tokio::test]
async fn the_auth_time_binding_pattern_rejects_a_stale_or_absent_authentication_and_accepts_a_fresh_one()
 {
    let pw_changed_secs = now_secs();
    let app = app_with_auth_time_gate(test_state().await, pw_changed_secs);
    let aud = audience(&app).await;
    let call = || {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": with_meta(json!({ "name": "sensitive_action", "arguments": {} })) })
    };

    // Authenticated before the password change, even though minted (iat) after it — exactly the
    // shape a rotated access token from a leaked pre-change refresh token has. The check must
    // still refuse it; an `issued_at()`-only check would have wrongly accepted it.
    let stale_auth = mint_with_claims(
        &secret(),
        &aud,
        "mcp:read",
        "42",
        600,
        pw_changed_secs + 60,       // iat: after the change
        Some(pw_changed_secs - 60), // auth_time: before the change
    );
    let resp = post(&app, call(), Some(&stale_auth)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_body(resp).await["result"]["isError"], true);

    // No `auth_time` at all (the legacy-refresh-token case, or an external IdP that never sends
    // one) is refused too — fail closed, never backfilled from `iat`.
    let no_auth_time = mint_with_claims(
        &secret(),
        &aud,
        "mcp:read",
        "42",
        600,
        pw_changed_secs + 60,
        None,
    );
    let resp = post(&app, call(), Some(&no_auth_time)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json_body(resp).await["result"]["isError"], true);

    // Authenticated after the password change: the same check accepts it.
    let fresh_auth = mint_with_claims(
        &secret(),
        &aud,
        "mcp:read",
        "42",
        600,
        pw_changed_secs + 60,
        Some(pw_changed_secs + 60),
    );
    let resp = post(&app, call(), Some(&fresh_auth)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(body["result"]["structuredContent"]["ok"], true);
}

/// Stands in for an app's own `TokenVerifier` — the exact compatibility case issue #180 raises:
/// `TokenVerifier` is public and app-implementable (`OAuth::with_verifier`, and the
/// `oauth-external` JWT verifier are onrush's own instances of the same trait), so adding
/// `issued_at` to `VerifiedToken` was a **breaking change for anyone constructing one via a
/// struct literal** — `VerifiedToken { subject, scopes }` no longer compiles, because
/// `#[non_exhaustive]` plus a third field means only [`VerifiedToken::new`] +
/// [`with_issued_at`](VerifiedToken) build one now. That's a real, one-line break: this impl is
/// what the *migrated* code looks like, and this test is the proof that migrated code compiles,
/// links, and its `iat` genuinely reaches a tool.
struct StaticVerifier;

#[async_trait::async_trait]
impl TokenVerifier for StaticVerifier {
    async fn verify(&self, token: &str, _ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError> {
        if token != "the-external-token" {
            return Err(AuthError::invalid_token("wrong token"));
        }
        Ok(VerifiedToken::new("99", vec!["mcp:read".into()]).with_issued_at(Some(555)))
    }

    /// This test's stand-in IdP mints onrush's own user ids directly, for simplicity — a real
    /// external IdP would leave this `false` and use `OAuth::map_subject` instead (see
    /// `subjects_are_first_party`'s own docs).
    fn subjects_are_first_party(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn an_app_side_token_verifier_still_compiles_and_its_iat_reaches_the_tool() {
    let app = Mcp::new("external-idp-test")
        .add_tool(whoami_tool())
        .oauth(OAuth::with_verifier(Arc::new(StaticVerifier)).require_scope("mcp:read"))
        .routes("/mcp")
        .with_state(test_state().await);

    let resp = post(&app, call_whoami(), Some("the-external-token")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = json_body(resp).await;
    assert_eq!(body["result"]["structuredContent"]["user"], 99);
    assert_eq!(body["result"]["structuredContent"]["iat"], 555);
}
