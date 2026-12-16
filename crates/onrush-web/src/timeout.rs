//! Request timeout, applied per policy group: 30 s unless the app opts out.
//!
//! A timeout covers the time until the handler *returns its response*: the head
//! of an SSE or upgraded WebSocket response is returned immediately, so those
//! are unaffected once their headers are out. It does not bound reading request
//! headers (that needs a fronting proxy) nor the streaming of a response body.
//!
//! On expiry the handler future is dropped at its current `.await`, so writes
//! made outside a transaction may be half done; keep multi-step writes in one.
use axum::{
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::Response,
};
use onrush_core::error::{ErrorKind, PendingErrorPage};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Request extension inserted by the timeout layer; see [`opt_out`].
#[derive(Clone)]
pub struct TimeoutOptOut(Arc<AtomicBool>);

/// Disarm the request timeout for this request, from inside a handler or inner
/// layer. A no-op when the request's group has no timeout. Used by routes that
/// legitimately run long (MCP tool calls) but are mounted as a plain `Router`.
pub fn opt_out<B>(req: &axum::http::Request<B>) {
    if let Some(flag) = req.extensions().get::<TimeoutOptOut>() {
        flag.0.store(true, Ordering::Relaxed);
    }
}

/// Extractor form of [`opt_out`]: put it **before** a body extractor (`Conn`, `FormData`,
/// `Multipart`) in a handler's arguments to exempt an upload route from the request
/// timeout, because the timeout covers the time the body takes to arrive and an
/// extractor runs before the handler body can call [`opt_out`]. The route is then
/// bounded only by its body limit. A no-op when the group has no timeout.
///
/// ```ignore
/// async fn upload_cover(_: timeout::Exempt, conn: Conn) -> Result<Response> { /* .. */ }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Exempt;

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Exempt {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        if let Some(flag) = parts.extensions.get::<TimeoutOptOut>() {
            flag.0.store(true, Ordering::Relaxed);
        }
        Ok(Exempt)
    }
}

/// Middleware form of [`opt_out`]: `router.layer(from_fn(timeout::disarm))`.
pub async fn disarm(req: Request, next: Next) -> Response {
    opt_out(&req);
    next.run(req).await
}

const ACCEPTED: &str = "expected a whole number with an optional `ms`, `s` (default) or `m` suffix \
    (`30`, `30s`, `250ms`, `2m`), or `0`/`off`/`none` to disable";

/// The request timeout every route group gets unless the app sets another
/// ([`Onrush::request_timeout`](crate::Onrush::request_timeout), `RUSH_REQUEST_TIMEOUT`,
/// [`PolicyRouter::timeout`](crate::PolicyRouter::timeout)) or opts out
/// (`request_timeout(None)`, `RUSH_REQUEST_TIMEOUT=0`, `PolicyRouter::no_timeout`).
/// The MCP endpoint is always exempt.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Parse `RUSH_REQUEST_TIMEOUT`. Unset or empty means [`DEFAULT_REQUEST_TIMEOUT`];
/// `0`/`off`/`none` disable the timeout; otherwise a whole number with an optional
/// `ms`, `s` (default) or `m` suffix.
pub(crate) fn parse_request_timeout(raw: Option<&str>) -> Result<Option<Duration>, String> {
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(Some(DEFAULT_REQUEST_TIMEOUT));
    };
    let lower = raw.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none") {
        return Ok(None);
    }
    let (digits, unit_ms) = if let Some(n) = lower.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, 60_000)
    } else if let Some(n) = lower.strip_suffix('s') {
        (n, 1_000)
    } else {
        (lower.as_str(), 1_000)
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("invalid RUSH_REQUEST_TIMEOUT {raw:?}: {ACCEPTED}"))?;
    Ok((n > 0).then(|| Duration::from_millis(n.saturating_mul(unit_ms))))
}

fn timed_out() -> Response {
    let mut response = crate::error::pending_response(
        PendingErrorPage::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorKind::Timeout,
            "request_timeout",
            "The request took too long to complete. Please try again.",
        )
        .retry_after(Duration::from_secs(1)),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    // A framework rejection keeps the marker (as `body_limit` does): every
    // `PolicyRouter` group is certified, and this layer sits outside its
    // pipeline, so without it `pipeline_coverage_guard` would log a false
    // "CSRF is NOT enforced" error for a timed-out POST.
    response
        .extensions_mut()
        .insert(crate::middleware::PipelineCovered);
    response
}

/// The limit [`enforce`] armed for this request; lets a test prove which timeout a
/// route actually got (the 30 s default cannot be waited out).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveTimeout(pub(crate) Duration);

/// Run the rest of the stack for at most `limit`, unless a layer opted out.
pub(crate) async fn enforce(
    State(limit): State<Duration>,
    mut req: Request,
    next: Next,
) -> Response {
    let flag = Arc::new(AtomicBool::new(false));
    let (method, path) = (req.method().clone(), req.uri().path().to_owned());
    let group = req
        .extensions()
        .get::<crate::policy_router::GroupJson>()
        .copied();
    req.extensions_mut().insert(TimeoutOptOut(flag.clone()));
    req.extensions_mut().insert(EffectiveTimeout(limit));
    let fut = next.run(req);
    tokio::pin!(fut);
    let sleep = tokio::time::sleep(limit);
    tokio::pin!(sleep);
    tokio::select! {
        response = &mut fut => response,
        () = &mut sleep => {
            if flag.load(Ordering::Relaxed) {
                fut.await
            } else {
                tracing::warn!(%method, %path, ?limit, "request timed out");
                let mut response = timed_out();
                if let Some(group) = group {
                    response.extensions_mut().insert(group);
                }
                response
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_lists_the_accepted_forms() {
        let e = parse_request_timeout(Some("soon")).unwrap_err();
        assert!(
            e.contains("soon") && e.contains("250ms") && e.contains("off"),
            "{e}"
        );
    }

    #[test]
    fn the_default_is_thirty_seconds_and_zero_opts_out() {
        assert_eq!(DEFAULT_REQUEST_TIMEOUT, Duration::from_secs(30));
        assert_eq!(
            parse_request_timeout(None),
            Ok(Some(Duration::from_secs(30)))
        );
        for off in ["0", "off", "none", "OFF"] {
            assert_eq!(parse_request_timeout(Some(off)), Ok(None), "{off}");
        }
    }

    #[test]
    fn parser_accepts_units_and_disables() {
        let p = parse_request_timeout;
        assert_eq!(p(None), Ok(Some(DEFAULT_REQUEST_TIMEOUT)));
        assert_eq!(p(Some("  ")), Ok(Some(Duration::from_secs(30))));
        assert_eq!(p(Some("0")), Ok(None));
        assert_eq!(p(Some("off")), Ok(None));
        assert_eq!(p(Some("30")), Ok(Some(Duration::from_secs(30))));
        assert_eq!(p(Some(" 30s ")), Ok(Some(Duration::from_secs(30))));
        assert_eq!(p(Some("250ms")), Ok(Some(Duration::from_millis(250))));
        assert_eq!(p(Some("2m")), Ok(Some(Duration::from_secs(120))));
        assert!(p(Some("soon")).is_err());
        assert!(p(Some("-1")).is_err());
    }

    #[tokio::test]
    async fn a_timed_out_post_stays_pipeline_covered() {
        use axum::{Router, body::Body, middleware::from_fn_with_state, routing::post};
        use tower::ServiceExt;
        let app = Router::new()
            .route(
                "/p",
                post(|| async {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    "done"
                }),
            )
            .layer(from_fn_with_state(Duration::from_millis(50), enforce));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/p")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            response
                .extensions()
                .get::<crate::middleware::PipelineCovered>()
                .is_some()
        );
    }
}
