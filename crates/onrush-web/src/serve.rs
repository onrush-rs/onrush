//! The bounded graceful drain behind [`Onrush::serve`](crate::Onrush::serve).
//!
//! `axum::serve(..).with_graceful_shutdown(..)` waits for *every* open connection to
//! finish, with no upper bound. One stuck handler (or one stream nobody told to end)
//! keeps the process alive until the orchestrator's kill timeout cuts it off, mid
//! response, with nothing logged. [`run`] puts a budget on the wait: once the shutdown
//! signal fires it flips the [`Shutdown`](crate::Shutdown) token (so well-behaved
//! streams end), then gives the remaining connections `grace` to finish and gives up
//! on the rest, saying how many it cut off.
//!
//! "Cut off" is literal. axum runs every connection in its own detached task, so merely
//! dropping the serve future would leave those handlers running (and answering) after
//! `serve` returned, while the caller moves on to drain jobs or services. So the grace
//! expiry also flips a hard-stop flag every request future is raced against: a request
//! still running is dropped (its side effects stop at its next `.await`) and answered
//! `503` with `Connection: close`; a response body still streaming is aborted.

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use axum::serve::IncomingStream;
use axum::{Extension, Router};
use http_body::{Frame, SizeHint};
use onrush_core::Context as _;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::Layer;
use tower::Service;

use crate::state::AppState;

/// Serve `app` on `listener` until `signal` resolves, then drain for at most `grace`.
pub(crate) async fn run(
    listener: TcpListener,
    app: Router,
    state: AppState,
    grace: Duration,
    signal: impl Future<Output = ()> + Send + 'static,
) -> onrush_core::Result<()> {
    let open = Arc::new(AtomicUsize::new(0));
    let (stop_tx, stop_rx) = watch::channel(false);
    let make = CountConnections {
        app,
        open: open.clone(),
        stop: stop_rx,
    };
    let token = state.shutdown();
    let serve =
        axum::serve(listener, make).with_graceful_shutdown(async move { token.requested().await });
    let serve = std::future::IntoFuture::into_future(serve);
    tokio::pin!(serve, signal);
    // Every route to shutdown gets the grace bound: the caller's signal, or the token
    // flipped some other way (`AppState::request_shutdown`).
    let requested = {
        let token = state.shutdown();
        async move {
            tokio::select! {
                () = &mut signal => {}
                () = token.requested() => {}
            }
        }
    };
    tokio::pin!(requested);

    tokio::select! {
        // Ended without being asked to (the accept loop failed).
        result = &mut serve => result.context("server error"),
        () = &mut requested => {
            state.request_shutdown();
            match tokio::time::timeout(grace, &mut serve).await {
                Ok(result) => result.context("server error"),
                Err(_) => {
                    let cut_off = open.load(Ordering::Relaxed);
                    // Cancel what is still running: handlers are dropped, bodies abort.
                    let _ = stop_tx.send(true);
                    tracing::warn!(
                        grace_ms = grace.as_millis() as u64,
                        dropped_connections = cut_off,
                        "shutdown grace period elapsed; cutting off connections still in flight \
                         (raise Onrush::shutdown_grace or RUSH_SHUTDOWN_GRACE to wait longer)"
                    );
                    // Give the cancelled connections a moment to write their 503 and close,
                    // so nothing of theirs is still running when `serve` returns.
                    let settle = tokio::time::Instant::now() + HARD_STOP_SETTLE;
                    while open.load(Ordering::Relaxed) > 0 && tokio::time::Instant::now() < settle
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(())
                }
            }
        }
    }
}

/// How long [`run`] waits, after the hard stop, for cancelled connections to close.
const HARD_STOP_SETTLE: Duration = Duration::from_millis(500);

/// Counts live connections: a guard rides in each connection's service, which hyper
/// drops when the connection ends. (An upgraded WebSocket is no longer an HTTP
/// connection, so it is not counted; those loops end through the shutdown token.)
#[derive(Clone)]
struct CountConnections {
    app: Router,
    open: Arc<AtomicUsize>,
    stop: watch::Receiver<bool>,
}

struct ConnGuard(Arc<AtomicUsize>);

impl ConnGuard {
    fn new(open: &Arc<AtomicUsize>) -> Arc<Self> {
        open.fetch_add(1, Ordering::Relaxed);
        Arc::new(ConnGuard(open.clone()))
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Counted<S> {
    inner: S,
    stop: watch::Receiver<bool>,
    _guard: Arc<ConnGuard>,
}

/// Resolves once the hard stop has been flipped (or its sender is gone).
async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

impl<S, B> Service<Request<B>> for Counted<S>
where
    S: Service<Request<B>, Response = Response<Body>>,
    S::Future: Send + 'static,
    S::Error: 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        let fut = self.inner.call(req);
        let stop = self.stop.clone();
        Box::pin(async move {
            tokio::select! {
                biased;
                () = stopped(stop.clone()) => Ok(unavailable()),
                res = fut => res.map(|res| res.map(|body| {
                    Body::new(StopBody { inner: body, stopped: Some(Box::pin(stopped(stop))) })
                })),
            }
        })
    }
}

/// The answer to a request cancelled by the hard stop.
fn unavailable() -> Response<Body> {
    let mut res = Response::new(Body::from("server is shutting down"));
    *res.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    res.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
}

/// A response body that errors out (aborting the connection) once the hard stop fires.
struct StopBody {
    inner: Body,
    /// Taken once it resolves: polling a finished `async fn` future again would panic.
    stopped: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl http_body::Body for StopBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        if let Some(stopped) = self.stopped.as_mut() {
            if stopped.as_mut().poll(cx).is_ready() {
                self.stopped = None;
                self.inner = Body::empty();
                return Poll::Ready(Some(Err(axum::Error::new("server shutting down"))));
            }
        } else {
            // Already errored once: the body is over.
            return Poll::Ready(None);
        }
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl<'a> Service<IncomingStream<'a, TcpListener>> for CountConnections {
    type Response = Counted<<Extension<ConnectInfo<SocketAddr>> as Layer<Router>>::Service>;
    type Error = Infallible;
    type Future = std::future::Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, stream: IncomingStream<'a, TcpListener>) -> Self::Future {
        // What `into_make_service_with_connect_info` does, plus the counting guard.
        let peer = SocketAddr::connect_info(stream);
        std::future::ready(Ok(Counted {
            inner: Extension(ConnectInfo(peer)).layer(self.app.clone()),
            stop: self.stop.clone(),
            _guard: ConnGuard::new(&self.open),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn stop_body_errors_once_then_ends_instead_of_panicking() {
        let (tx, rx) = watch::channel(true);
        let mut body = StopBody {
            inner: Body::from("never read"),
            stopped: Some(Box::pin(stopped(rx))),
        };
        let first = body.frame().await.expect("a frame");
        assert!(first.is_err(), "the hard stop aborts the body");
        // A caller polling past the error must not resume the finished future.
        assert!(body.frame().await.is_none());
        assert!(body.frame().await.is_none());
        drop(tx);
    }
}
