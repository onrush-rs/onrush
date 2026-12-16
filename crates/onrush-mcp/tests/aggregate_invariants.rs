//! An aggregate `#[invariant]` on the MCP tools of a nested resource: a payment that would
//! exceed the order total is a tool error that carries the reason of the rule (ADR 0060). The
//! policy allows everything, so only the invariant refuses.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, InvariantCtx, Repo, Resource, actions, toasty};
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
    total: i64,
    #[has_many]
    payments: onrush_orm::HasMany<Payment>,
}

#[actions]
impl Order {
    #[invariant(aggregate, touched_by(Payment))]
    async fn never_overpaid(order: &Order, ctx: &mut InvariantCtx<'_>) -> onrush_orm::Result<()> {
        let paid = ctx
            .query::<Payment>()
            .filter(Payment::ORDER_ID.eq(order.id))
            .sum(Payment::AMOUNT)
            .await?
            .unwrap_or(0);
        if paid > order.total {
            return Err(onrush_orm::Error::invalid("The payments exceed the total."));
        }
        Ok(())
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    amount: i64,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: onrush_orm::BelongsTo<Order>,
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
async fn the_mcp_tools_meet_the_aggregate_invariant() {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Payment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let app = Mcp::new("agg")
        .resource::<Payment>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let order = repo
        .create_with::<Order>(Changeset::new().put(Order::TOTAL, 10_i64))
        .await
        .unwrap();
    let oid = order.id.to_string();

    let made = call(
        &app,
        1,
        "payment_create",
        json!({ "order_id": oid, "amount": 6 }),
    )
    .await;
    assert_ne!(made["isError"], true, "{made}");
    let id = serde_json::from_str::<Value>(&text(&made)).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    for (tool, args) in [
        ("payment_create", json!({ "order_id": oid, "amount": 5 })),
        (
            "payment_update",
            json!({ "order_id": oid, "id": id, "amount": 11 }),
        ),
    ] {
        let refused = call(&app, 1, tool, args).await;
        assert_eq!(refused["isError"], true, "{tool}: {refused}");
        assert!(
            text(&refused).contains("The payments exceed the total."),
            "{tool}: {refused}"
        );
    }
    let rows = repo.list::<Payment>().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].amount, 6);
}
