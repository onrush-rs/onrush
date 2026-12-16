//! Operator actions on the jobs table: [`cancel`], [`retry`], [`prune`], and
//! [`recent_active`] (the "what's outstanding" read [`recent_discarded`](crate::recent_discarded)
//! doesn't cover). What `/dev/jobs` ([`crate::dashboard`], behind the `dashboard`
//! feature) is built on — and usable directly for a periodic-prune job or a
//! hand-rolled admin tool.

use std::time::Duration;

use onrush_orm::Repo;
use onrush_orm::toasty::stmt::Type;
use serde::Serialize;

use onrush_core::Result;

use crate::db::{self, Bind};
use crate::schema::backend;

/// One non-terminal job row, as returned by [`recent_active`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveJob {
    /// The row id.
    pub id: i64,
    /// The job's [`NAME`](crate::Job::NAME).
    pub name: String,
    /// The queue it's on.
    pub queue: String,
    /// Its current state (`available`/`scheduled`/`retryable`/`running` — never
    /// a terminal one, by construction).
    pub state: String,
    /// How many attempts have been spent so far.
    pub attempt: u32,
    /// When it's next eligible to run (RFC 3339 UTC) — already in the past for
    /// `available`/`running`.
    pub scheduled_at: String,
    /// The error from the most recent failed attempt, if this is `retryable`
    /// (i.e. it has failed at least once but has attempts left).
    pub error: Option<String>,
}

/// Every non-terminal job (`available`/`scheduled`/`retryable`/`running`),
/// newest first, at most `limit` (clamped to 1000) — the operator's "what's
/// outstanding" view, pairing with [`crate::recent_discarded`]'s "what's
/// failed" view.
pub async fn recent_active(repo: &Repo, limit: usize) -> Result<Vec<ActiveJob>> {
    let be = backend(repo)?;
    let rows = db::query(
        repo,
        &crate::sql::recent_active(be),
        &[Bind::I64(limit.min(1000) as i64)],
        vec![
            Type::I64,    // id
            Type::String, // name
            Type::String, // queue
            Type::String, // state
            Type::I64,    // attempt
            Type::String, // scheduled_at
            Type::String, // error (nullable)
        ],
    )
    .await?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let mut fields = db::record_fields(row).into_iter();
        jobs.push(ActiveJob {
            id: db::field_i64(next(&mut fields), "id")?,
            name: db::field_string(next(&mut fields), "name")?,
            queue: db::field_string(next(&mut fields), "queue")?,
            state: db::field_string(next(&mut fields), "state")?,
            attempt: db::field_i64(next(&mut fields), "attempt")?.max(0) as u32,
            scheduled_at: db::field_string(next(&mut fields), "scheduled_at")?,
            error: db::field_string_opt(next(&mut fields), "error")?,
        });
    }
    Ok(jobs)
}

fn next<T>(iter: &mut impl Iterator<Item = T>) -> T {
    iter.next().expect("column count matches the SELECT list")
}

/// Cancel job `id`: mark it `discarded` with an operator-supplied reason,
/// regardless of which non-terminal state it's currently in (`available`,
/// `scheduled`, `retryable`, or mid-flight `running`). Returns `false` if `id`
/// doesn't exist or has already reached a terminal state (`completed`/
/// `discarded`) — cancelling is a no-op there, not an error.
///
/// Cancelling a `running` job only marks the row; it does not (cannot) stop
/// the worker task currently executing it — the worker's own completion write
/// will find the row already `discarded` and, since every completion path is
/// fenced by both running state and lease generation, simply no-op. Even if an
/// operator has retried the cancelled job and it is running again, the old lease
/// cannot modify that new claim.
pub async fn cancel(repo: &Repo, id: i64, reason: &str) -> Result<bool> {
    let be = backend(repo)?;
    let affected = db::execute(
        repo,
        &crate::sql::cancel(be),
        &[
            Bind::Text(db::now_ts(repo)),
            Bind::Text(reason.to_string()),
            Bind::I64(id),
        ],
    )
    .await?;
    Ok(affected > 0)
}

/// Force job `id` back to `available` immediately: skips a `retryable` job's
/// backoff, and gives a `discarded` job (attempts exhausted) a fresh attempt
/// budget (`attempt` resets to `0`) — an operator retrying by hand after
/// fixing the underlying cause shouldn't inherit the old failure count.
/// Returns `false` if `id` doesn't exist or isn't `retryable`/`discarded`
/// (nothing to retry for an `available`/`scheduled`/`running`/`completed` job).
pub async fn retry(repo: &Repo, id: i64) -> Result<bool> {
    let be = backend(repo)?;
    let affected = db::execute(
        repo,
        &crate::sql::manual_retry(be),
        &[Bind::Text(db::now_ts(repo)), Bind::I64(id)],
    )
    .await?;
    Ok(affected > 0)
}

/// Delete every `completed`/`discarded` job that finished more than
/// `older_than` ago — the retention policy the jobs table otherwise lacks
/// entirely (nothing else in this crate ever deletes a row, so an app that
/// never prunes grows the table forever). Returns the number of rows removed.
///
/// Call this from a periodic job (`onrush_jobs::schedule` can run one itself —
/// see the [jobs guide](https://github.com/onrush-rs/onrush)) or from the `/dev/jobs`
/// dashboard's prune action; neither is wired up automatically, since the
/// right retention window is app-specific.
///
/// A row forced into `discarded` by hand with no `finished_at` (tests,
/// surgery — see `crate::sql::recent_discarded`'s doc) is never pruned:
/// `finished_at <= cutoff` is NULL, never true. Every real discard/complete
/// path sets `finished_at`, so this only affects manually-doctored rows.
pub async fn prune(repo: &Repo, older_than: Duration) -> Result<u64> {
    let be = backend(repo)?;
    // `jiff::SignedDuration` (an i64 second count) can't represent every
    // `std::time::Duration`, and even a `Duration` that *does* convert can
    // still underflow `Timestamp`'s much narrower representable range
    // once subtracted from "now". Either failure means the window is, for
    // all practical purposes, larger than any real row could be old enough
    // to clear — consistent with how an ordinary large window already
    // behaves (the bigger the window, the fewer rows are old enough to
    // prune), the correct outcome is "prune nothing". We short-circuit
    // instead of encoding that as a sentinel cutoff timestamp and letting
    // the DELETE's string comparison enforce it: `finished_at` is a TEXT
    // column, and on a Postgres cluster using a locale-aware (non-`C`)
    // collation — e.g. the official image's `en_US.UTF-8` default — a
    // leading `-` (as in a proleptic year like `-262143-…`) can sort as
    // *smaller* than expected under dictionary ordering, which would flip
    // "nothing qualifies" into "everything qualifies" and prune the whole
    // table instead of nothing.
    // A cutoff before year 1 would print with a leading `-` (or a year-0
    // prefix), which is the same locale-collation hazard, so it also means
    // "prune nothing".
    let Some(cutoff) = jiff::SignedDuration::try_from(older_than)
        .ok()
        .and_then(|delta| repo.clock().timestamp().checked_sub(delta).ok())
        .filter(|cutoff| jiff::tz::Offset::UTC.to_datetime(*cutoff).year() >= 1)
    else {
        return Ok(0);
    };
    db::execute(repo, &crate::sql::prune(be), &[Bind::Text(db::ts(cutoff))]).await
}

#[cfg(test)]
mod tests {
    use onrush_orm::Repo;

    use crate::{Job, JobContext, JobRunner, enqueue, testing};

    use super::*;

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    struct Noop;
    impl Job for Noop {
        const NAME: &'static str = "ops_test_noop";
        async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    struct AlwaysFails;
    impl Job for AlwaysFails {
        const NAME: &'static str = "ops_test_always_fails";
        const MAX_ATTEMPTS: u32 = 1;
        async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
            Err(onrush_core::Error::internal("boom"))
        }
    }

    async fn repo() -> Repo {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        crate::sync_schema(&repo).await.unwrap();
        repo
    }

    #[tokio::test]
    async fn cancel_discards_any_non_terminal_job_and_is_idempotent() {
        let repo = repo().await;
        let id = enqueue(&repo, Noop).await.unwrap();

        assert!(cancel(&repo, id.0, "operator said stop").await.unwrap());
        let discarded = crate::recent_discarded(&repo, 10).await.unwrap();
        assert_eq!(discarded.len(), 1);
        assert_eq!(discarded[0].id, id.0);
        assert_eq!(discarded[0].error.as_deref(), Some("operator said stop"));

        // Cancelling an already-terminal job is a no-op, not an error.
        assert!(!cancel(&repo, id.0, "again").await.unwrap());
        // Cancelling a nonexistent id is likewise a clean `false`.
        assert!(!cancel(&repo, 999_999, "nope").await.unwrap());
    }

    #[tokio::test]
    async fn retry_resets_a_discarded_job_to_available_with_a_fresh_budget() {
        let repo = repo().await;
        let runner = JobRunner::new(repo.clone()).register::<AlwaysFails>();
        enqueue(&repo, AlwaysFails).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap(); // exhausts MAX_ATTEMPTS=1 → discarded

        let discarded = crate::recent_discarded(&repo, 10).await.unwrap();
        assert_eq!(discarded.len(), 1);
        let id = discarded[0].id;

        assert!(retry(&repo, id).await.unwrap());
        let active = recent_active(&repo, 10).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, id);
        assert_eq!(active[0].state, "available");
        assert_eq!(active[0].attempt, 0);
        assert_eq!(active[0].error, None);
    }

    #[tokio::test]
    async fn retry_refuses_a_job_that_is_not_retryable_or_discarded() {
        let repo = repo().await;
        let id = enqueue(&repo, Noop).await.unwrap(); // available
        assert!(!retry(&repo, id.0).await.unwrap());
    }

    #[tokio::test]
    async fn retry_of_a_nonexistent_id_is_a_clean_false() {
        let repo = repo().await;
        assert!(!retry(&repo, 999_999).await.unwrap());
    }

    #[tokio::test]
    async fn prune_removes_old_terminal_jobs_but_keeps_active_ones() {
        let repo = repo().await;
        let runner = JobRunner::new(repo.clone()).register::<Noop>();
        let completed_id = enqueue(&repo, Noop).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap(); // completes it
        enqueue(&repo, Noop).await.unwrap(); // stays available

        // Backdate the completed row so it's older than the retention window —
        // `prune` compares against `finished_at`, which `drain` sets to "now",
        // so a real (not backdated) row would never be old enough in a fast test.
        let backdated = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(30 * 24);
        db::execute(
            &repo,
            "UPDATE onrush_jobs SET finished_at = ?1 WHERE id = ?2",
            &[Bind::Text(db::ts(backdated)), Bind::I64(completed_id.0)],
        )
        .await
        .unwrap();

        let removed = prune(&repo, Duration::from_secs(3600)).await.unwrap();
        assert_eq!(removed, 1);

        let stats = crate::stats(&repo).await.unwrap();
        assert_eq!(stats.completed, 0, "the old completed job was pruned");
        assert_eq!(stats.available, 1, "the active job is untouched");
    }

    #[tokio::test]
    async fn prune_with_a_long_window_removes_nothing() {
        let repo = repo().await;
        let runner = JobRunner::new(repo.clone()).register::<Noop>();
        enqueue(&repo, Noop).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap();

        let removed = prune(&repo, Duration::from_secs(3600 * 24 * 365))
            .await
            .unwrap();
        assert_eq!(removed, 0);
        assert_eq!(crate::stats(&repo).await.unwrap().completed, 1);
    }

    /// `jiff::SignedDuration` (an i64 second count) can't represent every
    /// `std::time::Duration`, and even a convertible one can still underflow
    /// `Timestamp`'s far narrower range once subtracted from "now" — a
    /// window this large used to overflow the cutoff computation and panic.
    /// The correct *behavior*, not just the fix for the panic, follows from
    /// the same rule an ordinary window already demonstrates
    /// (`prune_with_a_long_window_removes_nothing`, just above): the larger
    /// the window, the fewer jobs are old enough to qualify, so a window
    /// this absurdly large must not panic and must remove nothing — nothing
    /// in the table is old enough to be "older than (effectively) forever".
    #[tokio::test]
    async fn prune_does_not_panic_on_a_duration_beyond_chronos_range() {
        let repo = repo().await;
        let runner = JobRunner::new(repo.clone()).register::<Noop>();
        enqueue(&repo, Noop).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap();

        let removed = prune(&repo, Duration::MAX).await.unwrap();
        assert_eq!(removed, 0);
        assert_eq!(crate::stats(&repo).await.unwrap().completed, 1);
    }

    #[tokio::test]
    async fn recent_active_excludes_terminal_states() {
        let repo = repo().await;
        let runner = JobRunner::new(repo.clone()).register::<Noop>();
        enqueue(&repo, Noop).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap();
        enqueue(&repo, Noop).await.unwrap(); // stays available (not drained)

        let active = recent_active(&repo, 10).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].state, "available");
    }
}
