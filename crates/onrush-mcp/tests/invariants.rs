//! An `#[invariant]` on the MCP tools of a nested resource: every write tool on a payment of a
//! closed order is a tool error that carries the reason of the rule (ADR 0053). The policies
//! allow everything, so only the invariant refuses.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    payments: onrush_orm::HasMany<Payment>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    amount: i64,
    #[rush(readonly)]
    voided: bool,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: onrush_orm::BelongsTo<Order>,
}

#[actions]
impl Payment {
    /// Void the payment.
    #[action]
    fn void(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Payment::VOIDED, true))
    }

    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<Payment> {
        Filter::always()
    }

    #[policy(create)]
    fn add(_actor: &Actor, _p: &Payment) -> Access {
        Access::allow()
    }

    #[policy(update)]
    fn edit(_actor: &Actor, _p: &Payment) -> Access {
        Access::allow()
    }

    #[policy(destroy)]
    fn remove(_actor: &Actor, _p: &Payment) -> Access {
        Access::allow()
    }

    #[invariant(create, update, destroy)]
    fn while_open(_p: &Payment, order: &Order) -> onrush_orm::Result<()> {
        if order.status == "closed" {
            Err(onrush_orm::Error::invalid("The order is closed."))
        } else {
            Ok(())
        }
    }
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

#[tokio::test]
async fn the_mcp_tools_meet_the_invariant() {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Payment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let app = Mcp::new("inv")
        .resource::<Payment>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let order = repo
        .create_with::<Order>(
            Changeset::new()
                .put(Order::STATUS, "open")
                .put(Order::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let oid = order.id.to_string();

    let made = call(
        &app,
        1,
        "payment_create",
        json!({ "order_id": oid, "amount": 5 }),
    )
    .await;
    assert_ne!(made["isError"], true, "{made}");
    let id = serde_json::from_str::<Value>(&text(&made)).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    repo.update_with::<Order>(order.id, Changeset::new().put(Order::STATUS, "closed"))
        .await
        .unwrap();

    for (tool, args) in [
        ("payment_create", json!({ "order_id": oid, "amount": 6 })),
        (
            "payment_update",
            json!({ "order_id": oid, "id": id, "amount": 9 }),
        ),
        ("payment_void", json!({ "order_id": oid, "id": id })),
        ("payment_destroy", json!({ "order_id": oid, "id": id })),
    ] {
        let refused = call(&app, 1, tool, args).await;
        assert_eq!(refused["isError"], true, "{tool}: {refused}");
        assert!(
            text(&refused).contains("The order is closed."),
            "{tool}: {refused}"
        );
    }
    let rows = repo.list::<Payment>().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].amount, 5);
    assert!(!rows[0].voided);
}
