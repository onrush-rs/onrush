//! Byte-for-byte snapshots of the JSON and MCP contracts of the fixture's typed-action
//! resources (`Memo`: member, `many` and collection actions with a column argument; `Account`:
//! lifecycle columns; `Folder` and `Entry`: an owner-scoped parent and its parent-scoped child).
//!
//! The files under `tests/snapshots/` pin the exact bytes, so a refactor of how an action's
//! arguments become JSON Schema cannot change the contract without a reviewed diff. Run with
//! `UPDATE_SNAPSHOTS=1` to rewrite them after an intended change.

use bench_resources::models::{Account, Entry, Folder, Memo};
use onrush::json::JsonApi;
use onrush::mcp::Mcp;
use onrush::prelude::*;
use onrush::web::axum::body::{Body, to_bytes};
use onrush::web::axum::http::Request;
use serde_json::json;
use tower::ServiceExt;

fn check(name: &str, bytes: &[u8]) {
    let path = format!("{}/tests/snapshots/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert!(
        want == bytes,
        "{name} changed.\n want: {}\n  got: {}",
        String::from_utf8_lossy(&want),
        String::from_utf8_lossy(bytes)
    );
}

async fn bytes(app: onrush::web::axum::Router, req: Request<Body>) -> Vec<u8> {
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec()
}

fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri.to_string())
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn the_fixture_contract_is_byte_stable() {
    let repo = Repo::builder()
        .register::<Account>()
        .register::<Memo>()
        .register::<Folder>()
        .register::<Entry>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, onrush::pubsub::PubSub::new());

    let api = JsonApi::new()
        .resource::<Account>("/api/accounts")
        .resource::<Memo>("/api/memos")
        .resource::<Folder>("/api/folders")
        .resource::<Entry>("/api/folders/{folder_id}/entries")
        .openapi("/api/openapi.json")
        .into_router()
        .with_state(state.clone());
    check(
        "openapi.json",
        &bytes(api.clone(), get("/api/openapi.json")).await,
    );
    check(
        "memo_schema.json",
        &bytes(api.clone(), get("/api/memos/schema")).await,
    );
    check(
        "entry_schema.json",
        &bytes(api, get("/api/folders/{folder_id}/entries/schema")).await,
    );

    let mcp = Mcp::new("bench")
        .resource::<Account>()
        .resource::<Memo>()
        .resource::<Folder>()
        .resource::<Entry>()
        .routes("/mcp")
        .with_state(state);
    let mut body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    body["params"]["_meta"] = onrush::mcp::request_meta();
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush::mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    check("tools_list.json", &bytes(mcp, req).await);
}
