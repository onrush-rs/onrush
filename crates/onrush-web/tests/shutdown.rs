//! Bounded graceful shutdown: the shutdown token ends open streams, and a handler
//! that never finishes cannot hold `serve` open past the grace period.
//!
//! Drives `Onrush::serve_on` (a pre-bound listener plus a caller-supplied shutdown
//! future) so no OS signal is involved.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use onrush_core::{Config, Environment};
use onrush_orm::Repo;
use onrush_web::Onrush;
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};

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

async fn app(environment: Environment, grace: Duration) -> Onrush {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let mut config = Config::for_test();
    config.environment = environment;
    Onrush::new(config, repo).shutdown_grace(grace)
}

/// Start `app` serving `router`; returns its address, the trigger, and the join
/// handle yielding `serve`'s result.
async fn start(
    app: Onrush,
    router: Router<onrush_web::AppState>,
) -> (
    std::net::SocketAddr,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<onrush_core::Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        app.serve_on(listener, router, |r| r, async move {
            let _ = rx.await;
        })
        .await
    });
    (addr, tx, handle)
}

#[tokio::test]
async fn dev_reload_stream_ends_with_the_drain_not_the_grace_period() {
    let grace = Duration::from_secs(30);
    let app = app(Environment::Development, grace).await;
    let (addr, trigger, server) = start(app, Router::new()).await;

    let mut sse = reqwest::get(format!("http://{addr}/__rush/dev/reload"))
        .await
        .unwrap();
    assert!(sse.status().is_success());
    let first = sse.chunk().await.unwrap().expect("opening frame");
    assert!(String::from_utf8_lossy(&first).contains("retry"));

    let started = Instant::now();
    trigger.send(()).unwrap();
    // The stream ends (clean EOF), rather than hanging until the grace period. The
    // bounds only have to sit well under the 30 s grace to prove that; they are loose
    // so a loaded CI box does not flake.
    let end = tokio::time::timeout(Duration::from_secs(10), sse.chunk())
        .await
        .expect("SSE stream did not end at shutdown");
    assert!(matches!(end, Ok(None)), "unexpected: {end:?}");
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("serve did not return")
        .unwrap()
        .unwrap();
    // Proves the drain did not wait out the 30 s grace.
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[tokio::test]
async fn a_handler_that_never_finishes_cannot_hold_serve_past_the_grace() {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );

    let entered = Arc::new(Notify::new());
    let hang = {
        let entered = entered.clone();
        get(move || {
            let entered = entered.clone();
            async move {
                entered.notify_one();
                std::future::pending::<&'static str>().await
            }
        })
    };
    let grace = Duration::from_millis(400);
    let app = app(Environment::Test, grace).await;
    let (addr, trigger, server) = start(app, Router::new().route("/hang", hang)).await;

    let client = tokio::spawn(reqwest::get(format!("http://{addr}/hang")));
    entered.notified().await;

    let started = Instant::now();
    trigger.send(()).unwrap();
    // Upper bound (proves the 400 ms grace bounds a handler that never finishes): far
    // above the grace, so scheduler delay cannot trip it.
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("serve ignored the grace period")
        .unwrap()
        .expect("an elapsed grace is a normal exit");
    let elapsed = started.elapsed();
    // Lower bound: serve really waited for the grace before cutting off.
    assert!(elapsed >= grace, "returned before the grace: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    assert!(
        buffer.contents().contains("dropped_connections=1"),
        "log should say what was dropped, got: {}",
        buffer.contents()
    );
    client.abort();
}

#[tokio::test]
async fn a_request_cut_off_by_the_grace_never_runs_its_side_effect() {
    let entered = Arc::new(Notify::new());
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slow = {
        let (entered, done) = (entered.clone(), done.clone());
        get(move || {
            let (entered, done) = (entered.clone(), done.clone());
            async move {
                entered.notify_one();
                tokio::time::sleep(Duration::from_millis(800)).await;
                done.store(true, std::sync::atomic::Ordering::SeqCst);
                "late"
            }
        })
    };
    let app = app(Environment::Test, Duration::from_millis(200)).await;
    let (addr, trigger, server) = start(app, Router::new().route("/slow", slow)).await;
    let client = tokio::spawn(reqwest::get(format!("http://{addr}/slow")));
    entered.notified().await;

    trigger.send(()).unwrap();
    server.await.unwrap().unwrap();
    // The handler would finish 800 ms after it started; this waits a further 900 ms, so
    // a handler left running would have set the flag by now.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !done.load(std::sync::atomic::Ordering::SeqCst),
        "the cut-off handler kept running after serve returned"
    );
    let res = client.await.unwrap().expect("client got a response");
    assert_eq!(res.status(), 503);
}

#[tokio::test]
async fn an_idle_server_returns_immediately_whatever_the_grace() {
    let app = app(Environment::Test, Duration::from_secs(30)).await;
    let (addr, trigger, server) =
        start(app, Router::new().route("/", get(|| async { "ok" }))).await;
    assert_eq!(
        reqwest::get(format!("http://{addr}/"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    trigger.send(()).unwrap();
    // Proves an idle server does not wait out the 30 s grace (bound is far below it).
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("idle serve should drain at once")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn the_token_is_visible_to_handlers_and_to_wrapped_routers() {
    // `serve_with`'s wrapper sees the finished router; the token flips on shutdown.
    let app = app(Environment::Test, Duration::from_secs(5)).await;
    let state = app.state().clone();
    let token = state.shutdown();
    assert!(!token.is_requested());
    let wrapped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let flag = wrapped.clone();
    let server = tokio::spawn(async move {
        app.serve_on(
            listener,
            Router::new(),
            move |r| {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                r
            },
            async move {
                let _ = rx.await;
            },
        )
        .await
    });
    tx.send(()).unwrap();
    server.await.unwrap().unwrap();
    // `wrap` ran before serving began, so it has run once serve has returned.
    assert!(wrapped.load(std::sync::atomic::Ordering::SeqCst));
    assert!(token.is_requested());
}

#[tokio::test]
async fn request_shutdown_from_code_is_bounded_by_the_grace_too() {
    let entered = Arc::new(Notify::new());
    let hang = {
        let entered = entered.clone();
        get(move || {
            let entered = entered.clone();
            async move {
                entered.notify_one();
                std::future::pending::<&'static str>().await
            }
        })
    };
    let app = app(Environment::Test, Duration::from_millis(300)).await;
    let state = app.state().clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        app.serve_on(
            listener,
            Router::new().route("/hang", hang),
            |r| r,
            std::future::pending::<()>(),
        )
        .await
    });
    let client = tokio::spawn(reqwest::get(format!("http://{addr}/hang")));
    entered.notified().await;
    state.request_shutdown();
    // Proves a token flipped from code is bounded by the 300 ms grace too: under the 10 s
    // default grace, so a fallback to the default would fail it, with ~10x headroom for CI.
    tokio::time::timeout(Duration::from_secs(8), server)
        .await
        .expect("serve must return after the grace when the token is flipped from code")
        .unwrap()
        .unwrap();
    client.abort();
}

#[tokio::test]
async fn connect_info_reaches_handlers_and_wrapped_middleware() {
    use axum::extract::{ConnectInfo, Request};
    use axum::middleware::{self, Next};
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let seen_by_middleware = Arc::new(Mutex::new(None::<SocketAddr>));
    let seen = seen_by_middleware.clone();
    let app = app(Environment::Test, Duration::from_secs(5)).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        app.serve_on(
            listener,
            Router::new().route(
                "/peer",
                get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
            ),
            move |r| {
                // A layer added by `wrap` (rate limiting, client attribution) sits outside
                // the final router and must still see the peer address.
                r.layer(middleware::from_fn(move |req: Request, next: Next| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = req
                            .extensions()
                            .get::<ConnectInfo<SocketAddr>>()
                            .map(|c| c.0);
                        next.run(req).await
                    }
                }))
            },
            async move {
                let _ = rx.await;
            },
        )
        .await
    });

    // A raw socket, so the client's own address is known.
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    let local = conn.local_addr().unwrap();
    conn.write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = String::new();
    conn.read_to_string(&mut raw).await.unwrap();
    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
    assert!(
        raw.trim_end().ends_with(&local.to_string()),
        "handler should see {local}, got: {raw}"
    );
    assert_eq!(*seen_by_middleware.lock().unwrap(), Some(local));

    tx.send(()).unwrap();
    server.await.unwrap().unwrap();
}
