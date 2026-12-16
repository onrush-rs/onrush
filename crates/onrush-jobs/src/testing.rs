//! The test harness: assert on what's queued, and run it all inline.
//!
//! App tests don't want live workers polling in the background — they want to
//! check that an action **enqueued** the right job, then (sometimes) run the
//! queue to completion synchronously and assert on the side effects:
//!
//! ```no_run
//! # use onrush_jobs::{Job, JobContext, JobRunner};
//! # use onrush_core::uuid::Uuid;
//! # use serde::{Deserialize, Serialize};
//! # #[derive(Serialize, Deserialize)]
//! # struct SendWelcomeEmail { user_id: Uuid }
//! # impl Job for SendWelcomeEmail {
//! #     const NAME: &'static str = "send_welcome_email";
//! #     async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> { Ok(()) }
//! # }
//! # async fn demo(repo: onrush_orm::Repo) -> onrush_core::Result<()> {
//! // 1. The action under test enqueues…
//! onrush_jobs::enqueue(&repo, SendWelcomeEmail { user_id: Uuid::from_u128(7) }).await?;
//!
//! // 2. …assert it's there (and inspect its args)…
//! let queued = onrush_jobs::testing::assert_enqueued::<SendWelcomeEmail>(&repo).await;
//! assert_eq!(queued[0].user_id, Uuid::from_u128(7));
//!
//! // 3. …then run everything inline — no workers, no polling, no sleeps.
//! let runner = JobRunner::new(repo.clone()).register::<SendWelcomeEmail>();
//! let report = onrush_jobs::testing::drain(&repo, &runner).await?;
//! assert_eq!(report.completed, 1);
//! # Ok(())
//! # }
//! ```

use onrush_core::{Error, Result};
use onrush_orm::Repo;
use onrush_orm::toasty::stmt::Type;

use crate::db::{self, Bind};
use crate::job::Job;
use crate::runner::{JobRunner, Outcome, claim, execute_claimed};
use crate::schema::backend;
use crate::sql;

/// The not-yet-run jobs of type `J` (available, scheduled, or retryable),
/// oldest first, with their args deserialized. The non-panicking sibling of
/// [`assert_enqueued`].
pub async fn enqueued<J: Job>(repo: &Repo) -> Result<Vec<J>> {
    let be = backend(repo)?;
    let rows = db::query(
        repo,
        &sql::pending_args_by_name(be),
        &[Bind::Text(J::NAME.to_string())],
        vec![Type::String],
    )
    .await?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let mut fields = db::record_fields(row).into_iter();
        let args = db::field_string(
            fields
                .next()
                .ok_or_else(|| Error::internal("jobs row was missing the `args` column"))?,
            "args",
        )?;
        jobs.push(serde_json::from_str(&args).map_err(|e| {
            Error::internal(format!(
                "queued args for `{}` did not deserialize: {e} (args: {args})",
                J::NAME
            ))
        })?);
    }
    Ok(jobs)
}

/// Assert at least one job of type `J` is waiting to run, returning all of them
/// (oldest first) so the test can inspect their args.
///
/// # Panics
///
/// Panics — like any `assert!` — when nothing of type `J` is enqueued, or when
/// the queue can't be read.
pub async fn assert_enqueued<J: Job>(repo: &Repo) -> Vec<J> {
    let jobs = enqueued::<J>(repo).await.unwrap_or_else(|e| {
        panic!(
            "assert_enqueued::<{}> could not read the queue: {e}",
            J::NAME
        )
    });
    assert!(
        !jobs.is_empty(),
        "expected at least one enqueued `{}` job, found none",
        J::NAME
    );
    jobs
}

/// What [`drain`] ran.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Jobs that finished successfully (counting retries as one job).
    pub completed: u64,
    /// Jobs that exhausted their attempts (or failed permanently).
    pub discarded: u64,
}

/// Run every claimable job **inline, to completion**, without starting workers.
///
/// Scheduled jobs and pending retries are promoted immediately (their
/// `scheduled_at` is ignored — a test shouldn't sleep through a backoff), then
/// jobs are claimed and executed one at a time on the current task until
/// nothing claimable remains. A failing job is retried right away until it
/// completes or exhausts `MAX_ATTEMPTS` — so the report counts *jobs*, not
/// attempts.
///
/// Only job types registered on `runner` are run (build one with
/// `JobRunner::new(repo).register::<…>()` — don't call `.start()`). Jobs of
/// unregistered types are left untouched.
pub async fn drain(repo: &Repo, runner: &JobRunner) -> Result<DrainReport> {
    let be = backend(repo)?;
    let queues = runner.queues();
    let handlers = runner.handlers();
    let mut report = DrainReport::default();

    // A hard cap so a pathological backoff/requeue cycle can't hang the suite:
    // every iteration of the outer loop must execute at least one attempt.
    for _ in 0..100_000 {
        // Make everything runnable: scheduled jobs and freshly-parked retries.
        db::execute(repo, &sql::promote_all(), &[]).await?;

        let mut ran_any = false;
        for (queue, names) in &queues {
            let claim_sql = sql::claim(be, names.len());
            while let Some(job) = claim(repo, &claim_sql, queue, names).await? {
                ran_any = true;
                match execute_claimed(repo, runner.state_handle(), handlers, None, job).await? {
                    Outcome::Obsolete => {}
                    Outcome::Completed => report.completed += 1,
                    Outcome::Discarded => report.discarded += 1,
                    // The retry was parked `retryable`; the next outer pass
                    // promotes and re-runs it.
                    Outcome::Retrying => {}
                }
            }
        }
        if !ran_any {
            return Ok(report);
        }
    }
    Err(Error::internal(
        "drain did not converge after 100000 passes — a job appears to requeue itself forever",
    ))
}
