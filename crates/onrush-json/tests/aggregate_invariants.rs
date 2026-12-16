//! An aggregate `#[invariant]` on the nested JSON mount: payments never exceed the order total,
//! with the reason in the `_base` error of a `422`, for the actor and for a trusted write
//! (ADR 0060).

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, InvariantCtx, Repo, Resource, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct AggOrder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    total: i64,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    payments: onrush_orm::HasMany<AggPayment>,
}

#[actions]
impl AggOrder {
    #[invariant(aggregate, touched_by(AggPayment))]
    async fn never_overpaid(
        order: &AggOrder,
        ctx: &mut InvariantCtx<'_>,
    ) -> onrush_orm::Result<()> {
        let paid = ctx
            .query::<AggPayment>()
            .filter(AggPayment::AGG_ORDER_ID.eq(order.id))
            .sum(AggPayment::AMOUNT)
            .await?
            .unwrap_or(0);
        if paid > order.total {
            return Err(onrush_orm::Error::invalid("The payments exceed the total."));
        }
        Ok(())
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct AggPayment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    amount: i64,
    #[rush(parent)]
    #[index]
    agg_order_id: Uuid,
    #[belongs_to(key = agg_order_id, references = id)]
    agg_order: onrush_orm::BelongsTo<AggOrder>,
}

#[actions]
impl AggPayment {
    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<AggPayment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _p: &AggPayment) -> Access {
        Access::allow()
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _p: &AggPayment) -> Access {
        Access::allow()
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<AggOrder>()
        .register::<AggPayment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> axum::Router {
    JsonApi::new()
        .resource::<AggPayment>("/api/orders/{agg_order_id}/payments")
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
async fn the_json_mount_and_a_job_never_overpay_an_order() {
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let order = state
        .repo()
        .create_with::<AggOrder>(
            Changeset::new()
                .put(AggOrder::TOTAL, 10_i64)
                .put(AggOrder::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let base = format!("/api/orders/{}/payments", order.id);

    let (status, first) = send(&app, &me, "POST", &base, Some(json!({ "amount": 6 }))).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, body) = send(&app, &me, "POST", &base, Some(json!({ "amount": 5 }))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.to_string().contains("The payments exceed the total."),
        "{body}"
    );
    assert!(body.to_string().contains("_base"), "{body}");
    assert_eq!(state.repo().list::<AggPayment>().await.unwrap().len(), 1);

    // A job: no actor, no policy. The rule still binds it.
    let job = state
        .repo()
        .create_with::<AggPayment>(
            Changeset::new()
                .put(AggPayment::AMOUNT, 5_i64)
                .put(AggPayment::AGG_ORDER_ID, order.id),
        )
        .await
        .unwrap_err();
    assert_eq!(job.status_code(), 422);

    // Taking a payment back is always fine, and makes room.
    let id = first["id"].as_str().unwrap();
    let (status, _) = send(&app, &me, "DELETE", &format!("{base}/{id}"), None).await;
    assert!(status.is_success(), "{status}");
    let (status, body) = send(&app, &me, "POST", &base, Some(json!({ "amount": 10 }))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}
