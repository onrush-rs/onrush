//! M-37 — pipeline coverage is watched, not manual.
//!
//! `Onrush::harden` installs `pipeline_coverage_guard`, which checks every
//! state-changing (`POST`/`PUT`/`PATCH`/`DELETE`) response for the
//! `PipelineCovered` marker the pipelines insert. These tests exercise all four
//! behaviors: covered routes pass untouched, development warns once per route
//! (whether or not the handler extracts `Session`), production emits error
//! telemetry once per route without blocking, and the legacy global strict switch
//! replaces a response after execution. Actual startup enforcement is tested in
//! remediation_boundaries.rs. Legacy flags are serialized under a lock.

// Holding the serialization guard across awaits is the point: each test owns the
// process-global flags for its whole body. Every test runs on its own
// current-thread runtime and takes the lock exactly once, so it cannot deadlock.
#![allow(clippy::await_holding_lock)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
// `mark_pipeline_covered` deliberately comes from the prelude glob below: the
// guard's log messages name `.layer(from_fn(mark_pipeline_covered))` as the
// paste-able fix, so these tests prove the prelude resolves it.
use onrush_web::middleware::{PipelineCovered, set_strict_pipeline};
use onrush_web::prelude::*;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tower::ServiceExt;

/// Serialize the tests: they all depend on the process-global dev-mode and
/// strict-pipeline flags.
fn flags_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A cloneable in-memory `tracing` writer so tests can assert on emitted logs.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).to_string()
    }
}

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Install a capturing subscriber on this test's thread (WARN captures ERROR too).
fn capture_logs() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (buffer, guard)
}

/// Set the process-global flags for one test (call while holding [`flags_lock`]).
fn set_flags(dev: bool, strict: bool) {
    onrush_core::error::set_dev_mode(dev);
    set_strict_pipeline(strict);
}

async fn state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

async fn handler() -> Result<Response> {
    Ok((StatusCode::OK, "did the thing").into_response())
}

fn post_req(uri: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

async fn body_of(resp: Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A signed session cookie plus its CSRF token, built the way the pipeline would.
fn session_cookie_and_token() -> (String, String) {
    let session = Session::empty();
    let token = session.csrf_token();
    let signed = session.sign(Config::for_test().secret_key_base.as_str());
    (
        format!("{}={}", onrush_web::session::COOKIE_NAME, signed),
        token,
    )
}

/// A CSRF-complete form POST carrying the session cookie.
fn covered_post(uri: &str) -> Request<Body> {
    let (cookie, token) = session_cookie_and_token();
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie)
        .body(Body::from(format!("title=hi&_csrf_token={token}")))
        .unwrap()
}

// ---------------------------------------------------------------------------
// Covered routes pass untouched (and their responses carry the marker)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pipelined_routes_are_covered_and_never_flagged() {
    let _lock = flags_lock();
    let state = state().await;
    set_flags(true, true); // even dev + strict must leave a covered route alone
    let (logs, _guard) = capture_logs();

    let app = Onrush::harden(
        Router::new()
            .route("/covered-things", post(handler))
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            .with_state(state),
        4096,
    );

    // A CSRF-complete POST goes through, marked as covered.
    let resp = app
        .clone()
        .oneshot(covered_post("/covered-things"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.extensions().get::<PipelineCovered>().is_some());

    // The pipeline's own CSRF rejection *is* coverage — not a missing layer.
    let resp = app.oneshot(post_req("/covered-things")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(resp.extensions().get::<PipelineCovered>().is_some());

    assert!(
        !logs.contents().contains("outside browser_pipeline"),
        "a covered route must not be flagged, got: {}",
        logs.contents()
    );
    set_strict_pipeline(false);
}

// ---------------------------------------------------------------------------
// Development: warn once per route, whether or not Session is extracted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dev_warns_once_per_route_even_when_no_session_is_extracted() {
    let _lock = flags_lock();
    set_flags(true, false);
    let (logs, _guard) = capture_logs();

    // NOTE: no pipeline layer — the bug under test — and `handler` never touches
    // `Session`, so the extractor-based warning cannot fire; only the guard can.
    let app = Onrush::harden(
        Router::new()
            .route("/forgot-pipeline-a", post(handler))
            .route("/forgot-pipeline-b", post(handler)),
        4096,
    );

    for uri in [
        "/forgot-pipeline-a",
        "/forgot-pipeline-a",
        "/forgot-pipeline-b",
    ] {
        let resp = app.clone().oneshot(post_req(uri)).await.unwrap();
        // A warning, not a block: the response is served unchanged.
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let logs = logs.contents();
    // The remediation line is spelled out…
    assert!(
        logs.contains("PolicyRouter::browser(router, app.state().clone())"),
        "warning must include the exact fix, got: {logs}"
    );
    assert!(logs.contains("CSRF is NOT enforced"), "{logs}");
    // …once per route: two hits on route a produce one warning, route b its own.
    assert_eq!(logs.matches("forgot-pipeline-a").count(), 1, "logs: {logs}");
    assert_eq!(logs.matches("forgot-pipeline-b").count(), 1, "logs: {logs}");
}

#[tokio::test]
async fn safe_methods_are_never_flagged() {
    let _lock = flags_lock();
    set_flags(true, true); // strictest possible settings
    let (logs, _guard) = capture_logs();

    let app = Onrush::harden(Router::new().route("/safe-read", get(handler)), 4096);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/safe-read")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        !logs.contents().contains("outside browser_pipeline"),
        "GETs need no pipeline, got: {}",
        logs.contents()
    );
    set_strict_pipeline(false);
}

#[tokio::test]
async fn unrouted_posts_are_not_flagged() {
    let _lock = flags_lock();
    set_flags(true, true);
    let (logs, _guard) = capture_logs();

    let app = Onrush::harden(Router::new().route("/only-get", get(handler)), 4096);

    // 404 (no route) and 405 (route, wrong method): no handler ran, so nothing
    // state-changing happened — not a coverage hole, and never blocked.
    let resp = app
        .clone()
        .oneshot(post_req("/no-such-route"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = app.oneshot(post_req("/only-get")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

    assert!(
        !logs.contents().contains("outside browser_pipeline"),
        "unrouted requests must not be flagged, got: {}",
        logs.contents()
    );
    set_strict_pipeline(false);
}

// ---------------------------------------------------------------------------
// Production: error telemetry once per route, response served unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn production_logs_an_error_once_per_route_but_still_serves() {
    let _lock = flags_lock();
    set_flags(false, false); // production: no dev detail, no strict mode
    let (logs, _guard) = capture_logs();

    let app = Onrush::harden(Router::new().route("/prod-webhook", post(handler)), 4096);

    for _ in 0..2 {
        let resp = app
            .clone()
            .oneshot(post_req("/prod-webhook"))
            .await
            .unwrap();
        // Telemetry, not a block.
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let logs = logs.contents();
    assert!(
        logs.contains("ERROR"),
        "must be error-level telemetry: {logs}"
    );
    assert!(logs.contains("CSRF is NOT enforced"), "{logs}");
    // The fix menu is named: the layer line, the certify escape hatch, and strict mode.
    assert!(logs.contains("browser_pipeline"), "{logs}");
    // The escape hatch is named as a paste-able, prelude-resolvable line.
    assert!(
        logs.contains(".layer(from_fn(mark_pipeline_covered))"),
        "{logs}"
    );
    assert!(logs.contains("RUSH_STRICT_PIPELINE=1"), "{logs}");
    assert_eq!(
        logs.matches("prod-webhook").count(),
        1,
        "once per route: {logs}"
    );
}

// ---------------------------------------------------------------------------
// Legacy harden-only compatibility: response-time diagnostic, not prevention
// ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_strict_switch_reports_uncovered_execution_after_the_handler() {
    let _lock = flags_lock();
    let state = state().await;
    set_flags(false, true); // production + strict
    let (logs, _guard) = capture_logs();

    let app = Onrush::harden(
        Router::new()
            .route("/strict-guarded", post(handler))
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            // Appended *after* the layer — the scaffold's natural edit spot, and
            // exactly the mistake strict mode exists to catch.
            .route("/strict-forgotten", post(handler))
            .with_state(state),
        4096,
    );

    // The legacy wrapper substitutes the response only after execution.
    let resp = app
        .clone()
        .oneshot(post_req("/strict-forgotten"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_of(resp).await;
    // …with the misconfiguration named in the logs, never in the production body.
    assert!(body.contains("Something went wrong"), "{body}");
    assert!(!body.contains("RUSH_STRICT_PIPELINE"), "{body}");
    let captured = logs.contents();
    assert!(
        captured.contains("legacy response-only pipeline diagnostic"),
        "{captured}"
    );
    assert!(captured.contains("strict-forgotten"), "{captured}");
    assert!(captured.contains("browser_pipeline"), "{captured}");

    // …while a pipelined route on the same app keeps working.
    let resp = app.oneshot(covered_post("/strict-guarded")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    set_strict_pipeline(false);
}

#[tokio::test]
async fn strict_mode_respects_mark_pipeline_covered() {
    let _lock = flags_lock();
    set_flags(false, true);
    let (logs, _guard) = capture_logs();

    // A deliberately pipeline-free webhook certifies itself with the marker layer —
    // written exactly as the guard's messages spell it, from the prelude alone.
    let app = Onrush::harden(
        Router::new()
            .route("/certified-webhook", post(handler))
            .layer(from_fn(mark_pipeline_covered)),
        4096,
    );

    let resp = app.oneshot(post_req("/certified-webhook")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.extensions().get::<PipelineCovered>().is_some());
    assert!(
        !logs.contents().contains("pipeline"),
        "a certified route must not be flagged, got: {}",
        logs.contents()
    );
    set_strict_pipeline(false);
}
