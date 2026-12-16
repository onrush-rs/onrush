//! Declared policies through the MCP CRUD bridge: a resource with `#[policy]` fns needs no edge
//! `Policy` (the data layer scopes and refuses), and an installed edge `Policy` is a coarse
//! gate checked before it.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Filter, Resource, actions, toasty};
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Article {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Article> {
        Filter::owned_by(actor).or(Article::PUBLISHED.eq(true))
    }
}

struct Closed;

#[async_trait::async_trait]
impl Policy for Closed {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<onrush_core::AnyId>,
    ) -> onrush_core::Result<()> {
        Err(onrush_core::Error::forbidden("closed"))
    }
}

async fn state() -> AppState {
    onrush_test::app_state().register::<Article>().build().await
}

fn app(state: AppState, closed: bool) -> Router {
    let router = Mcp::new("policies").resource::<Article>().routes("/mcp");
    let router = if closed {
        router.layer(Extension(shared(Closed)))
    } else {
        router
    };
    router.with_state(state)
}

async fn rpc(app: &Router, name: &str, args: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": args, "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap()
}

#[tokio::test]
async fn the_read_policy_scopes_an_anonymous_caller_with_no_edge_policy() {
    let st = state().await;
    for (title, published) in [("draft", false), ("public", true)] {
        st.repo()
            .create_with::<Article>(
                Changeset::new()
                    .put(Article::TITLE, title)
                    .put(Article::PUBLISHED, published)
                    .put(Article::OWNER_ID, 1_i64),
            )
            .await
            .unwrap();
    }
    let app = app(st.clone(), false);
    let listed = rpc(&app, "article_list", json!({})).await;
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    let items = listed["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1, "{listed}");
    assert_eq!(items[0]["title"], "public");

    // the published row is readable but the (owner default) write rule refuses an anonymous caller
    let id = items[0]["id"].as_str().unwrap().to_string();
    let shown = rpc(&app, "article_show", json!({ "id": id })).await;
    assert_eq!(shown["result"]["isError"], false, "{shown}");
    let updated = rpc(&app, "article_update", json!({ "id": id, "title": "x" })).await;
    assert_eq!(updated["result"]["isError"], true, "{updated}");
    let all = st.repo().list::<Article>().await.unwrap();
    assert!(all.iter().all(|a| a.title != "x"));
    // a hidden draft is not found
    let draft = all
        .iter()
        .find(|a| a.title == "draft")
        .unwrap()
        .id
        .to_string();
    let hidden = rpc(&app, "article_show", json!({ "id": draft })).await;
    assert_eq!(hidden["result"]["isError"], true, "{hidden}");
}

#[tokio::test]
async fn an_installed_edge_policy_is_checked_first() {
    let app = app(state().await, true);
    let listed = rpc(&app, "article_list", json!({})).await;
    assert_eq!(listed["result"]["isError"], true, "{listed}");
}
