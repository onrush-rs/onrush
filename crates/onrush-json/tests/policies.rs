//! Declared policies through the JSON API: the data layer decides (a read policy scopes, a hidden
//! row is a 404, a readable row the write rule refuses is a 403), so a resource that declares
//! `#[policy]` fns needs no edge `Policy`; an installed edge `Policy` is still a coarse gate
//! checked *before* the data layer, never replaced by it.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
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

/// Refuses everything: a coarse edge gate in front of the data layer.
struct Closed;

#[async_trait::async_trait]
impl Policy for Closed {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        Err(onrush_core::Error::forbidden("closed for maintenance"))
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Article>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState, closed: bool) -> axum::Router {
    let router = JsonApi::new()
        .resource::<Article>("/api/articles")
        .into_router();
    let router = if closed {
        router.layer(axum::Extension(shared(Closed)))
    } else {
        router
    };
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state)
}

fn auth(user_id: i64) -> (String, String) {
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, user_id.to_string());
    let token = s.csrf_token();
    (
        format!(
            "{}={}",
            onrush_web::session::cookie_name(false),
            s.sign(&Config::for_test().secret_key_base)
        ),
        token,
    )
}

async fn send(
    app: &axum::Router,
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("cookie", &who.0).header("X-CSRF-Token", &who.1);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed(state: &AppState, owner: i64, title: &str, published: bool) -> String {
    let a = state
        .repo()
        .create_with::<Article>(
            Changeset::new()
                .put(Article::TITLE, title)
                .put(Article::PUBLISHED, published)
                .put(Article::OWNER_ID, owner),
        )
        .await
        .unwrap();
    a.id.to_string()
}

#[tokio::test]
async fn the_policy_decides_with_no_edge_policy_installed() {
    let st = state().await;
    let draft = seed(&st, 1, "draft", false).await;
    let public = seed(&st, 1, "public", true).await;
    let app = app(st, false);
    let (alice, bob) = (auth(1), auth(2));

    // lists: the read policy scopes, anonymous included
    for (who, want) in [(Some(&alice), 2), (Some(&bob), 1), (None, 1)] {
        let (status, body) = send(&app, who, "GET", "/api/articles", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"].as_array().unwrap().len(), want, "{body}");
        assert_eq!(body["meta"]["total"], want, "{body}");
    }
    // a hidden row is a 404 on every verb
    for method in ["GET", "DELETE"] {
        let (status, _) = send(
            &app,
            Some(&bob),
            method,
            &format!("/api/articles/{draft}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
    let (status, _) = send(
        &app,
        Some(&bob),
        "PATCH",
        &format!("/api/articles/{draft}"),
        Some(json!({"title": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // a readable row the (default owner) write rule refuses is a 403
    let (status, _) = send(
        &app,
        Some(&bob),
        "PATCH",
        &format!("/api/articles/{public}"),
        Some(json!({"title": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        None,
        "DELETE",
        &format!("/api/articles/{public}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // the owner may
    let (status, _) = send(
        &app,
        Some(&alice),
        "PATCH",
        &format!("/api/articles/{draft}"),
        Some(json!({"title": "edited"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn an_installed_edge_policy_is_checked_before_the_data_layer() {
    let st = state().await;
    let public = seed(&st, 1, "public", true).await;
    let app = app(st, true);
    let alice = auth(1);
    // the owner of a published, readable row is still refused at the edge
    for (method, uri) in [
        ("GET", "/api/articles".to_string()),
        ("GET", format!("/api/articles/{public}")),
        ("DELETE", format!("/api/articles/{public}")),
    ] {
        let (status, body) = send(&app, Some(&alice), method, &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
    }
    let (status, _) = send(
        &app,
        Some(&alice),
        "POST",
        "/api/articles",
        Some(json!({"title": "new"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A create policy over JSON: checked on the inserted row, which is rolled back on a miss.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_pol_bids"]
struct Bid {
    #[key]
    #[auto]
    id: Uuid,
    amount: i64,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Bid {
    #[policy(create)]
    fn capped(_actor: &Actor) -> Filter<Bid> {
        Bid::AMOUNT.le(100)
    }
}

#[tokio::test]
async fn a_create_policy_decides_a_json_create_and_rolls_back_a_miss() {
    let repo = Repo::builder()
        .register::<Bid>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let st = AppState::new(&Config::for_test(), repo, PubSub::new());
    let app = JsonApi::new()
        .resource::<Bid>("/api/bids")
        .into_router()
        .layer(axum::middleware::from_fn_with_state(
            st.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(st.clone());
    let me = auth(1);
    let (s, _) = send(
        &app,
        Some(&me),
        "POST",
        "/api/bids",
        Some(json!({"amount": 500})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(st.repo().count::<Bid>().await.unwrap(), 0, "rolled back");
    let (s, _) = send(
        &app,
        Some(&me),
        "POST",
        "/api/bids",
        Some(json!({"amount": 50})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = send(&app, None, "POST", "/api/bids", Some(json!({"amount": 50}))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(st.repo().count::<Bid>().await.unwrap(), 1);
}
