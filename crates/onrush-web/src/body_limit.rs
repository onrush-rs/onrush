//! Streaming request limits for raw bodies and extractors alike.
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
};
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::Limited;
use onrush_core::error::{ErrorKind, PendingErrorPage};
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

struct CappedBody {
    body: Pin<Box<Limited<Body>>>,
    exceeded: Arc<AtomicBool>,
}
impl HttpBody for CappedBody {
    type Data = axum::body::Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let frame = self.body.as_mut().poll_frame(cx);
        if let Poll::Ready(Some(Err(ref error))) = frame
            && error.is::<http_body_util::LengthLimitError>()
        {
            self.exceeded.store(true, Ordering::Relaxed);
        }
        frame
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

/// The `413`, drawn by the error-page renderer.
fn too_large() -> Response {
    crate::error::pending_response(PendingErrorPage::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        ErrorKind::PayloadTooLarge,
        "body_too_large",
        "The request body is too large.",
    ))
}

/// Cap reads regardless of extractor choice. Declared oversize is rejected before
/// dispatch; overflow read before the handler returns becomes 413 even if the
/// handler maps its body error. A body forwarded into the response still stops
/// at the cap, but committed response headers cannot be changed afterward.
/// Side effects performed before reading a streaming body cannot be rolled back.
pub async fn limit(State(max): State<usize>, req: Request, next: Next) -> Response {
    if req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > max as u64)
    {
        let mut response = too_large();
        crate::policy_router::stamp_group_format(&req, &mut response);
        // Rejected before dispatch: no handler can have skipped policy here.
        response
            .extensions_mut()
            .insert(crate::middleware::PipelineCovered);
        return response;
    }
    let exceeded = Arc::new(AtomicBool::new(false));
    let (parts, body) = req.into_parts();
    let req = Request::from_parts(
        parts,
        Body::new(CappedBody {
            body: Box::pin(Limited::new(body, max)),
            exceeded: exceeded.clone(),
        }),
    );
    let response = next.run(req).await;
    if exceeded.load(Ordering::Relaxed) {
        let mut rejection = too_large();
        if response
            .extensions()
            .get::<crate::middleware::PipelineCovered>()
            .is_some()
        {
            rejection
                .extensions_mut()
                .insert(crate::middleware::PipelineCovered);
        }
        rejection
    } else {
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware::from_fn_with_state, routing::post};
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/",
                post(|body: axum::body::Bytes| async move { body.len().to_string() }),
            )
            .layer(from_fn_with_state(8usize, limit))
    }

    #[tokio::test]
    async fn both_413_branches_are_pending_pages() {
        // Declared length over the cap: rejected before dispatch, marked as covered.
        let declared = app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::CONTENT_LENGTH, "64")
                    .body(Body::from("x".repeat(64)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(declared.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(declared.extensions().get::<PendingErrorPage>().is_some());
        assert!(
            declared
                .extensions()
                .get::<crate::middleware::PipelineCovered>()
                .is_some()
        );

        // Overflow while streaming: the handler's own rejection is replaced.
        let streamed = app()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .body(Body::from_stream(tokio_stream::iter((0..4).map(|_| {
                        Ok::<_, std::io::Error>(axum::body::Bytes::from("0123456789"))
                    }))))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(streamed.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let pending = streamed.extensions().get::<PendingErrorPage>().unwrap();
        assert_eq!(pending.kind, ErrorKind::PayloadTooLarge);
        assert_eq!(pending.key, "body_too_large");
    }
}
