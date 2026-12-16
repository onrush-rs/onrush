//! Access-log volume: `/health`/`/metrics` shouldn't spam `info`-level logs on every
//! load-balancer/scraper hit, the way an ordinary route's does.

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use onrush_web::observe::observe;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// A cloneable in-memory `tracing` writer so the test can assert on emitted lines.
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

/// Install a capturing subscriber at `INFO` — the level a production deployment
/// typically runs at. A `debug!`-level line (like `/health`'s) is filtered out here
/// exactly as it would be in a real `RUST_LOG=info` deployment.
fn capture_logs_at_info() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (buffer, guard)
}

#[tokio::test]
async fn health_and_metrics_probes_log_at_debug_not_info() {
    let (buffer, _guard) = capture_logs_at_info();
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(|| async { "" }))
        .route("/posts", get(|| async { "posts" }))
        .layer(axum::middleware::from_fn(observe));

    for path in ["/health", "/metrics", "/posts"] {
        let req = Request::builder().uri(path).body(Body::empty()).unwrap();
        let _ = app.clone().oneshot(req).await.unwrap();
    }

    let logs = buffer.contents();
    // An ordinary route's access line is visible at INFO... (`path` is a `%`-Display
    // field, so tracing_subscriber's text formatter renders it bare, no quotes.)
    assert!(
        logs.contains("path=/posts"),
        "missing the /posts access log:\n{logs}"
    );
    // ...but the two observability probes are downgraded to DEBUG, so an
    // INFO-level subscriber (a realistic production setting) never sees them —
    // they'd otherwise drown out real traffic on a tight scrape/health-check interval.
    assert!(
        !logs.contains("path=/health"),
        "/health leaked into INFO-level logs:\n{logs}"
    );
    assert!(
        !logs.contains("path=/metrics"),
        "/metrics leaked into INFO-level logs:\n{logs}"
    );
}
