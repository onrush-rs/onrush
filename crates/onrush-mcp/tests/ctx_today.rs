//! `McpCtx::today()` and `McpCtx::time_zone()` read the zone and the clock of the app, as
//! `state.today()` does in a handler.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use onrush_core::Config;
use onrush_mcp::{Mcp, ToolDef, ToolResult};
use onrush_web::{Onrush, PolicyRouter};
use serde_json::json;
use tower::ServiceExt as _;

#[tokio::test]
async fn a_tool_reads_today_in_the_zone_of_the_app() {
    let config = Config::for_test()
        .with_time_zone("Pacific/Auckland")
        .unwrap();
    // 2026-03-07 20:00 UTC is 2026-03-08 09:00 in Auckland (NZDT, +13).
    config.clock.set(1_772_913_600);
    let today = ToolDef::from_handler(
        "today",
        "Today in the app zone",
        json!({ "type": "object" }),
        |ctx, _args| async move {
            Ok(ToolResult::json(json!({
                "day": ctx.today().to_string(),
                "zone": ctx.time_zone().name(),
            })))
        },
    );
    let routes = Mcp::new("ctx-today").add_tool(today).routes("/mcp");
    let app = Onrush::stateless(config)
        .await
        .unwrap()
        .final_router(PolicyRouter::independently_authenticated(routes))
        .await
        .unwrap();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "today", "arguments": {}, "_meta": onrush_mcp::request_meta() } });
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
    let resp = app.oneshot(req).await.unwrap();
    let text =
        String::from_utf8_lossy(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).into_owned();
    assert!(text.contains("2026-03-08"), "{text}");
    assert!(text.contains("Pacific/Auckland"), "{text}");
}
