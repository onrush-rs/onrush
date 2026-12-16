//! `subscriptions/listen` streams close gracefully when the *app's* shutdown token fires
//! (`AppState::request_shutdown`, which `Onrush::serve` calls as its drain begins), with no OS
//! signal involved. This is what lets a custom shutdown future, or `Onrush::serve_on`, end the
//! streams that would otherwise hold the drain open until the grace period.

use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::Request;
use onrush_mcp::Mcp;
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tokio_stream::StreamExt as _;
use tower::ServiceExt;

// A trivial model so the Repo has a schema to connect to; its contents are irrelevant here —
// mirrors `dispatch.rs`'s identical fixture.
#[derive(toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
}

async fn test_state() -> AppState {
    onrush_test::app_state().register::<Note>().build().await
}

/// Send a JSON-RPC request through the router with the standard headers a conforming client
/// sends alongside it, returning the raw response.
async fn send(app: &axum::Router, body: Value) -> axum::response::Response {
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
    app.clone().oneshot(req).await.unwrap()
}

/// Merge the required per-request `_meta` into `params`.
fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

/// Read one full SSE frame (terminated by a blank line) off `stream`, bounded by `timeout` —
/// panics if nothing arrives in time (used for frames this test requires to show up).
async fn next_sse_frame(stream: &mut BodyDataStream, timeout: Duration) -> String {
    let mut buf = String::new();
    while !buf.contains("\n\n") {
        let chunk = tokio::time::timeout(timeout, stream.next())
            .await
            .expect("frame arrives within the deadline")
            .expect("stream ended before a complete frame arrived")
            .unwrap();
        buf.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    buf
}

/// `None` on a genuine transport close *or* a timeout with nothing new — used to prove the
/// stream stays silent/ends, mirroring `transport::subscriptions`'s own `next_chunk` test helper.
async fn next_chunk_or_none(stream: &mut BodyDataStream, timeout: Duration) -> Option<Vec<u8>> {
    match tokio::time::timeout(timeout, stream.next()).await {
        Ok(Some(chunk)) => Some(chunk.unwrap().to_vec()),
        Ok(None) => None,
        Err(_) => None,
    }
}

#[tokio::test]
async fn app_shutdown_token_closes_listen_streams_gracefully() {
    let state = test_state().await;
    let app = Mcp::new("shutdown-token-test")
        .routes("/mcp")
        .with_state(state.clone());

    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 901, "method": "subscriptions/listen",
                "params": with_meta(json!({})) }),
    )
    .await;
    let mut stream = resp.into_body().into_data_stream();
    let ack = next_sse_frame(&mut stream, Duration::from_secs(2)).await;
    assert!(ack.contains("acknowledged"), "got: {ack:?}");
    assert!(
        next_chunk_or_none(&mut stream, Duration::from_millis(100))
            .await
            .is_none(),
        "the stream must be quiet before shutdown"
    );

    state.request_shutdown();

    let closing = next_sse_frame(&mut stream, Duration::from_secs(2)).await;
    assert!(closing.contains("\"id\":901"), "got: {closing:?}");
    assert!(
        closing.contains("\"resultType\":\"complete\""),
        "got: {closing:?}"
    );
    // And the stream ends right there.
    let after = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("stream ends after the closing frame");
    assert!(after.is_none(), "got: {after:?}");
}

#[tokio::test]
async fn a_listen_opened_after_shutdown_began_closes_at_once() {
    let state = test_state().await;
    let app = Mcp::new("shutdown-token-late")
        .routes("/mcp")
        .with_state(state.clone());
    state.request_shutdown();
    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 902, "method": "subscriptions/listen",
                "params": with_meta(json!({})) }),
    )
    .await;
    let mut stream = resp.into_body().into_data_stream();
    let ack = next_sse_frame(&mut stream, Duration::from_secs(2)).await;
    assert!(ack.contains("acknowledged"), "got: {ack:?}");
    let closing = next_sse_frame(&mut stream, Duration::from_secs(2)).await;
    assert!(closing.contains("\"id\":902"), "got: {closing:?}");
}
