#![cfg(feature = "jobs")]
//! `deliver_later`: the worker delivers through the `Mailer` that its own runner's app manages,
//! so two apps in one process never share a transport.

use std::any::{Any, TypeId};
use std::collections::HashMap;

use onrush_core::service::{StateHandle, StateLookup};
use onrush_jobs::JobRunner;
use onrush_jobs::testing::{drain, enqueued};
use onrush_mailer::{Email, EmailJob, Mailer, MemoryAdapter};
use onrush_orm::Repo;

/// The app state of a test: one managed `Mailer`.
struct Managed(HashMap<TypeId, Box<dyn Any + Send + Sync>>);

fn state_with(mailer: Mailer) -> StateHandle {
    let mut map: HashMap<TypeId, Box<dyn Any + Send + Sync>> = HashMap::new();
    map.insert(TypeId::of::<Mailer>(), Box::new(mailer));
    StateHandle::new(Managed(map))
}

impl StateLookup for Managed {
    fn lookup(&self, id: TypeId) -> Option<&(dyn Any + Send + Sync)> {
        self.0.get(&id).map(|boxed| &**boxed)
    }
}

async fn repo() -> Repo {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    repo
}

#[tokio::test]
async fn deliver_later_enqueues_and_a_worker_delivers() {
    let repo = repo().await;
    let mem = MemoryAdapter::new();
    let mailer = Mailer::new(mem.clone()).with_default_from(("App", "app@x.com"));

    mailer
        .deliver_later(
            &repo,
            Email::new().to("u@x.com").subject("Queued").text("hi"),
        )
        .await
        .unwrap();

    // Not delivered yet — just enqueued.
    assert_eq!(mem.len(), 0);

    let runner = JobRunner::new(repo.clone())
        .register::<EmailJob>()
        .state(state_with(mailer));
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!(report.completed, 1);

    assert_eq!(mem.len(), 1);
    let sent = mem.last().unwrap();
    assert_eq!(sent.subject, "Queued");
    assert_eq!(sent.from.unwrap().address, "app@x.com"); // default_from applied at enqueue
}

/// The old process-global kept the first mailer for every later app. Each runner now delivers
/// through the mailer of its own state.
#[tokio::test]
async fn two_apps_in_one_process_keep_their_own_mailer() {
    let repo = repo().await;
    let (first, second) = (MemoryAdapter::new(), MemoryAdapter::new());
    let mailer_a = Mailer::new(first.clone()).with_default_from("a@x.com");
    let mailer_b = Mailer::new(second.clone()).with_default_from("b@x.com");
    mailer_a
        .deliver_later(&repo, Email::new().to("u@x.com").subject("A").text("a"))
        .await
        .unwrap();
    mailer_b
        .deliver_later(&repo, Email::new().to("u@x.com").subject("B").text("b"))
        .await
        .unwrap();

    // One runner drains both jobs with the second app's state: both go to the second adapter.
    let runner = JobRunner::new(repo.clone())
        .register::<EmailJob>()
        .state(state_with(mailer_b));
    drain(&repo, &runner).await.unwrap();
    assert_eq!((first.len(), second.len()), (0, 2));
}

#[tokio::test]
async fn deliver_later_validates_synchronously() {
    let repo = repo().await;

    // No recipient → rejected before enqueue.
    let mailer = Mailer::new(MemoryAdapter::new()).with_default_from("app@x.com");
    let err = mailer
        .deliver_later(&repo, Email::new().subject("Hi").text("x"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);

    let pending = enqueued::<EmailJob>(&repo).await.unwrap();
    assert!(
        pending.is_empty(),
        "nothing should be enqueued on a validation error"
    );
}

/// The mail job joins the transaction: a rollback sends nothing, a commit sends once.
#[tokio::test]
async fn deliver_later_tx_follows_the_transaction() {
    let repo = repo().await;
    let mem = MemoryAdapter::new();
    let mailer = Mailer::new(mem.clone()).with_default_from("app@x.com");
    let email = || Email::new().to("u@x.com").subject("Receipt").text("thanks");

    let out: onrush_core::Result<()> = repo
        .transaction(async |tx| {
            mailer.deliver_later_tx(tx, email()).await?;
            Err(onrush_core::Error::internal("abort"))
        })
        .await;
    assert!(out.is_err());
    assert!(enqueued::<EmailJob>(&repo).await.unwrap().is_empty());

    // A bad email fails at once, in the transaction, before any row is written.
    let bad: onrush_core::Result<()> = repo
        .transaction(async |tx| {
            mailer
                .deliver_later_tx(tx, Email::new().subject("no recipient").text("x"))
                .await?;
            Ok(())
        })
        .await;
    assert!(bad.is_err());

    repo.transaction(async |tx| mailer.deliver_later_tx(tx, email()).await)
        .await
        .unwrap();
    let runner = JobRunner::new(repo.clone())
        .register::<EmailJob>()
        .state(state_with(mailer.clone()));
    drain(&repo, &runner).await.unwrap();
    assert_eq!(mem.len(), 1);
}
