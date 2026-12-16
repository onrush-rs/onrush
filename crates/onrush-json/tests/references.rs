//! ADR 0015 on the JSON edge: a key that an actor sends names a row the actor can read. The
//! data layer decides, so the edge needs no code: POST, PATCH and an action all answer `422` on
//! the field, and the same body with a readable key works. A resource that is not actor-aware
//! is written trusted, but the key that the caller sends is checked as the caller all the same.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_ref_customers"]
struct Customer {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_ref_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
    #[index]
    customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    customer: onrush_orm::BelongsTo<Option<Customer>>,
}

#[actions]
impl Order {
    /// Assign a customer.
    #[action(args(Order::CUSTOMER_ID))]
    fn assign(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "assigned"))
    }
}

/// Not actor-aware: no owner column and no policy. The edge `Policy` is its gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_ref_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(readonly)]
    status: String,
    #[index]
    customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    customer: onrush_orm::BelongsTo<Option<Customer>>,
}

#[actions]
impl Ticket {
    /// Assign a customer.
    #[action(args(Ticket::CUSTOMER_ID), many)]
    fn route(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::STATUS, "routed"))
    }

    /// Open a ticket for a customer.
    #[action(args(Ticket::CUSTOMER_ID))]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::LABEL, "opened"))
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Customer>()
        .register::<Order>()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> axum::Router {
    JsonApi::new()
        .resource::<Customer>("/api/customers")
        .resource::<Order>("/api/orders")
        .resource::<Ticket>("/api/tickets")
        .into_router()
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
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
    body: Value,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("cookie", &who.0)
                .header("X-CSRF-Token", &who.1)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn customer(st: &AppState, owner: i64) -> Customer {
    st.repo()
        .create_with::<Customer>(
            Changeset::new()
                .put(Customer::NAME, "c")
                .put(Customer::OWNER_ID, owner),
        )
        .await
        .unwrap()
}

fn assert_not_a_choice(reply: &(StatusCode, Value), field: &str) {
    assert_eq!(reply.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", reply.1);
    assert_eq!(
        reply.1["errors"][field],
        json!(["is not a valid choice"]),
        "{}",
        reply.1
    );
}

#[tokio::test]
async fn create_update_and_an_action_refuse_a_key_the_actor_cannot_read() {
    let st = state().await;
    let app = app(st.clone());
    let (mine, theirs) = (customer(&st, 1).await, customer(&st, 2).await);
    let me = auth(1);

    // POST
    let forged = send(
        &app,
        &me,
        "POST",
        "/api/orders",
        json!({ "label": "o", "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    assert_eq!(st.repo().count::<Order>().await.unwrap(), 0);
    // A key that does not exist gets the same answer.
    let missing = send(
        &app,
        &me,
        "POST",
        "/api/orders",
        json!({ "label": "o", "customer_id": Uuid::new_v4().to_string() }),
    )
    .await;
    assert_eq!(missing.1, forged.1);
    let ok = send(
        &app,
        &me,
        "POST",
        "/api/orders",
        json!({ "label": "o", "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok.0, StatusCode::CREATED, "{}", ok.1);
    let id = ok.1["id"].as_str().unwrap().to_string();

    // PATCH
    let forged = send(
        &app,
        &me,
        "PATCH",
        &format!("/api/orders/{id}"),
        json!({ "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");

    // The action, whose argument is the key.
    let forged = send(
        &app,
        &me,
        "POST",
        &format!("/api/orders/{id}/assign"),
        json!({ "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    let ok = send(
        &app,
        &me,
        "POST",
        &format!("/api/orders/{id}/assign"),
        json!({ "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok.0, StatusCode::OK, "{}", ok.1);
    assert_eq!(ok.1["status"], "assigned");
}

#[tokio::test]
async fn a_resource_that_is_not_actor_aware_still_checks_the_key_of_the_caller() {
    let st = state().await;
    let app = app(st.clone());
    let (mine, theirs) = (customer(&st, 1).await, customer(&st, 2).await);
    let me = auth(1);

    let forged = send(
        &app,
        &me,
        "POST",
        "/api/tickets",
        json!({ "label": "t", "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    assert_eq!(st.repo().count::<Ticket>().await.unwrap(), 0);
    let ok = send(
        &app,
        &me,
        "POST",
        "/api/tickets",
        json!({ "label": "t", "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok.0, StatusCode::CREATED, "{}", ok.1);
    let id = ok.1["id"].as_str().unwrap().to_string();

    let forged = send(
        &app,
        &me,
        "PATCH",
        &format!("/api/tickets/{id}"),
        json!({ "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    // The stored key, sent again, is not judged.
    let same = send(
        &app,
        &me,
        "PATCH",
        &format!("/api/tickets/{id}"),
        json!({ "label": "u", "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(same.0, StatusCode::OK, "{}", same.1);

    // A member action, its bulk form and a collection action.
    let forged = send(
        &app,
        &me,
        "POST",
        &format!("/api/tickets/{id}/route"),
        json!({ "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    let forged = send(
        &app,
        &me,
        "POST",
        "/api/tickets/route",
        json!({ "ids": [id], "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    let forged = send(
        &app,
        &me,
        "POST",
        "/api/tickets/open",
        json!({ "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_not_a_choice(&forged, "customer_id");
    assert_eq!(st.repo().count::<Ticket>().await.unwrap(), 1);
    let stored = st
        .repo()
        .fetch_or_404::<Ticket>(id.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(stored.customer_id, Some(mine.id));
    assert_eq!(stored.status, "");

    let ok = send(
        &app,
        &me,
        "POST",
        &format!("/api/tickets/{id}/route"),
        json!({ "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok.0, StatusCode::OK, "{}", ok.1);
    let ok = send(
        &app,
        &me,
        "POST",
        "/api/tickets/open",
        json!({ "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok.0, StatusCode::CREATED, "{}", ok.1);
}
