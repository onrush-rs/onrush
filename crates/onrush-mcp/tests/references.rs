//! ADR 0015 on the MCP edge: a key that an actor sends names a row the actor can read. The data
//! layer decides, so a `_create`, `_update` or action tool call with a key that the caller cannot
//! read is a tool error that names the field, and nothing is written. A resource that is not
//! actor-aware is written trusted, but the key of the caller is checked all the same.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_ref_customers"]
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
#[table = "mcp_ref_orders"]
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

/// Not actor-aware: the edge `Policy` is its gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_ref_tickets"]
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
    /// Route to a customer.
    #[action(args(Ticket::CUSTOMER_ID), many)]
    fn route(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::STATUS, "routed"))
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

fn app(state: AppState) -> Router {
    Mcp::new("references")
        .resource::<Customer>()
        .resource::<Order>()
        .resource::<Ticket>()
        .routes("/mcp")
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
        .with_state(state)
}

fn cookie_for(user_id: i64) -> String {
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, user_id.to_string());
    format!(
        "{}={}",
        onrush_web::session::cookie_name(false),
        s.sign(&Config::for_test().secret_key_base)
    )
}

async fn call(app: &Router, user: i64, name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("cookie", cookie_for(user));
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
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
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

#[tokio::test]
async fn create_update_and_an_action_refuse_a_key_the_actor_cannot_read() {
    let st = state().await;
    let app = app(st.clone());
    let (mine, theirs) = (customer(&st, 1).await, customer(&st, 2).await);

    let forged = call(
        &app,
        1,
        "order_create",
        json!({ "label": "o", "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_eq!(forged["isError"], true, "{forged}");
    assert!(text(&forged).contains("customer_id"), "{}", text(&forged));
    assert!(
        text(&forged).contains("is not a valid choice"),
        "{}",
        text(&forged)
    );
    assert_eq!(st.repo().count::<Order>().await.unwrap(), 0);

    let ok = call(
        &app,
        1,
        "order_create",
        json!({ "label": "o", "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok["isError"], false, "{ok}");
    let id = ok["structuredContent"]["id"].as_str().unwrap().to_string();

    let forged = call(
        &app,
        1,
        "order_update",
        json!({ "id": id, "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_eq!(forged["isError"], true, "{forged}");
    assert!(
        text(&forged).contains("is not a valid choice"),
        "{}",
        text(&forged)
    );

    let forged = call(
        &app,
        1,
        "order_assign",
        json!({ "id": id, "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_eq!(forged["isError"], true, "{forged}");
    assert!(
        text(&forged).contains("is not a valid choice"),
        "{}",
        text(&forged)
    );
    let ok = call(
        &app,
        1,
        "order_assign",
        json!({ "id": id, "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok["isError"], false, "{ok}");
}

fn assert_refused(result: &Value) {
    assert_eq!(result["isError"], true, "{result}");
    assert!(text(result).contains("customer_id"), "{}", text(result));
    assert!(
        text(result).contains("is not a valid choice"),
        "{}",
        text(result)
    );
}

#[tokio::test]
async fn a_resource_that_is_not_actor_aware_still_checks_the_key_of_the_caller() {
    let st = state().await;
    let app = app(st.clone());
    let (mine, theirs) = (customer(&st, 1).await, customer(&st, 2).await);

    let forged = call(
        &app,
        1,
        "ticket_create",
        json!({ "label": "t", "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_refused(&forged);
    assert_eq!(st.repo().count::<Ticket>().await.unwrap(), 0);
    let ok = call(
        &app,
        1,
        "ticket_create",
        json!({ "label": "t", "customer_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok["isError"], false, "{ok}");
    let id = ok["structuredContent"]["id"].as_str().unwrap().to_string();

    let forged = call(
        &app,
        1,
        "ticket_update",
        json!({ "id": id, "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_refused(&forged);
    let forged = call(
        &app,
        1,
        "ticket_route",
        json!({ "id": id, "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_refused(&forged);
    let forged = call(
        &app,
        1,
        "ticket_route_many",
        json!({ "ids": [id], "customer_id": theirs.id.to_string() }),
    )
    .await;
    assert_refused(&forged);
    let stored = st
        .repo()
        .fetch_or_404::<Ticket>(id.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(stored.customer_id, Some(mine.id));
    assert_eq!(stored.status, "");
}
