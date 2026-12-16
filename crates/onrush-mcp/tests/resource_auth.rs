//! `Mcp::resource::<R>()` rides the same builder as `.oauth(..)`, so a resource mounted there is
//! served to *authenticated* MCP clients: the bearer token's user is the actor the data layer
//! scopes by. (The retired `onrush-ai::McpServer` had no auth hook, so every real client was
//! anonymous.)

use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use onrush_core::Config;
use onrush_mcp::auth::token::{TokenClaims, issue, now_secs};
use onrush_mcp::{Mcp, OAuth};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Actor-aware: rows belong to `owner_id`, which the server stamps from the caller.
#[derive(Clone, toasty::Model, Resource)]
#[table = "edges_auth_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

async fn state() -> AppState {
    onrush_test::app_state().register::<Memo>().build().await
}

fn oauth_app(state: AppState) -> axum::Router {
    Mcp::new("auth-test")
        .resource::<Memo>()
        .oauth(OAuth::builtin().require_scope("mcp:read"))
        .routes("/mcp")
        .with_state(state)
}

/// No `.oauth(..)`, no session: every caller is anonymous.
fn open_app(state: AppState) -> axum::Router {
    Mcp::new("auth-test")
        .resource::<Memo>()
        .routes("/mcp")
        .with_state(state)
}

async fn post(app: &axum::Router, body: Value, bearer: Option<&str>) -> axum::response::Response {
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

async fn rpc(app: &axum::Router, name: &str, args: Value, bearer: Option<&str>) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": args, "_meta": onrush_mcp::request_meta() } });
    let resp = post(app, body, bearer).await;
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn audience(app: &axum::Router) -> String {
    let req = Request::builder()
        .uri("/.well-known/oauth-protected-resource")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let meta: Value = serde_json::from_slice(&bytes).unwrap();
    meta["resource"].as_str().unwrap().to_string()
}

fn token_for(user: &str, aud: &str) -> String {
    issue(
        &Config::for_test().secret_key_base,
        &TokenClaims {
            sub: user.into(),
            scope: "mcp:read mcp:write".into(),
            aud: aud.into(),
            exp: now_secs() + 600,
            iat: now_secs(),
            auth_time: None,
            client_id: None,
            rev: None,
        },
    )
}

fn titles(resp: &Value) -> Vec<String> {
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    resp["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {resp}"))
        .iter()
        .map(|m| m["title"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn an_authenticated_client_acts_as_its_user_on_an_actor_aware_resource() {
    let app = oauth_app(state().await);
    let aud = audience(&app).await;
    let alice = token_for("1", &aud);
    let bob = token_for("2", &aud);

    // create stamps the owner from the token, not from the arguments
    let created = rpc(
        &app,
        "memo_create",
        json!({ "title": "alice's" }),
        Some(&alice),
    )
    .await;
    assert_eq!(created["result"]["isError"], json!(false), "{created}");
    assert_eq!(created["result"]["structuredContent"]["owner_id"], json!(1));
    rpc(&app, "memo_create", json!({ "title": "bob's" }), Some(&bob)).await;

    // each sees only their own rows
    let a = rpc(&app, "memo_list", json!({}), Some(&alice)).await;
    assert_eq!(titles(&a), vec!["alice's"]);
    let b = rpc(&app, "memo_list", json!({}), Some(&bob)).await;
    assert_eq!(titles(&b), vec!["bob's"]);

    // and a foreign record is hidden, not readable by id
    let id = created["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap();
    let shown = rpc(&app, "memo_show", json!({ "id": id }), Some(&bob)).await;
    assert_eq!(shown["result"]["isError"], json!(true), "{shown}");
}

#[tokio::test]
async fn anonymous_stays_anonymous() {
    // OAuth-protected: no token is refused before any tool runs.
    let app = oauth_app(state().await);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "memo_list", "arguments": {}, "_meta": onrush_mcp::request_meta() } });
    assert_eq!(post(&app, body, None).await.status(), 401);

    // No auth configured: the caller is anonymous, and an actor-aware resource refuses to
    // create (it has no owner to stamp) or list for it.
    let open = open_app(state().await);
    let created = rpc(&open, "memo_create", json!({ "title": "x" }), None).await;
    assert_eq!(created["result"]["isError"], json!(true), "{created}");
    let listed = rpc(&open, "memo_list", json!({}), None).await;
    assert_eq!(listed["result"]["isError"], json!(true), "{listed}");
}

/// Rejects every session, as `onrush_auth::SessionRevocationVerifier` does after `revoke_sessions`.
struct RevokeAll;

#[async_trait::async_trait]
impl onrush_web::authz::SessionAuthVerifier for RevokeAll {
    async fn verify(
        &self,
        _repo: &onrush_orm::Repo,
        _user_id: onrush_core::AnyId,
        _session: &onrush_web::Session,
    ) -> bool {
        false
    }
}

/// Session revocation reaches a built-in access token: with a revocation verifier installed, a
/// token the verifier cannot vouch for (here: one carrying no revocation epoch, and a verifier
/// that rejects everything) is refused with the Bearer challenge before any tool - generated or
/// hand-written - runs. The end-to-end behaviour against onrush-auth's real verifier lives in
/// `tests/token_revocation.rs`.
#[tokio::test]
async fn session_revocation_reaches_an_access_token() {
    let state = state()
        .await
        .manage(std::sync::Arc::new(RevokeAll) as onrush_web::authz::SharedSessionAuthVerifier);
    let app = oauth_app(state);
    let aud = audience(&app).await;
    let alice = token_for("1", &aud);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "memo_create", "arguments": { "title": "x" },
                    "_meta": onrush_mcp::request_meta() } });
    let resp = post(&app, body, Some(&alice)).await;
    assert_eq!(resp.status(), 401);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.contains("invalid_token"), "{challenge}");
}
