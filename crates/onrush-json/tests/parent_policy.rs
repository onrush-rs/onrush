//! A parent-aware `#[policy]` on the nested JSON mount: no payment on a closed order, with the
//! reason in the body (ADR 0046).

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct JpOrder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    payments: onrush_orm::HasMany<JpPayment>,
}

#[derive(Clone, toasty::Model, Resource)]
struct JpPayment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    amount: i64,
    #[rush(parent)]
    #[index]
    jp_order_id: Uuid,
    #[belongs_to(key = jp_order_id, references = id)]
    jp_order: onrush_orm::BelongsTo<JpOrder>,
}

#[actions]
impl JpPayment {
    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<JpPayment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _p: &JpPayment, order: &JpOrder) -> Access {
        Access::require(order.status != "closed", "The order is closed.")
    }

    #[policy(update)]
    fn edit(_actor: &Actor, _p: &JpPayment, order: &JpOrder) -> Access {
        Access::require(order.status != "closed", "The order is closed.")
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _p: &JpPayment, order: &JpOrder) -> Access {
        Access::require(order.status != "closed", "The order is closed.")
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<JpOrder>()
        .register::<JpPayment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> axum::Router {
    JsonApi::new()
        .resource::<JpPayment>("/api/orders/{jp_order_id}/payments")
        .into_router()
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
    who: &(String, String),
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", &who.0)
        .header("X-CSRF-Token", &who.1);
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

#[tokio::test]
async fn the_nested_json_mount_refuses_a_write_on_a_closed_order() {
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let order = state
        .repo()
        .create_with::<JpOrder>(
            Changeset::new()
                .put(JpOrder::STATUS, "open")
                .put(JpOrder::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let base = format!("/api/orders/{}/payments", order.id);

    let (status, created) = send(&app, &me, "POST", &base, Some(json!({ "amount": 5 }))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    state
        .repo()
        .update_with::<JpOrder>(order.id, Changeset::new().put(JpOrder::STATUS, "closed"))
        .await
        .unwrap();

    let (status, body) = send(&app, &me, "POST", &base, Some(json!({ "amount": 6 }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "The order is closed.");
    let (status, _) = send(
        &app,
        &me,
        "PATCH",
        &format!("{base}/{id}"),
        Some(json!({ "amount": 9 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, &me, "DELETE", &format!("{base}/{id}"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let rows = state.repo().list::<JpPayment>().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].amount, 5);
}
