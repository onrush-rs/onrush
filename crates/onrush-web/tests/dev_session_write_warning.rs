//! H4 (write half): `session.put()`/`flash()` on a session no pipeline manages
//! warns in development.
//!
//! This lives in its own integration binary because the warning is deliberately
//! emitted once per process (it would otherwise spam every request) — so only a
//! process that does nothing else session-related can assert on it reliably.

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
async fn session_write_outside_pipeline_warns_in_dev() {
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

    async fn writes_session(session: Session) -> Result<Response> {
        // Both `flash` and `put` go through the same write path.
        session.flash(Flash::Info, "you will never see this");
        session.put("user_id", "42");
        Ok((StatusCode::OK, "ok").into_response())
    }

    // NOTE: no pipeline layer — the writes can never be persisted.
    let app = Router::new()
        .route("/writes", get(writes_session))
        .with_state(state);

    for _ in 0..2 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/writes")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    assert!(
        logs.contains("will NOT be persisted"),
        "expected the untracked-write warning, got: {logs}"
    );
    assert!(
        logs.contains("PolicyRouter::browser(router, app.state().clone())"),
        "warning must include the exact fix, got: {logs}"
    );
    // Rate-limited: three writes (flash + put, twice) produce exactly one warning.
    assert_eq!(logs.matches("will NOT be persisted").count(), 1, "{logs}");
}
