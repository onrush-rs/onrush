//! Background-service lifecycle: services start in registration order after boot,
//! stop in reverse order after the HTTP drain, each under a deadline; nothing starts
//! under `Environment::Test` unless asked, and `final_router` never starts any.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use onrush_core::service::{BoxFuture, RunningService, Service};
use onrush_core::{Config, Environment};
use onrush_orm::Repo;
use onrush_web::Onrush;
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};

type Log = Arc<Mutex<Vec<String>>>;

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

fn record(log: &Log, what: impl Into<String>) {
    log.lock().unwrap().push(what.into());
}

/// A fake service. `hang_on_shutdown` ignores its deadline entirely.
struct Fake {
    name: &'static str,
    log: Log,
    fail_start: bool,
    hang_on_shutdown: bool,
}

struct FakeRunning {
    name: &'static str,
    log: Log,
    hang: bool,
}

fn fake(name: &'static str, log: &Log) -> Fake {
    Fake {
        name,
        log: log.clone(),
        fail_start: false,
        hang_on_shutdown: false,
    }
}

impl Service for Fake {
    fn name(&self) -> &str {
        self.name
    }
    fn start(self: Box<Self>) -> BoxFuture<'static, onrush_core::Result<Box<dyn RunningService>>> {
        Box::pin(async move {
            if self.fail_start {
                record(&self.log, format!("start-failed {}", self.name));
                return Err(onrush_core::Error::internal("boom"));
            }
            record(&self.log, format!("start {}", self.name));
            Ok(Box::new(FakeRunning {
                name: self.name,
                log: self.log,
                hang: self.hang_on_shutdown,
            }) as Box<dyn RunningService>)
        })
    }
}

impl RunningService for FakeRunning {
    fn shutdown(self: Box<Self>, _deadline: Duration) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            if self.hang {
                std::future::pending::<()>().await;
            }
            record(&self.log, format!("stop {}", self.name));
        })
    }
}

async fn app(environment: Environment) -> Onrush {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let mut config = Config::for_test();
    config.environment = environment;
    Onrush::new(config, repo).shutdown_grace(Duration::from_secs(1))
}

/// Serve `app` and stop it right away; returns `serve`'s result.
async fn serve_once(app: Onrush) -> onrush_core::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        app.serve_on(listener, Router::new(), |r| r, async move {
            let _ = rx.await;
        })
        .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = tx.send(());
    handle.await.unwrap()
}

#[tokio::test]
async fn services_start_in_order_and_stop_in_reverse() {
    let log = Log::default();
    let app = app(Environment::Development)
        .await
        .service(fake("a", &log))
        .service(fake("b", &log))
        .service(fake("c", &log));
    serve_once(app).await.unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        [
            "start a", "start b", "start c", "stop c", "stop b", "stop a"
        ]
    );
}

#[tokio::test]
async fn a_service_that_ignores_its_deadline_is_abandoned_and_the_rest_still_stop() {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let log = Log::default();
    let mut stuck = fake("stuck", &log);
    stuck.hang_on_shutdown = true;
    let grace = Duration::from_millis(300);
    let app = app(Environment::Development)
        .await
        .service_grace(grace)
        .service(fake("first", &log))
        .service(stuck);
    let began = Instant::now();
    tokio::time::timeout(Duration::from_secs(20), serve_once(app))
        .await
        .expect("a hung shutdown must not hold serve open")
        .unwrap();
    // `serve_once` spends 150 ms before the signal; the hung service then costs its
    // full grace (lower bound: it really was given the deadline, not cut early).
    assert!(
        began.elapsed() >= grace,
        "abandoned before its grace: {:?}",
        began.elapsed()
    );
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(
        *log.lock().unwrap(),
        ["start first", "start stuck", "stop first"]
    );
    let logs = buffer.contents();
    assert!(
        logs.contains("did not stop within its deadline") && logs.contains("stuck"),
        "the abandoned service is logged at WARN, got: {logs}"
    );
}

#[tokio::test]
async fn a_failed_start_stops_the_ones_already_running_and_fails_serve() {
    let log = Log::default();
    let mut bad = fake("bad", &log);
    bad.fail_start = true;
    let app = app(Environment::Development)
        .await
        .service(fake("ok", &log))
        .service(bad)
        .service(fake("never", &log));
    let err = serve_once(app).await.unwrap_err();
    assert!(err.to_string().contains("bad"), "{err}");
    assert_eq!(
        *log.lock().unwrap(),
        ["start ok", "start-failed bad", "stop ok"]
    );
}

#[tokio::test]
async fn nothing_starts_under_the_test_environment_unless_asked() {
    let log = Log::default();
    let quiet = app(Environment::Test).await.service(fake("a", &log));
    serve_once(quiet).await.unwrap();
    assert!(log.lock().unwrap().is_empty());

    let opted_in = app(Environment::Test)
        .await
        .service(fake("a", &log))
        .start_services();
    serve_once(opted_in).await.unwrap();
    assert_eq!(*log.lock().unwrap(), ["start a", "stop a"]);
}

#[tokio::test]
async fn final_router_never_starts_services() {
    let log = Log::default();
    let app = app(Environment::Development)
        .await
        .service(fake("a", &log))
        .start_services();
    let _router = app.final_router(Router::new()).await.unwrap();
    assert!(log.lock().unwrap().is_empty());
}

/// Services stop only after the HTTP drain: a request in flight when the signal fires
/// still completes, and the service records its stop after the handler finished.
#[tokio::test]
async fn services_stop_only_after_the_http_drain() {
    let log = Log::default();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let slow = {
        let (log, entered, release) = (log.clone(), entered.clone(), release.clone());
        get(move || {
            let (log, entered, release) = (log.clone(), entered.clone(), release.clone());
            async move {
                entered.notify_one();
                release.notified().await;
                record(&log, "handled");
                "done"
            }
        })
    };
    let app = app(Environment::Development)
        .await
        .shutdown_grace(Duration::from_secs(10))
        .service(fake("svc", &log));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        app.serve_on(
            listener,
            Router::new().route("/slow", slow),
            |r| r,
            async move {
                let _ = rx.await;
            },
        )
        .await
    });

    let client = tokio::spawn(reqwest::get(format!("http://{addr}/slow")));
    entered.notified().await;
    tx.send(()).unwrap();
    // The signal has fired, the request is still in flight: the service must still run.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*log.lock().unwrap(), ["start svc"]);
    release.notify_one();

    let response = client.await.unwrap().unwrap();
    assert_eq!(response.text().await.unwrap(), "done");
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("serve returns after the drain")
        .unwrap()
        .unwrap();
    assert_eq!(*log.lock().unwrap(), ["start svc", "handled", "stop svc"]);
}

/// A `start` that never finishes (a cluster node waiting on the network) must not make
/// the process ignore the shutdown signal; what already started is stopped in reverse.
#[tokio::test]
async fn the_signal_interrupts_a_start_that_hangs() {
    struct Hangs;
    impl Service for Hangs {
        fn name(&self) -> &str {
            "hangs"
        }
        fn start(
            self: Box<Self>,
        ) -> BoxFuture<'static, onrush_core::Result<Box<dyn RunningService>>> {
            Box::pin(std::future::pending())
        }
    }
    let log = Log::default();
    let app = app(Environment::Development)
        .await
        .service(fake("early", &log))
        .service(Hangs)
        .service(fake("never", &log));
    tokio::time::timeout(Duration::from_secs(10), serve_once(app))
        .await
        .expect("serve ignored the signal while a service was starting")
        .unwrap();
    assert_eq!(*log.lock().unwrap(), ["start early", "stop early"]);
}

#[tokio::test]
async fn a_disabled_service_is_skipped() {
    struct Off;
    impl Service for Off {
        fn name(&self) -> &str {
            "off"
        }
        fn enabled(&self) -> bool {
            false
        }
        fn start(
            self: Box<Self>,
        ) -> BoxFuture<'static, onrush_core::Result<Box<dyn RunningService>>> {
            panic!("a disabled service must not start")
        }
    }
    let app = app(Environment::Development).await.service(Off);
    serve_once(app).await.unwrap();
}

fn capture_info() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    (buffer, guard)
}

#[tokio::test]
async fn services_that_will_never_start_are_logged_by_name_of_the_remedy() {
    let (buffer, _guard) = capture_info();
    let log = Log::default();
    let _router = app(Environment::Development)
        .await
        .service(fake("a", &log))
        .final_router(Router::new())
        .await
        .unwrap();
    let logs = buffer.contents();
    assert!(
        logs.contains("final_router never starts") && logs.contains("serve"),
        "{logs}"
    );

    let (buffer, _guard) = capture_info();
    serve_once(app(Environment::Test).await.service(fake("a", &log)))
        .await
        .unwrap();
    assert!(
        buffer.contents().contains("start_services()"),
        "{}",
        buffer.contents()
    );
}
