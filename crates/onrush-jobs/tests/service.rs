#![cfg(feature = "dashboard")]
//! A `JobRunner` registered with `Onrush::service` starts with `serve_on` and
//! drains its in-flight job when the shutdown signal fires.

use std::time::{Duration, Instant};

use onrush_core::{Config, Environment};
use onrush_jobs::{Job, JobContext, JobRunner};
use onrush_orm::Repo;
use onrush_web::Onrush;
use onrush_web::axum::Router;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Serialize, Deserialize)]
struct Slow;

impl Job for Slow {
    const NAME: &'static str = "service_slow";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok(())
    }
}

/// Collects the `message` of every WARN-or-worse event on the thread that installs it
/// (a hand-rolled `Subscriber`: this crate has no `tracing-subscriber` dev-dependency).
#[derive(Clone, Default)]
struct Warnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl Warnings {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(visitor.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

async fn eventually(what: &str, mut cond: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn run(environment: Environment, opt_in: bool) -> (u64, u64, u64) {
    let dir = onrush_test::unique_temp_dir("jobs-service");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("jobs.sqlite").display());
    let repo = Repo::builder().connect(&url).await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    onrush_jobs::enqueue(&repo, Slow).await.unwrap();

    let mut config = Config::for_test();
    config.environment = environment;
    let runner = JobRunner::new(repo.clone())
        .register::<Slow>()
        .poll_interval(Duration::from_millis(10));
    let mut app = Onrush::new(config, repo.clone())
        .shutdown_grace(Duration::from_secs(1))
        .service(runner);
    if opt_in {
        app = app.start_services();
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        app.serve_on(listener, Router::new(), |r| r, async move {
            let _ = rx.await;
        })
        .await
    });

    if environment.is_test() && !opt_in {
        tokio::time::sleep(Duration::from_millis(300)).await;
    } else {
        eventually("the job to be claimed", async || {
            onrush_jobs::stats(&repo).await.unwrap().running == 1
        })
        .await;
    }
    // Stop mid-flight: serve must not return before the runner has drained.
    let _ = tx.send(());
    server.await.unwrap().unwrap();
    let stats = onrush_jobs::stats(&repo).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (stats.completed, stats.running, stats.pending())
}

#[tokio::test]
async fn serve_starts_the_runner_and_drains_it_on_the_signal() {
    let (completed, running, _) = run(Environment::Development, false).await;
    assert_eq!(
        completed, 1,
        "the in-flight job finished before serve returned"
    );
    assert_eq!(running, 0);
}

#[tokio::test]
async fn the_runner_does_not_start_under_the_test_environment() {
    let (completed, running, pending) = run(Environment::Test, false).await;
    assert_eq!((completed, running, pending), (0, 0, 1));
}

#[tokio::test]
async fn start_services_opts_a_test_app_in() {
    let (completed, running, _) = run(Environment::Test, true).await;
    assert_eq!((completed, running), (1, 0));
}

#[derive(Serialize, Deserialize)]
struct Hang;

impl Job for Hang {
    const NAME: &'static str = "service_hang";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        std::future::pending::<()>().await;
        Ok(())
    }
}

/// `RunningService::shutdown` hands the service deadline to `shutdown_timeout`: a job
/// that outlives it is aborted (its row stays `running` for the reaper) and `serve`
/// returns within grace + slack, rather than waiting on the job forever.
#[tokio::test]
async fn a_job_that_outlives_the_service_grace_is_aborted_and_serve_returns() {
    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let dir = onrush_test::unique_temp_dir("jobs-service-hang");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("jobs.sqlite").display());
    let repo = Repo::builder().connect(&url).await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    onrush_jobs::enqueue(&repo, Hang).await.unwrap();

    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let grace = Duration::from_millis(300);
    let runner = JobRunner::new(repo.clone())
        .register::<Hang>()
        .poll_interval(Duration::from_millis(10));
    let app = Onrush::new(config, repo.clone())
        .shutdown_grace(Duration::from_secs(1))
        .service_grace(grace)
        .service(runner);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        app.serve_on(listener, Router::new(), |r| r, async move {
            let _ = rx.await;
        })
        .await
    });
    eventually("the job to be claimed", async || {
        onrush_jobs::stats(&repo).await.unwrap().running == 1
    })
    .await;

    let began = Instant::now();
    let _ = tx.send(());
    // Slack: the server waits at most grace + 0.5 s for the service to report back.
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("serve waited on a job past the service grace")
        .unwrap()
        .unwrap();
    let elapsed = began.elapsed();
    assert!(elapsed >= grace, "did not wait out the grace: {elapsed:?}");
    assert!(elapsed < grace + Duration::from_secs(3), "{elapsed:?}");
    let stats = onrush_jobs::stats(&repo).await.unwrap();
    assert_eq!((stats.running, stats.completed), (1, 0));
    // The runner itself honoured the deadline (so `shutdown` passed it to
    // `shutdown_timeout`); serve's outer timer did not have to abandon it.
    let logged = warnings.all();
    assert!(
        logged
            .iter()
            .any(|m| m.contains("job runner shutdown timed out")),
        "runner did not time out on its own deadline: {logged:?}"
    );
    assert!(
        !logged
            .iter()
            .any(|m| m.contains("did not stop within its deadline")),
        "serve abandoned the runner: {logged:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
