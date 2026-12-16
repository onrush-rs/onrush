//! Per-tool scope classes: a token needs `mcp:write` (or the app's own write scope) to see and
//! call a write tool. `OAuth::require_scope("mcp:read")` alone used to let a read-only token
//! create, update and destroy rows and run every action (the generated tools had no class).

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush_core::Config;
use onrush_mcp::auth::token::{TokenClaims, issue, now_secs};
use onrush_mcp::{Mcp, OAuth, ToolScope, mcp_tool};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Resource, Result, actions, toasty};
use onrush_web::AppState;
use onrush_web::session::{COOKIE_NAME, Session, USER_ID_KEY};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_scope_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Memo {
    /// Publish a memo.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "published"))
    }

    /// Start a draft memo.
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::TITLE, "draft"))
    }
}

/// Reads only; declared.
#[mcp_tool(read)]
async fn peek() -> Result<String> {
    Ok("peek".into())
}

/// Writes; declared.
#[mcp_tool(write)]
async fn poke() -> Result<String> {
    Ok("poke".into())
}

/// Needs its own scope.
#[mcp_tool(scope = "memos:admin")]
async fn sweep() -> Result<String> {
    Ok("sweep".into())
}

/// Declares nothing: a write, the secure default.
#[mcp_tool]
async fn plain() -> Result<String> {
    Ok("plain".into())
}

async fn state() -> AppState {
    onrush_test::app_state().register::<Memo>().build().await
}

fn mcp() -> Mcp {
    Mcp::new("scopes")
        .resource::<Memo>()
        .tool(peek)
        .tool(poke)
        .tool(sweep)
        .tool(plain)
}

fn app(mcp: Mcp, state: AppState) -> axum::Router {
    mcp.oauth(OAuth::builtin().require_scope("mcp:read"))
        .routes("/mcp")
        .with_state(state)
}

async fn send(app: &axum::Router, req: Request<Body>) -> Response {
    app.clone().oneshot(req).await.unwrap()
}

async fn json_body(resp: Response) -> Value {
    serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap()
}

async fn audience(app: &axum::Router) -> String {
    let req = Request::builder()
        .uri("/.well-known/oauth-protected-resource")
        .body(Body::empty())
        .unwrap();
    json_body(send(app, req).await).await["resource"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn token(app: &axum::Router, scope: &str) -> String {
    let aud = audience(app).await;
    issue(
        &Config::for_test().secret_key_base,
        &TokenClaims {
            sub: "42".into(),
            scope: scope.into(),
            aud,
            exp: now_secs() + 600,
            iat: now_secs(),
            auth_time: None,
            client_id: None,
            rev: None,
        },
    )
}

/// One JSON-RPC request; returns the whole response body.
async fn rpc(
    app: &axum::Router,
    bearer: Option<&str>,
    cookie: Option<&str>,
    method: &str,
    mut params: Value,
) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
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
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    let resp = send(
        app,
        req.body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    json_body(resp).await
}

async fn call(app: &axum::Router, bearer: &str, name: &str, args: Value) -> Value {
    rpc(
        app,
        Some(bearer),
        None,
        "tools/call",
        json!({ "name": name, "arguments": args }),
    )
    .await["result"]
        .clone()
}

async fn names(app: &axum::Router, bearer: &str) -> Vec<String> {
    let out = rpc(app, Some(bearer), None, "tools/list", json!({})).await;
    out["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn refused(result: &Value, scope: &str) {
    assert_eq!(result["isError"], true, "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("missing the scope") && text.contains(scope),
        "{text}"
    );
}

const WRITE_TOOLS: [&str; 6] = [
    "memo_create",
    "memo_update",
    "memo_destroy",
    "memo_publish",
    "memo_publish_many",
    "memo_draft",
];

async fn a_memo(state: &AppState) -> Uuid {
    state
        .repo()
        .create_with::<Memo>(
            Changeset::new()
                .put(Memo::TITLE, "t")
                .put(Memo::OWNER_ID, 42),
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn a_read_token_cannot_call_any_write_tool_and_does_not_see_them() {
    let st = state().await;
    let id = a_memo(&st).await;
    let app = app(mcp(), st.clone());
    let read = token(&app, "mcp:read").await;

    let listed = names(&app, &read).await;
    for hidden in WRITE_TOOLS.iter().chain(&["poke", "sweep", "plain"]) {
        assert!(
            !listed.iter().any(|n| n == hidden),
            "{hidden} listed: {listed:?}"
        );
    }
    for shown in ["memo_list", "memo_show", "peek"] {
        assert!(
            listed.iter().any(|n| n == shown),
            "{shown} missing: {listed:?}"
        );
    }

    let ids = json!({ "ids": [id.to_string()] });
    let id_arg = json!({ "id": id.to_string() });
    for (tool, args) in [
        ("memo_create", json!({ "title": "x" })),
        ("memo_update", json!({ "id": id.to_string(), "title": "y" })),
        ("memo_destroy", id_arg.clone()),
        ("memo_publish", id_arg),
        ("memo_publish_many", ids),
        ("memo_draft", json!({})),
    ] {
        refused(&call(&app, &read, tool, args).await, "mcp:write");
    }
    refused(&call(&app, &read, "poke", json!({})).await, "mcp:write");
    refused(&call(&app, &read, "sweep", json!({})).await, "memos:admin");
    // A tool that declares no class is a write.
    refused(&call(&app, &read, "plain", json!({})).await, "mcp:write");

    // Nothing changed: the one memo is untouched and no draft exists.
    let all = st.repo().list::<Memo>().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].title, "t");
    assert_eq!(all[0].status, "");

    // Reads still work.
    assert_eq!(
        call(&app, &read, "memo_list", json!({})).await["isError"],
        false
    );
    assert_eq!(call(&app, &read, "peek", json!({})).await["isError"], false);
}

#[tokio::test]
async fn a_write_token_sees_and_runs_every_tool() {
    let st = state().await;
    let id = a_memo(&st).await;
    let app = app(mcp(), st.clone());
    let both = token(&app, "mcp:read mcp:write memos:admin").await;

    let listed = names(&app, &both).await;
    for shown in WRITE_TOOLS
        .iter()
        .chain(&["poke", "sweep", "peek", "plain"])
    {
        assert!(listed.iter().any(|n| n == shown), "{shown} missing");
    }
    let created = call(&app, &both, "memo_create", json!({ "title": "x" })).await;
    assert_eq!(created["isError"], false, "{created}");
    let published = call(&app, &both, "memo_publish", json!({ "id": id.to_string() })).await;
    assert_eq!(
        published["structuredContent"]["status"], "published",
        "{published}"
    );
    let many = call(
        &app,
        &both,
        "memo_publish_many",
        json!({ "ids": [id.to_string()] }),
    )
    .await;
    assert_eq!(many["isError"], false, "{many}");
    assert_eq!(
        call(&app, &both, "memo_draft", json!({})).await["isError"],
        false
    );
    assert_eq!(call(&app, &both, "poke", json!({})).await["isError"], false);
    assert_eq!(
        call(&app, &both, "sweep", json!({})).await["isError"],
        false
    );
    let gone = call(&app, &both, "memo_destroy", json!({ "id": id.to_string() })).await;
    assert_eq!(gone["isError"], false, "{gone}");
}

#[tokio::test]
async fn a_session_caller_without_oauth_is_unaffected() {
    let st = state().await;
    let app = mcp().routes("/mcp").with_state(st);
    let session = Session::empty();
    session.put(USER_ID_KEY, "42".to_string());
    let cookie = format!(
        "{COOKIE_NAME}={}",
        session.sign(&Config::for_test().secret_key_base)
    );
    let out = rpc(
        &app,
        None,
        Some(&cookie),
        "tools/call",
        json!({ "name": "memo_create", "arguments": { "title": "x" } }),
    )
    .await;
    assert_eq!(out["result"]["isError"], false, "{out}");
    let list = rpc(&app, None, Some(&cookie), "tools/list", json!({})).await;
    assert!(
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "memo_destroy")
    );
    // The listing is the same for everyone here, so it stays cacheable.
    assert_eq!(list["result"]["cacheScope"], "public");
}

#[tokio::test]
async fn a_token_listing_is_private() {
    let app = app(mcp(), state().await);
    let read = token(&app, "mcp:read").await;
    let out = rpc(&app, Some(&read), None, "tools/list", json!({})).await;
    assert_eq!(out["result"]["cacheScope"], "private");
}

#[tokio::test]
async fn any_scope_may_write_restores_the_old_behaviour() {
    let st = state().await;
    let app = app(mcp().any_scope_may_write(), st);
    let read = token(&app, "mcp:read").await;
    assert!(names(&app, &read).await.iter().any(|n| n == "memo_create"));
    let out = call(&app, &read, "memo_create", json!({ "title": "x" })).await;
    assert_eq!(out["isError"], false, "{out}");
    // A tool that names its own scope is still checked.
    refused(&call(&app, &read, "sweep", json!({})).await, "memos:admin");
    // No `mcp:write` is advertised when nothing asks for it.
    let meta = discovery(&app).await;
    assert!(
        !meta["scopes_supported"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "mcp:write")
    );
}

#[tokio::test]
async fn custom_read_and_write_scopes_replace_the_defaults() {
    let app = app(
        mcp().read_scope("memos:read").write_scope("memos:write"),
        state().await,
    );
    let write_only = token(&app, "mcp:read memos:write").await;
    let listed = names(&app, &write_only).await;
    assert!(listed.iter().any(|n| n == "memo_create"));
    assert!(
        !listed.iter().any(|n| n == "memo_list"),
        "read scope missing: {listed:?}"
    );
    refused(
        &call(&app, &write_only, "memo_list", json!({})).await,
        "memos:read",
    );
    let default_write = token(&app, "mcp:read memos:read mcp:write").await;
    refused(
        &call(&app, &default_write, "memo_create", json!({ "title": "x" })).await,
        "memos:write",
    );
}

async fn discovery(app: &axum::Router) -> Value {
    let req = Request::builder()
        .uri("/.well-known/oauth-protected-resource")
        .body(Body::empty())
        .unwrap();
    json_body(send(app, req).await).await
}

#[tokio::test]
async fn discovery_advertises_the_class_scopes() {
    let app = app(mcp().read_scope("memos:read"), state().await);
    let scopes = discovery(&app).await["scopes_supported"].clone();
    for s in ["mcp:read", "mcp:write", "memos:read", "memos:admin"] {
        assert!(
            scopes.as_array().unwrap().iter().any(|v| v == s),
            "{s} missing: {scopes}"
        );
    }
}

#[test]
fn the_macro_sets_the_declared_class() {
    assert_eq!(peek().scope, ToolScope::Read);
    assert_eq!(poke().scope, ToolScope::Write);
    assert_eq!(sweep().scope, ToolScope::Named("memos:admin".into()));
    assert_eq!(plain().scope, ToolScope::Write);
}

#[test]
fn a_hand_built_tool_is_a_write_by_default() {
    let tool = onrush_mcp::ToolDef::from_handler(
        "raw",
        "Raw.",
        json!({ "type": "object" }),
        |_ctx, _args| async {
            Ok::<_, onrush_mcp::RpcError>(onrush_mcp::protocol::ToolResult::error("unused"))
        },
    );
    assert_eq!(tool.scope, ToolScope::Write);
}

#[test]
#[should_panic(expected = "is not one OAuth scope")]
fn a_write_scope_with_a_space_is_refused() {
    let _ = Mcp::new("x").write_scope("mcp:write admin");
}

#[test]
#[should_panic(expected = "is not one OAuth scope")]
fn an_empty_read_scope_is_refused() {
    let _ = Mcp::new("x").read_scope("");
}

#[test]
#[should_panic(expected = "is not one OAuth scope")]
fn a_named_tool_scope_with_a_space_is_refused() {
    let _ = Mcp::new("x").add_tool(plain().with_scope(ToolScope::Named("a b".into())));
}

/// A cookie never stands in for a token on an OAuth endpoint, so it cannot dodge the class
/// check: no bearer, or a bad one, is a 401 before any tool runs; a read token beside a cookie
/// is still refused a write.
#[tokio::test]
async fn a_cookie_does_not_bypass_the_scope_of_a_token() {
    let st = state().await;
    let app = app(mcp(), st.clone());
    let session = Session::empty();
    session.put(USER_ID_KEY, "42".to_string());
    let cookie = format!(
        "{COOKIE_NAME}={}",
        session.sign(&Config::for_test().secret_key_base)
    );
    for bearer in [None, Some("not-a-token")] {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "memo_create", "arguments": { "title": "x" },
                        "_meta": onrush_mcp::request_meta() } });
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header(header::COOKIE, &cookie);
        for (name, value) in onrush_mcp::standard_headers(&body) {
            req = req.header(name, value);
        }
        if let Some(t) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = send(&app, req.body(Body::from(body.to_string())).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "bearer {bearer:?}");
    }
    let read = token(&app, "mcp:read").await;
    let out = rpc(
        &app,
        Some(&read),
        Some(&cookie),
        "tools/call",
        json!({ "name": "memo_create", "arguments": { "title": "x" } }),
    )
    .await;
    refused(&out["result"], "mcp:write");
    assert!(st.repo().list::<Memo>().await.unwrap().is_empty());
}

/// Scopes match whole tokens: `mcp:writer`, `mcp:write-ish` or a prefix never stand in for
/// `mcp:write`.
#[tokio::test]
async fn a_scope_matches_only_the_whole_name() {
    let app = app(mcp(), state().await);
    for near in [
        "mcp:read mcp:writer",
        "mcp:read mcp:wr",
        "mcp:read MCP:WRITE",
    ] {
        let t = token(&app, near).await;
        refused(
            &call(&app, &t, "memo_create", json!({ "title": "x" })).await,
            "mcp:write",
        );
    }
}

/// The legacy protocol era goes through the same `tools/call` and `tools/list`.
#[tokio::test]
async fn a_legacy_request_is_checked_too() {
    let app = app(mcp(), state().await);
    let read = token(&app, "mcp:read").await;
    let post = |method: &str, params: Value| {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2025-11-25")
            .header(header::AUTHORIZATION, format!("Bearer {read}"))
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let out = json_body(
        send(
            &app,
            post(
                "tools/call",
                json!({ "name": "memo_create", "arguments": { "title": "x" } }),
            ),
        )
        .await,
    )
    .await;
    refused(&out["result"], "mcp:write");
    let list = json_body(send(&app, post("tools/list", json!({}))).await).await;
    let tools = list["result"]["tools"].as_array().expect("legacy list");
    assert!(!tools.iter().any(|t| t["name"] == "memo_create"));
    assert!(tools.iter().any(|t| t["name"] == "memo_list"));
}

// --- the built-in authorization server grants what the client asks for -----------------------

const CLIENT: &str = "scope-client";
const REDIRECT: &str = "https://app.example/callback";
const VERIFIER: &str = "onrush-test-pkce-verifier-0123456789-abcdefghij";

fn flow_app(state: AppState) -> axum::Router {
    mcp()
        .oauth(
            OAuth::builtin()
                .require_scope("mcp:read")
                .client(CLIENT, [REDIRECT]),
        )
        .routes("/mcp")
        .with_state(state)
}

/// Run authorize + token as user 42, asking for `scope`; returns the access token.
async fn flow_token(app: &axum::Router, scope: &str) -> String {
    let session = Session::empty();
    session.put(USER_ID_KEY, "42".to_string());
    let cookie = format!(
        "{COOKIE_NAME}={}",
        session.sign(&Config::for_test().secret_key_base)
    );
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()));
    let query = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", CLIENT),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", scope),
        ("state", "s"),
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
    let location = resp
        .headers()
        .get(header::LOCATION)
        .expect("redirect")
        .to_str()
        .unwrap()
        .to_string();
    let q = location.split_once('?').unwrap().1;
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(q).unwrap();
    let code = pairs
        .into_iter()
        .find(|(k, _)| k == "code")
        .expect("code")
        .1;
    let form = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", REDIRECT),
        ("client_id", CLIENT),
        ("code_verifier", VERIFIER),
    ])
    .unwrap();
    let resp = send(
        app,
        Request::builder()
            .method("POST")
            .uri("/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap(),
    )
    .await;
    json_body(resp).await["access_token"]
        .as_str()
        .expect("access_token")
        .to_string()
}

/// The repro of the dogfooding report: a token granted only `mcp:read` through the real flow
/// opens an order (here: creates a memo). It must be refused now.
#[tokio::test]
async fn a_read_scoped_token_from_the_built_in_as_cannot_write() {
    let st = state().await;
    let app = flow_app(st.clone());
    let read = flow_token(&app, "mcp:read").await;
    refused(
        &call(&app, &read, "memo_create", json!({ "title": "x" })).await,
        "mcp:write",
    );
    assert!(st.repo().list::<Memo>().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_built_in_as_grants_mcp_write_when_requested() {
    let st = state().await;
    let app = flow_app(st.clone());
    let write = flow_token(&app, "mcp:read mcp:write").await;
    let out = call(&app, &write, "memo_create", json!({ "title": "x" })).await;
    assert_eq!(out["isError"], false, "{out}");
    assert_eq!(st.repo().list::<Memo>().await.unwrap().len(), 1);
}

/// ADR 0023: the edge policy sees the scopes of the token that made the call.
struct SeeScopes(std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>);

#[async_trait::async_trait]
impl onrush_web::authz::Policy for SeeScopes {
    async fn authorize(
        &self,
        ctx: &onrush_web::authz::AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: onrush_core::Action,
        _id: Option<onrush_core::AnyId>,
    ) -> onrush_core::Result<()> {
        assert_eq!(
            ctx.has_scope("mcp:read"),
            ctx.scopes.iter().any(|s| s == "mcp:read")
        );
        self.0.lock().unwrap().push(ctx.scopes.to_vec());
        Ok(())
    }
}

#[tokio::test]
async fn the_edge_policy_sees_the_scopes_of_the_token() {
    let st = state().await;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = mcp()
        .oauth(OAuth::builtin().require_scope("mcp:read"))
        .routes("/mcp")
        .layer(axum::Extension(onrush_web::authz::shared(SeeScopes(
            seen.clone(),
        ))))
        .with_state(st);
    let read = token(&app, "mcp:read").await;
    // `Memo` is actor-aware: an installed policy is still asked, before the data layer.
    let _ = call(&app, &read, "memo_list", json!({})).await;
    let seen = seen.lock().unwrap();
    assert_eq!(*seen, vec![vec!["mcp:read".to_string()]], "{seen:?}");
}
