//! Session revocation (`onrush_auth::revoke_sessions`: log out everywhere, password change)
//! reaches the built-in AS's tokens: an access or refresh token minted before the revocation is
//! refused on its next use; one minted after it works; other users are untouched. Driven end to
//! end through `/authorize` -> `/token` -> `tools/call` with onrush-auth's real
//! `SessionRevocationVerifier`, over a resource tool *and* a hand-written tool.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush_auth::{AuthUser, SessionAuth, SessionRevocationVerifier, revoke_sessions};
use onrush_core::Config;
use onrush_mcp::auth::token::{TokenClaims, issue, now_secs};
use onrush_mcp::{Mcp, OAuth, ToolDef, ToolResult};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::session::{Session, cookie_name};
use onrush_web::{AppState, SharedSessionAuthVerifier};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const CLIENT: &str = "test-client";
const REDIRECT: &str = "https://app.example/callback";
const PKCE_VERIFIER: &str = "onrush-test-pkce-verifier-0123456789-abcdefghij";

#[derive(Clone, toasty::Model, Resource)]
#[table = "tr_users"]
struct TUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
    #[rush(private)]
    password_reset_token_digest: Option<String>,
    #[rush(private)]
    password_reset_sent_at: Option<i64>,
    /// Role names, separated by spaces.
    #[rush(readonly)]
    role: Option<String>,
}

impl AuthUser for TUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

/// Actor-aware: rows belong to `owner_id`, stamped from the token's user.
#[derive(Clone, toasty::Model, Resource)]
#[table = "tr_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: Uuid,
}

/// A hand-written tool reporting the caller.
fn who_tool() -> ToolDef {
    ToolDef::from_handler(
        "who",
        "Report the caller",
        json!({ "type": "object" }),
        |ctx, _| async move {
            Ok(ToolResult::json(json!({
                "user": ctx.actor().user_any_id().map(|i| i.to_string()),
                "manager": ctx.actor().has_role("manager"),
            })))
        },
    )
}

async fn base_state() -> AppState {
    onrush_test::app_state()
        .register::<TUser>()
        .register::<Memo>()
        .claims_from::<TUser>(|user| {
            onrush_core::Claims::roles(user.role.as_deref().unwrap_or("").split_whitespace())
        })
        .build()
        .await
}

fn with_verifier(state: AppState) -> AppState {
    state.manage(SessionRevocationVerifier::<TUser>::shared())
}

/// A second state over the same database and secret, optionally with the verifier.
fn sibling(state: &AppState, verifier: bool) -> AppState {
    let s = AppState::new(&Config::for_test(), state.repo().clone(), PubSub::new());
    if verifier { with_verifier(s) } else { s }
}

fn oauth() -> OAuth {
    OAuth::builtin()
        .require_scope("mcp:read")
        .client(CLIENT, [REDIRECT])
        .allow_refresh()
}

fn app(state: AppState, oauth: &OAuth) -> axum::Router {
    Mcp::new("revocation-token-test")
        .resource::<Memo>()
        .add_tool(who_tool())
        .oauth(oauth.clone())
        .routes("/mcp")
        .with_state(state)
}

async fn user(state: &AppState, email: &str) -> TUser {
    state
        .repo()
        .create_with::<TUser>(
            Changeset::new()
                .put(TUser::EMAIL, email)
                .put(TUser::PASSWORD_HASH, "x"),
        )
        .await
        .unwrap()
}

/// A signed session cookie as `log_in_revocable` at `version` produces.
fn cookie(user: &TUser, version: i64) -> String {
    let session = Session::empty();
    session.log_in_revocable(user.id, version);
    format!(
        "{}={}",
        cookie_name(false),
        session.sign(&Config::for_test().secret_key_base)
    )
}

async fn send(app: &axum::Router, req: Request<Body>) -> Response {
    app.clone().oneshot(req).await.unwrap()
}

async fn json_of(resp: Response) -> Value {
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// `/authorize` + `/token`: the token response body (`access_token`, `refresh_token`, ...) — or
/// the error body when the AS refuses.
async fn mint(app: &axum::Router, cookie: &str) -> Value {
    match authorize_code(app, cookie).await {
        Ok(code) => exchange(app, CLIENT, &code).await,
        Err(refused) => refused,
    }
}

fn pkce_challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(PKCE_VERIFIER.as_bytes()))
}

/// `/authorize` for the static (auto-consenting) client: the code, or why there is none.
async fn authorize_code(app: &axum::Router, cookie: &str) -> Result<String, Value> {
    let challenge = pkce_challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read mcp:write"),
    ])
    .unwrap();
    let resp = send(
        app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    code_from_redirect(&resp)
}

fn code_from_redirect(resp: &Response) -> Result<String, Value> {
    let location = resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    // A revoked/stale session is sent to log in instead of getting a code.
    let Some(code) = location.split("code=").nth(1) else {
        return Err(json!({ "error": "no_code", "location": location }));
    };
    Ok(code.split('&').next().unwrap().to_string())
}

/// `/token` with `grant_type=authorization_code`.
async fn exchange(app: &axum::Router, client_id: &str, code: &str) -> Value {
    token_form(
        app,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", PKCE_VERIFIER),
            ("client_id", client_id),
            ("redirect_uri", REDIRECT),
        ],
    )
    .await
}

async fn token_form(app: &axum::Router, fields: &[(&str, &str)]) -> Value {
    let req = Request::builder()
        .method("POST")
        .uri("/token")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(serde_urlencoded::to_string(fields).unwrap()))
        .unwrap();
    json_of(send(app, req).await).await
}

async fn refresh(app: &axum::Router, refresh_token: &str) -> Value {
    token_form(
        app,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT),
        ],
    )
    .await
}

async fn call(app: &axum::Router, tool: &str, args: Value, bearer: &str) -> Response {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": args, "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    send(
        app,
        req.body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
}

fn access(minted: &Value) -> String {
    minted["access_token"]
        .as_str()
        .unwrap_or_else(|| panic!("no access token in {minted}"))
        .to_string()
}

/// Both tool kinds work with `bearer` and answer as `owner`.
async fn assert_works(app: &axum::Router, bearer: &str, owner: &TUser) {
    let who = call(app, "who", json!({}), bearer).await;
    assert_eq!(who.status(), StatusCode::OK);
    assert_eq!(
        json_of(who).await["result"]["structuredContent"]["user"],
        json!(owner.id.to_string())
    );
    let made = call(app, "memo_create", json!({ "title": "t" }), bearer).await;
    assert_eq!(made.status(), StatusCode::OK);
    let made = json_of(made).await;
    assert_eq!(made["result"]["isError"], json!(false), "{made}");
    assert_eq!(
        made["result"]["structuredContent"]["owner_id"],
        json!(owner.id.to_string())
    );
}

/// Both tool kinds are refused with the Bearer challenge.
async fn assert_revoked(app: &axum::Router, bearer: &str) {
    for (tool, args) in [("who", json!({})), ("memo_list", json!({}))] {
        let resp = call(app, tool, args, bearer).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{tool}");
        let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
        assert!(challenge.starts_with("Bearer "), "{challenge}");
        assert!(challenge.contains("invalid_token"), "{challenge}");
    }
}

#[tokio::test]
async fn revoke_sessions_rejects_an_earlier_access_token_on_every_tool() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let tok = access(&mint(&app, &cookie(&alice, 0)).await);
    assert_works(&app, &tok, &alice).await;

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    assert_revoked(&app, &tok).await;
}

#[tokio::test]
async fn revoke_sessions_ends_the_refresh_family() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let minted = mint(&app, &cookie(&alice, 0)).await;
    let refresh_token = minted["refresh_token"].as_str().unwrap().to_string();

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    let again = refresh(&app, &refresh_token).await;
    assert_eq!(again["error"], json!("invalid_grant"), "{again}");
    assert!(again.get("access_token").is_none());
}

#[tokio::test]
async fn a_refresh_before_the_revocation_keeps_the_epoch_and_dies_with_it() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let minted = mint(&app, &cookie(&alice, 0)).await;
    let rotated = refresh(&app, minted["refresh_token"].as_str().unwrap()).await;
    // Rotation works, and the rotated access token is the same epoch...
    assert_works(&app, &access(&rotated), &alice).await;

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    // ...so it dies too, and so does the rotated refresh token.
    assert_revoked(&app, &access(&rotated)).await;
    let again = refresh(&app, rotated["refresh_token"].as_str().unwrap()).await;
    assert_eq!(again["error"], json!("invalid_grant"), "{again}");
}

#[tokio::test]
async fn another_users_tokens_are_unaffected() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let bob = user(&state, "b@x.test").await;
    let app = app(state.clone(), &oauth());
    let bob_minted = mint(&app, &cookie(&bob, 0)).await;
    let alice_tok = access(&mint(&app, &cookie(&alice, 0)).await);

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    assert_revoked(&app, &alice_tok).await;
    assert_works(&app, &access(&bob_minted), &bob).await;
    let r = refresh(&app, bob_minted["refresh_token"].as_str().unwrap()).await;
    assert_works(&app, &access(&r), &bob).await;
}

#[tokio::test]
async fn a_token_minted_after_the_revocation_works() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let old = access(&mint(&app, &cookie(&alice, 0)).await);

    let version = revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();
    // The pre-revocation cookie can no longer even authorize.
    let stale = mint(&app, &cookie(&alice, 0)).await;
    assert_eq!(stale["error"], json!("no_code"), "{stale}");
    // A fresh login (at the new version) does, and its tokens - access and refresh - work.
    let fresh = mint(&app, &cookie(&alice, version)).await;
    assert_works(&app, &access(&fresh), &alice).await;
    let r = refresh(&app, fresh["refresh_token"].as_str().unwrap()).await;
    assert_works(&app, &access(&r), &alice).await;
    assert_revoked(&app, &old).await;
}

#[tokio::test]
async fn a_failing_revocation_lookup_rejects_the_token() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let minted = mint(&app, &cookie(&alice, 0)).await;
    assert_works(&app, &access(&minted), &alice).await;

    // The lookup now errors (table gone): fail closed, not "no revocation known".
    let mut conn = state.repo().db().connection().await.unwrap();
    toasty::sql::statement("DROP TABLE tr_users".to_string())
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);

    assert_revoked(&app, &access(&minted)).await;
    let r = refresh(&app, minted["refresh_token"].as_str().unwrap()).await;
    assert_eq!(r["error"], json!("invalid_grant"), "{r}");
}

#[tokio::test]
async fn with_no_verifier_installed_nothing_changes() {
    let state = base_state().await;
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let minted = mint(&app, &cookie(&alice, 0)).await;
    assert_works(&app, &access(&minted), &alice).await;

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    // No `SessionAuthVerifier`: the app has not opted in, tokens (and refresh) live on.
    assert_works(&app, &access(&minted), &alice).await;
    let r = refresh(&app, minted["refresh_token"].as_str().unwrap()).await;
    assert_works(&app, &access(&r), &alice).await;
}

#[tokio::test]
async fn a_token_without_the_epoch_claim_is_refused_only_when_a_verifier_is_installed() {
    let plain = base_state().await;
    let alice = user(&plain, "a@x.test").await;
    let guarded = sibling(&plain, true);
    let oauth = oauth();
    let (plain_app, guarded_app) = (app(plain.clone(), &oauth), app(guarded, &oauth));

    // Minted by an app with no verifier (as every pre-upgrade token was): no `rev`.
    let legacy = mint(&plain_app, &cookie(&alice, 0)).await;
    assert_works(&plain_app, &access(&legacy), &alice).await;

    // The same token and refresh token against the same app once it installs a verifier.
    assert_revoked(&guarded_app, &access(&legacy)).await;
    let r = refresh(&guarded_app, legacy["refresh_token"].as_str().unwrap()).await;
    assert_eq!(r["error"], json!("invalid_grant"), "{r}");

    // A hand-minted claim set with no `rev` behaves the same.
    let aud = {
        let req = Request::builder()
            .uri("/.well-known/oauth-protected-resource")
            .body(Body::empty())
            .unwrap();
        json_of(send(&guarded_app, req).await).await["resource"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let hand = issue(
        &Config::for_test().secret_key_base,
        &TokenClaims {
            sub: alice.id.to_string(),
            scope: "mcp:read mcp:write".into(),
            aud,
            exp: now_secs() + 600,
            iat: now_secs(),
            auth_time: None,
            client_id: None,
            rev: None,
        },
    );
    assert_revoked(&guarded_app, &hand).await;
    assert_works(&plain_app, &hand, &alice).await;
}

#[tokio::test]
async fn a_verifier_without_an_epoch_cannot_vouch_for_tokens() {
    // A third-party verifier that implements only `verify` (the pre-upgrade trait): the new
    // methods default to "no epoch" / "not current", so MCP tokens are refused (fail closed)
    // rather than silently unchecked.
    struct Old;
    #[async_trait::async_trait]
    impl onrush_web::authz::SessionAuthVerifier for Old {
        async fn verify(&self, _: &onrush_orm::Repo, _: onrush_core::AnyId, _: &Session) -> bool {
            true
        }
    }
    let plain = base_state().await;
    let alice = user(&plain, "a@x.test").await;
    let state =
        sibling(&plain, false).manage(std::sync::Arc::new(Old) as SharedSessionAuthVerifier);
    let app = app(state, &oauth());
    // Refused already at the code exchange (the epoch is missing), never a usable token.
    let minted = mint(&app, &cookie(&alice, 0)).await;
    assert_eq!(minted["error"], json!("invalid_grant"), "{minted}");
    assert!(minted.get("access_token").is_none());
}

#[tokio::test]
async fn a_revocation_between_authorize_and_the_code_exchange_refuses_the_code() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let code = authorize_code(&app, &cookie(&alice, 0)).await.unwrap();

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    let refused = exchange(&app, CLIENT, &code).await;
    assert_eq!(refused["error"], json!("invalid_grant"), "{refused}");
    assert!(refused.get("access_token").is_none(), "{refused}");
}

/// The interactive path (a dynamically registered client approves on `/authorize/consent`)
/// stamps the epoch too: its tokens work, then die with `revoke_sessions`.
#[tokio::test]
#[allow(deprecated)] // DCR: the shortest way to a client that goes through interactive consent
async fn tokens_minted_through_the_consent_page_carry_the_epoch() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth().allow_dynamic_registration());
    let alice_cookie = cookie(&alice, 0);

    let reg = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/register")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({ "redirect_uris": [REDIRECT] })).unwrap(),
            ))
            .unwrap(),
    )
    .await;
    let client_id = json_of(reg).await["client_id"]
        .as_str()
        .unwrap()
        .to_string();
    let challenge = pkce_challenge();
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read mcp:write"),
    ])
    .unwrap();
    let page = send(
        &app,
        Request::builder()
            .uri(format!("/authorize?{query}"))
            .header(header::COOKIE, &alice_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status(), StatusCode::OK, "an interactive consent page");
    let html = String::from_utf8(
        to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let marker = "name=\"csrf\" value=\"";
    let start = html.find(marker).expect("a csrf field") + marker.len();
    let csrf = &html[start..start + html[start..].find('"').unwrap()];

    let form = serde_urlencoded::to_string([
        ("client_id", client_id.as_str()),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "mcp:read mcp:write"),
        ("csrf", csrf),
        ("decision", "approve"),
    ])
    .unwrap();
    let approved = send(
        &app,
        Request::builder()
            .method("POST")
            .uri("/authorize/consent")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, &alice_cookie)
            .body(Body::from(form))
            .unwrap(),
    )
    .await;
    let code = code_from_redirect(&approved).unwrap();
    let minted = exchange(&app, &client_id, &code).await;
    assert_works(&app, &access(&minted), &alice).await;

    revoke_sessions::<TUser>(state.repo(), alice.id)
        .await
        .unwrap();

    assert_revoked(&app, &access(&minted)).await;
}

/// A token carries an identity and never a role: the roles are read again for each call
/// (ADR 0009), so a role change applies to a token that was minted before it.
#[tokio::test]
async fn a_token_user_holds_the_roles_of_the_database_at_each_call() {
    let state = with_verifier(base_state().await);
    let alice = user(&state, "a@x.test").await;
    let app = app(state.clone(), &oauth());
    let tok = access(&mint(&app, &cookie(&alice, 0)).await);
    let manager = |app: &axum::Router, tok: &str| {
        let (app, tok) = (app.clone(), tok.to_string());
        async move {
            let who = json_of(call(&app, "who", json!({}), &tok).await).await;
            who["result"]["structuredContent"]["manager"].clone()
        }
    };
    assert_eq!(manager(&app, &tok).await, json!(false));
    state
        .repo()
        .update_with::<TUser>(alice.id, Changeset::new().put(TUser::ROLE, "manager"))
        .await
        .unwrap();
    assert_eq!(manager(&app, &tok).await, json!(true));
    state
        .repo()
        .update_with::<TUser>(alice.id, Changeset::new().put(TUser::ROLE, ""))
        .await
        .unwrap();
    assert_eq!(manager(&app, &tok).await, json!(false));
}
