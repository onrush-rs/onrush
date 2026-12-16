//! Extracting `MemoCache` on a route outside `browser_pipeline`/`api_pipeline` warns
//! in development — the same voice, and the same once-per-path rate limiting, as the
//! `Session` diagnostic in `dev_session_write_warning.rs`.
//!
//! This lives in its own integration binary for the same reason that file does: the
//! warning is rate-limited per-path for the life of the process, so only a binary
//! that does nothing else memoize-related can assert on it reliably.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::prelude::*;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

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

#[tokio::test]
async fn memo_cache_extracted_outside_pipeline_warns_in_dev() {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    onrush_core::error::set_dev_mode(true);

    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    async fn extracts_cache(_cache: MemoCache) -> Result<Response> {
        Ok((StatusCode::OK, "ok").into_response())
    }

    // NOTE: no pipeline layer — every extraction here gets its own fresh cache.
    let app = Router::new()
        .route("/uncached", get(extracts_cache))
        .with_state(state);

    for _ in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/uncached")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK); // extraction never fails the request
    }

    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    assert!(
        logs.contains("MemoCache` extracted on a route outside browser_pipeline"),
        "expected the unpipelined-MemoCache warning, got: {logs}"
    );
    assert!(
        logs.contains("PolicyRouter::browser(router, app.state().clone())"),
        "warning must include the exact fix, got: {logs}"
    );
    // Rate-limited: two requests to the same path produce exactly one warning.
    assert_eq!(
        logs.matches("MemoCache` extracted on a route outside browser_pipeline")
            .count(),
        1,
        "{logs}"
    );
}
