//! The MCP endpoint is exempt from the app's request timeout: a tool call may run
//! longer than the limit, while a sibling route in the same group still times out.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use onrush_core::Config;
use onrush_mcp::{Mcp, ToolDef, ToolResult};
use onrush_web::{Onrush, PolicyRouter};
use serde_json::json;
use std::time::Duration;
use tower::ServiceExt as _;

#[tokio::test]
async fn mcp_tool_call_outlives_the_app_timeout() {
    let slow = ToolDef::from_handler(
        "slow",
        "Sleep past the limit",
        json!({ "type": "object" }),
        |_ctx, _args| async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            Ok(ToolResult::json(json!({ "ok": true })))
        },
    );
    let routes = Mcp::new("l2-timeout").add_tool(slow).routes("/mcp");
    let other = axum::Router::new().route(
        "/slow",
        axum::routing::get(|| async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            "done"
        }),
    );
    let app = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .request_timeout(Some(Duration::from_millis(150)))
        .final_router(PolicyRouter::independently_authenticated(
            routes.merge(other),
        ))
        .await
        .unwrap();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "slow", "arguments": {}, "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (k, v) in onrush_mcp::standard_headers(&body) {
        req = req.header(k, v);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert!(String::from_utf8_lossy(&bytes).contains("ok"));

    let resp = app
        .oneshot(Request::builder().uri("/slow").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
}
