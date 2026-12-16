#![cfg(feature = "dashboard")]
//! A job reaches the managed values of its app through `JobContext::get`: through the runner
//! that `Onrush::service` starts, and through a runner that a test drains.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use onrush_core::service::{Service, StateHandle, StateLookup};
use onrush_core::{Config, Environment};
use onrush_jobs::testing::drain;
use onrush_jobs::{Job, JobContext, JobRunner};
use onrush_orm::Repo;
use onrush_web::Onrush;
use onrush_web::axum::Router;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;

/// A value that the app manages.
struct Greeting(&'static str);

/// Another type that the app did not manage.
struct Unmanaged;

/// A state without the web layer: one value, found by type.
struct Bare(HashMap<TypeId, Box<dyn Any + Send + Sync>>);

impl Bare {
    fn with_greeting(text: &'static str) -> StateHandle {
        let mut map: HashMap<TypeId, Box<dyn Any + Send + Sync>> = HashMap::new();
        map.insert(TypeId::of::<Greeting>(), Box::new(Greeting(text)));
        StateHandle::new(Bare(map))
    }
}

impl StateLookup for Bare {
    fn lookup(&self, id: TypeId) -> Option<&(dyn Any + Send + Sync)> {
        self.0.get(&id).map(|boxed| &**boxed)
    }
}

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn seen() -> Vec<String> {
    SEEN.lock().unwrap().clone()
}

#[derive(Serialize, Deserialize)]
struct Greet {
    tag: String,
}

impl Job for Greet {
    const NAME: &'static str = "state_greet";
    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        let greeting = ctx.get::<Greeting>()?;
        SEEN.lock()
            .unwrap()
            .push(format!("{}:{}", self.tag, greeting.0));
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct NeedsUnmanaged;

impl Job for NeedsUnmanaged {
    const NAME: &'static str = "state_unmanaged";
    const MAX_ATTEMPTS: u32 = 1;
    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        let _ = ctx.get::<Unmanaged>()?;
        Ok(())
    }
}

async fn file_repo(tag: &str) -> (Repo, std::path::PathBuf) {
    let dir = onrush_test::unique_temp_dir(tag);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .connect(&format!("sqlite:{}", dir.join("jobs.sqlite").display()))
        .await
        .unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    (repo, dir)
}

#[tokio::test]
async fn drain_gives_the_job_the_state_of_its_runner() {
    let (repo, dir) = file_repo("jobs-state-drain").await;
    onrush_jobs::enqueue(
        &repo,
        Greet {
            tag: "drain".into(),
        },
    )
    .await
    .unwrap();
    let runner = JobRunner::new(repo.clone())
        .register::<Greet>()
        .state(Bare::with_greeting("hello"));
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!(report.completed, 1);
    assert!(seen().contains(&"drain:hello".to_string()), "{:?}", seen());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_runner_without_state_fails_the_job_with_the_fix() {
    let (repo, dir) = file_repo("jobs-state-none").await;
    onrush_jobs::enqueue(&repo, NeedsUnmanaged).await.unwrap();
    let runner = JobRunner::new(repo.clone()).register::<NeedsUnmanaged>();
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!((report.completed, report.discarded), (0, 1));
    let failed = onrush_jobs::recent_discarded(&repo, 5).await.unwrap();
    let error = failed[0].error.clone().unwrap();
    assert!(
        error.contains("no app state") && error.contains("Onrush::service"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn an_unmanaged_type_is_named_in_the_error() {
    let (repo, dir) = file_repo("jobs-state-unmanaged").await;
    onrush_jobs::enqueue(&repo, NeedsUnmanaged).await.unwrap();
    let runner = JobRunner::new(repo.clone())
        .register::<NeedsUnmanaged>()
        .state(Bare::with_greeting("x"));
    drain(&repo, &runner).await.unwrap();
    let failed = onrush_jobs::recent_discarded(&repo, 5).await.unwrap();
    let error = failed[0].error.clone().unwrap();
    assert!(
        error.contains("Unmanaged") && error.contains("Onrush::manage"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The state that the caller chose stays, when the server offers its own later.
#[tokio::test]
async fn an_explicit_state_wins_over_the_one_that_serve_attaches() {
    let (repo, dir) = file_repo("jobs-state-explicit").await;
    onrush_jobs::enqueue(
        &repo,
        Greet {
            tag: "explicit".into(),
        },
    )
    .await
    .unwrap();
    let mut runner = JobRunner::new(repo.clone())
        .register::<Greet>()
        .state(Bare::with_greeting("mine"));
    Service::attach_state(&mut runner, Bare::with_greeting("served"));
    drain(&repo, &runner).await.unwrap();
    assert!(
        seen().contains(&"explicit:mine".to_string()),
        "{:?}",
        seen()
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// `Onrush::service(runner)`: no `.state(..)` call, and the job still sees what the app manages.
#[tokio::test]
async fn serve_hands_the_managed_state_to_the_runner() {
    let (repo, dir) = file_repo("jobs-state-serve").await;
    onrush_jobs::enqueue(
        &repo,
        Greet {
            tag: "serve".into(),
        },
    )
    .await
    .unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let runner = JobRunner::new(repo.clone())
        .register::<Greet>()
        .poll_interval(Duration::from_millis(10));
    let app = Onrush::new(config, repo.clone())
        .manage(Greeting("from the app"))
        .service(runner);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe = repo.clone();
    app.serve_on(listener, Router::new(), |r| r, async move {
        for _ in 0..400 {
            if onrush_jobs::stats(&probe).await.unwrap().completed == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        seen().contains(&"serve:from the app".to_string()),
        "{:?}",
        seen()
    );
    let _ = std::fs::remove_dir_all(dir);
}
