//! Request observability: a per-request id, an access-log span, latency metrics,
//! and the `/health` + `/metrics` endpoints.
//!
//! [`observe`] is applied app-wide by [`Onrush::serve`](crate::Onrush::serve) (via
//! [`Onrush::harden`](crate::Onrush::harden)), so every response carries an
//! `x-request-id` header, every request is timed into the [`metrics`]
//! registry, and one structured access line is logged with the request id (which
//! also tags every log emitted while the handler runs). [`observability_router`]
//! mounts `/health` (a JSON liveness/readiness probe) and `/metrics` (Prometheus).

use axum::extract::State;
use axum::http::{HeaderValue, header::HeaderName};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use tracing::Instrument;

use crate::metrics;
use crate::routes;
use crate::state::AppState;

/// The per-request correlation id, inserted into request extensions and echoed in
/// the `x-request-id` response header.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

const REQUEST_ID_HEADER: &str = "x-request-id";

/// App-wide observability middleware: assign a request id, time the request into
/// the metrics registry, echo the id in a response header, and log one access line.
pub async fn observe(mut req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let start = std::time::Instant::now();
    let method = req.method().clone();
    // The matched route template (`/posts/{id}`), not the raw URL — keeps the
    // per-route metrics bounded by the app's own route table regardless of how many
    // distinct paths a client probes. Absent only when the fallback answered (no
    // route matched); `metrics::record_request` folds that case into one shared
    // bucket. Mirrors `middleware::pipeline_coverage_guard`'s identical extraction.
    let matched_route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|m| m.as_str().to_string());
    let path = matched_route.as_deref().unwrap_or("(fallback)").to_string();

    // A client may supply its own correlation id; otherwise mint one.
    let request_id = req
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 200
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .map(|s| s.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    req.extensions_mut().insert(RequestId(request_id.clone()));

    // Tag every log emitted during the handler with the request id.
    let span = tracing::info_span!("request", request_id = %request_id);

    // With OpenTelemetry, join the inbound distributed trace: extract W3C trace context
    // (`traceparent`) from the request headers and make it this span's parent.
    #[cfg(feature = "otel")]
    {
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        let parent = opentelemetry::global::get_text_map_propagator(|prop| {
            prop.extract(&HeaderExtractor(req.headers()))
        });
        // `set_parent` returns `Result<(), SetParentError>` in tracing-opentelemetry 0.33
        // (it's `#[must_use]`); propagation is best-effort, so an unsampled/invalid inbound
        // context is fine to ignore.
        let _ = span.set_parent(parent);
    }

    let mut response = next.run(req).instrument(span).await;

    let status = response.status().as_u16();
    let latency = start.elapsed();
    metrics::record_request(method.as_str(), matched_route.as_deref(), status, latency);

    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }

    // `/health` and `/metrics` are typically hit every few seconds by a load
    // balancer or a Prometheus scraper — logging every one of those at `info` drowns
    // out real request traffic in a busy deployment. Downgrade just those two to
    // `debug` (still visible with `RUST_LOG=onrush_web=debug`, no separate opt-in
    // flag needed); every other route keeps its `info` line unchanged.
    if is_observability_probe(&path) {
        tracing::debug!(
            request_id = %request_id,
            %method,
            path = %path,
            status,
            latency_ms = latency.as_millis() as u64,
            "request"
        );
    } else {
        tracing::info!(
            request_id = %request_id,
            %method,
            path = %path,
            status,
            latency_ms = latency.as_millis() as u64,
            "request"
        );
    }

    response
}

/// `true` for the exact paths [`observability_router`] mounts (`/health`,
/// `/metrics`) — the two endpoints a load balancer or metrics scraper hits on a
/// tight interval. A custom nested mount (e.g. `.nest("/internal", ...)`) isn't
/// matched here; that's an acceptable gap for a volume-reduction heuristic, not a
/// correctness requirement.
fn is_observability_probe(path: &str) -> bool {
    matches!(path, "/health" | "/metrics")
}

/// A `Router` mounting `/health` and `/metrics`. Merge it into your app:
/// `router.merge(onrush_web::observe::observability_router())` (or use
/// [`RouterExt::observability`](crate::router::RouterExt::observability)).
pub fn observability_router() -> Router<AppState> {
    routes::register("GET", "/health", "observability", "health probe");
    routes::register("GET", "/metrics", "observability", "prometheus metrics");
    Router::new()
        .route("/health", get(health_handler))
        .route("/metrics", get(metrics_handler))
}

/// `GET /health` — minimal public JSON liveness: `{"status":"ok"}`.
pub async fn health_handler() -> Response {
    Json(serde_json::json!({ "status": "ok" })).into_response()
}

/// Explicit production opt-in for metrics; protect the route with operator authentication.
#[derive(Clone, Copy, Debug)]
pub struct AllowMetricsInProduction;

/// Reads W3C trace-context headers (`traceparent`/`tracestate`) off a request so the
/// OpenTelemetry propagator can rebuild the parent span context.
#[cfg(feature = "otel")]
struct HeaderExtractor<'a>(&'a axum::http::HeaderMap);

#[cfg(feature = "otel")]
impl opentelemetry::propagation::Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

#[cfg(all(test, feature = "otel"))]
mod otel_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    #[tokio::test]
    async fn observe_accepts_inbound_traceparent() {
        // The propagation path (extract → set_parent) must not panic when a request carries
        // W3C trace context, and the request id is still emitted.
        let app = Router::new()
            .route("/h", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(observe));
        let req = Request::builder()
            .uri("/h")
            .header(
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            )
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key("x-request-id"));
    }
}

/// `GET /metrics` — the Prometheus text exposition of the request metrics.
pub async fn metrics_handler(
    _: crate::dev_hosts::AllowedDevHost,
    State(state): State<AppState>,
) -> Response {
    if !state.is_dev() && state.get::<AllowMetricsInProduction>().is_none() {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        state.prometheus(),
    )
        .into_response()
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn request_ids_cannot_forge_log_fields() {
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(observe));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("x-request-id", "ok status=500 actor=admin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let id = response
            .headers()
            .get("x-request-id")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!id.contains(' '));
        assert!(!id.contains('='));
    }

    #[tokio::test]
    async fn health_exposes_only_liveness() {
        let response = health_handler().await;
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value, serde_json::json!({"status": "ok"}));
    }
}
