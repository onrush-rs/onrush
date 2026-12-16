//! A9: doc comments on the struct and its fields reach the MCP tool descriptions and
//! input schemas.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A support ticket raised by a customer.
#[derive(Clone, toasty::Model, Resource)]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    /// One line saying what is wrong.
    #[rush(required, max_length = 80)]
    subject: String,
    details: String,
    /// PRIVATE-DOC: the escalation hotline.
    #[rush(private)]
    hotline: String,
}

/// Kept out of every tool.
#[derive(Clone, toasty::Model, Resource)]
#[rush(describe = false)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    /// QUIET-FIELD-DOC maintainer note.
    body: String,
}

async fn tools() -> Vec<Value> {
    let state = onrush_test::app_state()
        .register::<Ticket>()
        .register::<Memo>()
        .build()
        .await;
    let app: Router = Mcp::new("doc-test")
        .resource::<Ticket>()
        .resource::<Memo>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": { "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let resp = app
        .oneshot(
            req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["result"]["tools"].as_array().unwrap().clone()
}

#[tokio::test]
async fn tool_descriptions_and_input_schemas_carry_the_doc_text() {
    let tools = tools().await;
    let tool = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();

    // The synthetic verb stays (it says what the tool *does*); the doc says what it acts on.
    for (name, verb) in [
        ("ticket_create", "Create a Ticket"),
        ("ticket_show", "Fetch a Ticket by id"),
    ] {
        let d = tool(name)["description"].as_str().unwrap().to_string();
        assert_eq!(
            d,
            format!("{verb}. A support ticket raised by a customer."),
            "{name}"
        );
    }
    let create = tool("ticket_create");
    assert_eq!(
        create["inputSchema"]["properties"]["subject"]["description"],
        "One line saying what is wrong."
    );
    assert!(
        create["inputSchema"]["properties"]["details"]
            .get("description")
            .is_none()
    );
}

#[tokio::test]
async fn a_private_fields_doc_never_reaches_a_tool() {
    let tools = serde_json::to_string(&tools().await).unwrap();
    assert!(!tools.contains("PRIVATE-DOC"), "{tools}");
}

#[tokio::test]
async fn describe_false_keeps_every_doc_off_the_tools() {
    let tools = tools().await;
    let memo: Vec<_> = tools
        .iter()
        .filter(|t| t["name"].as_str().is_some_and(|n| n.starts_with("memo_")))
        .collect();
    assert!(!memo.is_empty());
    let text = serde_json::to_string(&memo).unwrap();
    assert!(!text.contains("QUIET-FIELD-DOC"), "{text}");
    assert!(!text.contains("Kept out of every tool"), "{text}");
}
