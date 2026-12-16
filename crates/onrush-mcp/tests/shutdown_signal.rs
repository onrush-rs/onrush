//! Process-isolated regression test for the `subscriptions/listen` graceful-closure trigger that
//! [`Mcp::routes`] wires up (spawning [`transport::shutdown::wait_for_shutdown_signal`] once per
//! built server — see that module's doc).
//!
//! This lives in its **own** test binary rather than folded into `dispatch.rs` on purpose: it
//! raises a *real* SIGTERM at this process, and every other test file's own `Mcp::routes()` calls
//! install their own independent SIGTERM listener too (`tokio::signal::unix::signal` fans a
//! raised signal out to every listener in the process, not just the one this test cares about). A
//! signal raised inside `dispatch.rs`'s test binary would race any other test in that same
//! process that happens to have its own `subscriptions/listen` stream open at that moment — e.g.
//! `progress_notification_arrives_only_on_its_own_requests_stream`'s "must stay silent for 200ms"
//! window, which a stray graceful-closure frame would break. Cargo compiles each `tests/*.rs` file
//! into its own binary/process, so keeping this test here means it is the *only* test process
//! that ever raises SIGTERM against itself — no interference either direction.
//!
//! Unlike `onrush_mcp::transport::subscriptions`'s own unit tests (which hand-inject a
//! `watch::channel` directly into `listen(...)`, never touching `Mcp::routes()` at all), this
//! test drives the real `Mcp::new(..).routes("/mcp")` builder end to end — proving the
//! *production* wiring actually flips the watch on a real OS signal, not just that `listen`'s own
//! frame-shaping logic is correct once told to close.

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

/// Regression test for the batch's rejected major finding: `Mcp::routes()` spawns
/// `wait_for_shutdown_signal`, feeding every open `subscriptions/listen` stream's graceful
/// closure — but nothing proved that wiring end to end. Deleting `Mcp::routes()`'s
/// `tokio::spawn { wait_for_shutdown_signal().await; shutdown_tx.send(true) }` block (or
/// `wait_for_shutdown_signal`'s own SIGTERM branch) leaves this the one test in the crate that
/// fails — every `transport::subscriptions` unit test injects its own `watch::channel` directly
/// and never calls `Mcp::routes()`, so none of them would notice.
#[cfg(unix)]
#[tokio::test]
async fn mcp_routes_flips_its_shutdown_watch_and_closes_listen_streams_on_a_real_sigterm() {
    let app = Mcp::new("shutdown-wiring-test")
        .routes("/mcp")
        .with_state(test_state().await);

    let resp = send(
        &app,
        json!({ "jsonrpc": "2.0", "id": 900, "method": "subscriptions/listen",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let mut stream = resp.into_body().into_data_stream();

    let ack = next_sse_frame(&mut stream, Duration::from_secs(2)).await;
    assert!(
        ack.contains("notifications/subscriptions/acknowledged"),
        "got: {ack:?}"
    );

    // Confirm the stream is genuinely quiet before shutdown — otherwise the closing frame
    // below could be an accident of timing rather than a real reaction to the signal.
    let quiet = next_chunk_or_none(&mut stream, Duration::from_millis(100)).await;
    assert!(
        quiet.is_none(),
        "expected silence before shutdown, got: {quiet:?}"
    );

    // Give `Mcp::routes()`'s spawned signal-watcher task a chance to actually install its
    // SIGTERM handler before raising — tokio's listener takes over SIGTERM's disposition once
    // installed, so this does not kill the test process. Same technique as onrush_web's own
    // `resolves_on_sigterm_not_just_ctrl_c` test.
    tokio::time::sleep(Duration::from_millis(50)).await;
    // SAFETY: raising a signal at our own process is not memory-unsafe — it's exactly what a
    // container orchestrator's `kill` does from outside. This file's own doc explains why the
    // test is isolated in its own binary rather than sharing one with other subscription tests.
    unsafe {
        libc::raise(libc::SIGTERM);
    }

    let closing = next_sse_frame(&mut stream, Duration::from_secs(2)).await;
    assert!(closing.contains("\"id\":900"), "got: {closing:?}");
    assert!(
        closing.contains("\"resultType\":\"complete\""),
        "got: {closing:?}"
    );
    assert!(
        closing.contains("\"io.modelcontextprotocol/subscriptionId\":900"),
        "got: {closing:?}"
    );

    // The stream ends right there — no further frames, ever.
    let after = next_chunk_or_none(&mut stream, Duration::from_millis(200)).await;
    assert!(
        after.is_none(),
        "the stream must end after the graceful-closure response, got: {after:?}"
    );
}
