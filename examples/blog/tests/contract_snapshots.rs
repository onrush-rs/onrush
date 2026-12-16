//! Byte-for-byte snapshots of the blog's machine-readable contract: the OpenAPI document, the
//! `/schema` of `Post` (with its typed actions) and the MCP `tools/list`.
//!
//! The files under `tests/snapshots/` pin the exact bytes, so a refactor of how an action's
//! arguments become JSON Schema cannot change the contract without a reviewed diff. Run with
//! `UPDATE_SNAPSHOTS=1` to rewrite them after an intended change.

use blog::build_app;
use onrush::prelude::*;
use onrush_test::TestClient;
use serde_json::json;

fn check(name: &str, text: &str) {
    let path = format!("{}/tests/snapshots/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert!(
        want == text,
        "{name} changed.\n want: {want}\n  got: {text}"
    );
}

#[tokio::test]
async fn the_blog_contract_is_byte_stable() {
    let (app, router) = build_app(Config::for_test()).await.expect("the app boots");
    let state = app.state().clone();
    let router = app.final_router(router).await.expect("final router");
    let client = TestClient::from_final(router, state);

    let openapi = client.get("/api/openapi.json").await;
    openapi.assert_ok();
    check("openapi.json", &openapi.text());
    let schema = client.get("/api/posts/schema").await;
    schema.assert_ok();
    check("post_schema.json", &schema.text());

    let mut body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    body["params"]["_meta"] = onrush::mcp::request_meta();
    let mut headers: Vec<(String, String)> = onrush::mcp::standard_headers(&body)
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    headers.push(("content-type".into(), "application/json".into()));
    let headers: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let tools = client
        .request("POST", "/mcp", &headers, body.to_string())
        .await;
    tools.assert_ok();
    check("tools_list.json", &tools.text());
}
