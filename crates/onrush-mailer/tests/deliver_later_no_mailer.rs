#![cfg(feature = "jobs")]
//! A runner whose app manages no `Mailer` reports it, and the job does not complete.

use std::any::{Any, TypeId};

use onrush_core::service::{StateHandle, StateLookup};
use onrush_jobs::JobRunner;
use onrush_jobs::testing::drain;
use onrush_mailer::{Email, EmailJob, Mailer, MemoryAdapter};
use onrush_orm::Repo;

/// An app state with nothing managed.
struct Empty;

impl StateLookup for Empty {
    fn lookup(&self, _id: TypeId) -> Option<&(dyn Any + Send + Sync)> {
        None
    }
}

#[tokio::test]
async fn no_managed_mailer_is_reported_and_the_job_does_not_complete() {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();

    let mailer = Mailer::new(MemoryAdapter::new()).with_default_from("app@x.com");
    mailer
        .deliver_later(&repo, Email::new().to("u@x.com").subject("Hi").text("x"))
        .await
        .unwrap();

    let runner = JobRunner::new(repo.clone())
        .register::<EmailJob>()
        .state(StateHandle::new(Empty));
    let report = drain(&repo, &runner).await.unwrap();
    // perform() errors (no managed `Mailer`), so the job retries. `drain` promotes every retry at
    // once, so all `MAX_ATTEMPTS` run in this one call. Then the job is discarded.
    assert_eq!(report.completed, 0);
    assert_eq!(report.discarded, 1);
    let failed = onrush_jobs::recent_discarded(&repo, 1).await.unwrap();
    let error = failed[0].error.clone().unwrap();
    assert!(
        error.contains("Mailer") && error.contains("Onrush::manage"),
        "{error}"
    );
}
