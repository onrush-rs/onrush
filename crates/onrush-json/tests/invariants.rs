//! An `#[invariant]` on the nested JSON mount: no payment on a closed order, with the reason in
//! the `_base` error of a `422`, for the actor and for a trusted write (ADR 0053).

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
struct InvOrder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    payments: onrush_orm::HasMany<InvPayment>,
}

#[derive(Clone, toasty::Model, Resource)]
struct InvPayment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    amount: i64,
    #[rush(parent)]
    #[index]
    inv_order_id: Uuid,
    #[belongs_to(key = inv_order_id, references = id)]
    inv_order: onrush_orm::BelongsTo<InvOrder>,
}

#[actions]
impl InvPayment {
    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<InvPayment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _p: &InvPayment) -> Access {
        Access::allow()
    }

    #[policy(update)]
    fn edit(_actor: &Actor, _p: &InvPayment) -> Access {
        Access::allow()
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _p: &InvPayment) -> Access {
        Access::allow()
    }

    #[invariant(create, update, destroy)]
    fn while_open(_p: &InvPayment, order: &InvOrder) -> onrush_orm::Result<()> {
        if order.status == "closed" {
            Err(onrush_orm::Error::invalid("The order is closed."))
        } else {
            Ok(())
        }
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<InvOrder>()
        .register::<InvPayment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> axum::Router {
    JsonApi::new()
        .resource::<InvPayment>("/api/orders/{inv_order_id}/payments")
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
        .create_with::<InvOrder>(
            Changeset::new()
                .put(InvOrder::STATUS, "open")
                .put(InvOrder::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let base = format!("/api/orders/{}/payments", order.id);

    let (status, created) = send(&app, &me, "POST", &base, Some(json!({ "amount": 5 }))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_string();

    state
        .repo()
        .update_with::<InvOrder>(order.id, Changeset::new().put(InvOrder::STATUS, "closed"))
        .await
        .unwrap();

    let (status, body) = send(&app, &me, "POST", &base, Some(json!({ "amount": 6 }))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("The order is closed."), "{body}");
    assert!(body.to_string().contains("_base"), "{body}");
    let (status, _) = send(
        &app,
        &me,
        "PATCH",
        &format!("{base}/{id}"),
        Some(json!({ "amount": 9 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(&app, &me, "DELETE", &format!("{base}/{id}"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let rows = state.repo().list::<InvPayment>().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].amount, 5);

    // A job: no actor, no policy. The rule still binds it.
    let job = state
        .repo()
        .create_with::<InvPayment>(
            Changeset::new()
                .put(InvPayment::AMOUNT, 7_i64)
                .put(InvPayment::INV_ORDER_ID, order.id),
        )
        .await
        .unwrap_err();
    assert_eq!(job.status_code(), 422);
    assert_eq!(state.repo().list::<InvPayment>().await.unwrap().len(), 1);
}
