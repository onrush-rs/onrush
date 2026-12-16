//! The MCP mount vs `pipeline_coverage_guard`: the scaffold merges `Mcp::routes()`
//! AFTER the `.layer(browser_pipeline)` call — deliberately outside the pipelines —
//! so `Mcp::routes` must certify its own responses. These tests mirror the
//! scaffold's `build_app` shape exactly (guard installed via `Onrush::harden`) and
//! pin that MCP traffic survives the guard even under strict coverage; without the
//! self-certification, strict mode 500s every MCP call and default mode logs a
//! false CSRF alarm per MCP route.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use onrush_mcp::Mcp;
use onrush_web::middleware::set_strict_pipeline;
use onrush_web::prelude::*;
use serde_json::json;
use tower::ServiceExt;

async fn test_state() -> AppState {
    onrush_test::app_state().build().await
}

fn mcp_router(state: AppState) -> axum::Router {
    let echo = common::echo_tool();
    // Mirror the scaffold's build_app EXACTLY: a pipelined browser route, then the
    // MCP mount merged AFTER the `.layer(browser_pipeline)` — i.e. outside it.
    let router = Router::new()
        .route("/", get(|| async { "home" }))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .merge(Mcp::new("verify").add_tool(echo).routes("/mcp"))
        .with_state(state);
    Onrush::harden(router, 1 << 20)
}

/// A well-formed, genuinely successful call (`tools/list` with 2026-07-28's required `_meta` and
/// transport headers) — what's under test here is self-certification to
/// `pipeline_coverage_guard`, not JSON-RPC error semantics, so this deliberately isn't a request
/// that errors (as of this transport, several JSON-RPC error codes map to a non-`200` HTTP
/// status; a `200` assertion below must come from an actually-successful call).
async fn tools_list() -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": { "_meta": onrush_mcp::request_meta() }
    });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    req.body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

// Both tests expect 200 whatever the strict flag says (the mount certifies itself),
// so the process-global flag can't race between parallel tests in this binary.

#[tokio::test]
async fn strict_coverage_leaves_the_self_certified_mcp_mount_alone() {
    let state = test_state().await;
    onrush_core::error::set_dev_mode(false);
    set_strict_pipeline(true);
    let app = mcp_router(state);
    let resp = app.oneshot(tools_list().await).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    set_strict_pipeline(false);
}

#[tokio::test]
async fn mcp_post_outside_the_pipelines_serves_200() {
    let state = test_state().await;
    onrush_core::error::set_dev_mode(false);
    let app = mcp_router(state);
    let resp = app.oneshot(tools_list().await).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}
