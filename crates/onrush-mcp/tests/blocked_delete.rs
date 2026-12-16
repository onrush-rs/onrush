//! R3-B2 on the MCP edge: a delete that other rows still block is a tool error that carries
//! the message ("Product is still used by 1 line"), and nothing is deleted.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Resource, toasty};
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "mbd_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mbd_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    product: onrush_orm::BelongsTo<Product>,
}

async fn rpc(app: &Router, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap()
}

#[tokio::test]
async fn a_blocked_destroy_is_a_tool_error_with_the_reason() {
    let state = onrush_test::app_state()
        .register::<Product>()
        .register::<Line>()
        .build()
        .await;
    let repo = state.repo().clone();
    let tea = repo
        .create_with(Changeset::<Product>::new().put(Product::NAME, "Tea"))
        .await
        .unwrap();
    repo.create_with(Changeset::<Line>::new().put(Line::PRODUCT_ID, tea.id))
        .await
        .unwrap();
    let app = Mcp::new("blocked")
        .resource::<Product>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let mut params =
        json!({ "name": "product_destroy", "arguments": { "id": tea.id.to_string() } });
    params["_meta"] = onrush_mcp::request_meta();
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Product is still used by 1 line"), "{text}");
    assert!(repo.fetch::<Product>(tea.id).await.unwrap().is_some());
}
