//! Putting jobs on the queue: [`enqueue`], the scheduled variants, and
//! [`enqueue_unique`].

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};

use onrush_core::{Context, Error, Result};
use onrush_orm::Repo;
use onrush_orm::toasty::stmt::Type;

use crate::db::{self, Bind};
use crate::job::{Job, JobId, JobState};
use crate::schema::{Backend, backend};
use crate::sql;

/// Enqueue `job` to run as soon as a worker is free.
///
/// ```no_run
/// # use onrush_jobs::{Job, JobContext};
/// # use onrush_core::uuid::Uuid;
/// # use serde::{Deserialize, Serialize};
/// # #[derive(Serialize, Deserialize)]
/// # struct SendWelcomeEmail { user_id: Uuid }
/// # impl Job for SendWelcomeEmail {
/// #     const NAME: &'static str = "send_welcome_email";
/// #     async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> { Ok(()) }
/// # }
/// # async fn demo(repo: &onrush_orm::Repo) -> onrush_core::Result<()> {
/// let id = onrush_jobs::enqueue(repo, SendWelcomeEmail { user_id: Uuid::from_u128(7) }).await?;
/// tracing::info!(%id, "queued");
/// # Ok(())
/// # }
/// ```
pub async fn enqueue<J: Job>(repo: &Repo, job: J) -> Result<JobId> {
    insert(repo, &job, None, None).await
}

/// Enqueue `job` to become runnable after `delay`.
pub async fn enqueue_in<J: Job>(repo: &Repo, job: J, delay: Duration) -> Result<JobId> {
    let out_of_range = |e: jiff::Error| Error::bad_request(format!("job delay out of range: {e}"));
    let delay = SignedDuration::try_from(delay).map_err(out_of_range)?;
    let at = repo
        .clock()
        .timestamp()
        .checked_add(delay)
        .map_err(out_of_range)?;
    insert(repo, &job, Some(at), None).await
}

/// Enqueue `job` to become runnable at `at` (a past instant means "now").
pub async fn enqueue_at<J: Job>(repo: &Repo, job: J, at: Timestamp) -> Result<JobId> {
    insert(repo, &job, Some(at), None).await
}

/// What [`enqueue_unique`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UniqueEnqueue {
    /// No pending job carried `key`, so this one was inserted.
    Inserted(JobId),
    /// A job with `key` was already pending (available / scheduled / retryable /
    /// running), so nothing was inserted; here is the existing job's id.
    Skipped(JobId),
}

impl UniqueEnqueue {
    /// The id of the job that will run — newly inserted or pre-existing.
    pub fn id(self) -> JobId {
        match self {
            UniqueEnqueue::Inserted(id) | UniqueEnqueue::Skipped(id) => id,
        }
    }

    /// `true` when this call inserted a new job.
    pub fn inserted(self) -> bool {
        matches!(self, UniqueEnqueue::Inserted(_))
    }
}

/// Enqueue `job` unless a job with the same `key` is already pending.
///
/// "Pending" means available, scheduled, retryable, or running — once the keyed
/// job completes (or is discarded), the key is free again. Uniqueness is enforced
/// by a partial unique index in the database, so two racing `enqueue_unique`
/// calls cannot both insert: the loser of the race reports
/// [`UniqueEnqueue::Skipped`] with the winner's id.
pub async fn enqueue_unique<J: Job>(repo: &Repo, key: &str, job: J) -> Result<UniqueEnqueue> {
    // The fast path and the race are both handled: check, insert, and on a
    // unique-index violation re-check. A second miss means the competing job
    // finished in the window — loop and try the insert again (bounded).
    for _ in 0..3 {
        if let Some(id) = pending_id_by_key(repo, key).await? {
            return Ok(UniqueEnqueue::Skipped(id));
        }
        match insert(repo, &job, None, Some(key)).await {
            Ok(id) => return Ok(UniqueEnqueue::Inserted(id)),
            Err(e) if is_unique_violation(&e) => {
                tracing::debug!(key, "unique job raced a concurrent enqueue; re-checking");
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(Error::internal(format!(
        "could not enqueue unique job `{key}`: kept racing concurrent enqueues"
    )))
}

/// Whether an error is the partial unique index rejecting a duplicate key
/// (sqlite: "UNIQUE constraint failed"; postgres: "duplicate key value violates
/// unique constraint"). The periodic enqueue path uses this too: a violation
/// there means another runner inserted the same tick concurrently.
pub(crate) fn is_unique_violation(e: &Error) -> bool {
    let text = e.to_string().to_ascii_lowercase();
    text.contains("unique") || text.contains("duplicate")
}

async fn pending_id_by_key(repo: &Repo, key: &str) -> Result<Option<JobId>> {
    let be = backend(repo)?;
    let rows = db::query(
        repo,
        &sql::pending_id_by_key(be),
        &[Bind::Text(key.to_string())],
        vec![Type::I64],
    )
    .await?;
    match rows.into_iter().next() {
        None => Ok(None),
        Some(row) => {
            let mut fields = db::record_fields(row).into_iter();
            let id = db::field_i64(fields.next().ok_or_else(|| missing_column("id"))?, "id")?;
            Ok(Some(JobId(id)))
        }
    }
}

/// The shared insert: serialize the args, pick the initial state from the
/// schedule, and store the job's attempt budget alongside it (the budget is
/// captured at enqueue time, so a later code change doesn't reinterpret old rows).
async fn insert<J: Job>(
    repo: &Repo,
    job: &J,
    scheduled_at: Option<Timestamp>,
    unique_key: Option<&str>,
) -> Result<JobId> {
    let be = backend(repo)?;
    let row = Prepared::new(job, repo.clock().timestamp(), scheduled_at, unique_key)?;
    let rows = db::query_write(repo, &sql::insert(be), &row.binds, vec![Type::I64]).await?;
    row.inserted(rows)
}

/// A job row ready to insert: the binds, with no reference to the job type. A transactional
/// enqueue builds it before its first `await`, so the future never holds the (not `Sync`) job.
pub(crate) struct Prepared {
    binds: [Bind; 8],
    state: JobState,
    name: &'static str,
    queue: &'static str,
}

impl Prepared {
    /// `scheduled_at: None` means `now`: the job is available at once. The caller reads the
    /// clock once for `now`, so a job for "now" can never land a millisecond in the future
    /// (and wait for the promoter as `scheduled`).
    pub(crate) fn new<J: Job>(
        job: &J,
        now: Timestamp,
        scheduled_at: Option<Timestamp>,
        unique_key: Option<&str>,
    ) -> Result<Self> {
        let scheduled_at = scheduled_at.unwrap_or(now);
        let args = serde_json::to_string(job)
            .with_context(|| format!("could not serialize job `{}`", J::NAME))?;
        let state = if scheduled_at <= now {
            JobState::Available
        } else {
            JobState::Scheduled
        };
        let binds = [
            Bind::Text(J::NAME.to_string()),
            Bind::Text(J::QUEUE.to_string()),
            Bind::Text(args),
            Bind::Text(state.as_str().to_string()),
            Bind::I64(i64::from(J::MAX_ATTEMPTS.max(1))),
            match unique_key {
                Some(key) => Bind::Text(key.to_string()),
                None => Bind::NullText,
            },
            Bind::Text(db::ts(now)),
            Bind::Text(db::ts(scheduled_at)),
        ];
        Ok(Self {
            binds,
            state,
            name: J::NAME,
            queue: J::QUEUE,
        })
    }

    /// Insert on an open transaction: the row commits or rolls back with it.
    pub(crate) async fn insert_on(
        &self,
        executor: &mut dyn onrush_orm::toasty::Executor,
        be: Backend,
    ) -> Result<JobId> {
        let rows = db::query_on(executor, &sql::insert(be), &self.binds, vec![Type::I64]).await?;
        self.inserted(rows)
    }

    fn inserted(&self, rows: Vec<onrush_orm::toasty::stmt::Value>) -> Result<JobId> {
        let row = rows
            .into_iter()
            .next()
            .ok_or_else(|| Error::internal("job INSERT returned no id"))?;
        let mut fields = db::record_fields(row).into_iter();
        let id = db::field_i64(fields.next().ok_or_else(|| missing_column("id"))?, "id")?;
        tracing::debug!(
            job.id = id,
            job.name = self.name,
            job.queue = self.queue,
            job.state = self.state.as_str(),
            "job enqueued"
        );
        Ok(JobId(id))
    }
}

pub(crate) fn missing_column(column: &str) -> Error {
    Error::internal(format!("jobs row was missing the `{column}` column"))
}
