//! The [`Job`] trait, the [`JobContext`] handed to `perform`, and the job
//! vocabulary shared across the crate ([`JobId`], [`JobState`], the default
//! retry backoff).

use std::fmt;
use std::future::Future;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use onrush_core::service::StateHandle;
use onrush_orm::Repo;

/// The identifier of a row in the `onrush_jobs` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(pub i64);

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<JobId> for i64 {
    fn from(id: JobId) -> i64 {
        id.0
    }
}

/// The lifecycle states a job moves through — Oban's vocabulary.
///
/// ```text
/// enqueue ──────────────► available ──► running ──► completed
/// enqueue_in/_at ──► scheduled ──┘        │
///                        ▲                ├──► retryable ──► (promoted back to available)
///                        │                └──► discarded (attempts exhausted)
///                        └── retryable promotes here when its backoff elapses
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobState {
    /// Ready to be claimed by a worker.
    Available,
    /// Waiting for its `scheduled_at` to arrive (`enqueue_in` / `enqueue_at`).
    Scheduled,
    /// Claimed by a worker; executing (or the worker crashed — see the reaper).
    Running,
    /// `perform` returned `Ok` — terminal.
    Completed,
    /// `perform` failed; waiting out its backoff before another attempt.
    Retryable,
    /// Failed `MAX_ATTEMPTS` times (or failed permanently) — terminal, with the
    /// last error recorded.
    Discarded,
}

impl JobState {
    /// The string stored in the `state` column.
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Available => "available",
            JobState::Scheduled => "scheduled",
            JobState::Running => "running",
            JobState::Completed => "completed",
            JobState::Retryable => "retryable",
            JobState::Discarded => "discarded",
        }
    }

    /// Parse a `state` column value back into the enum (`None` for anything
    /// that isn't one of the six states).
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "available" => JobState::Available,
            "scheduled" => JobState::Scheduled,
            "running" => JobState::Running,
            "completed" => JobState::Completed,
            "retryable" => JobState::Retryable,
            "discarded" => JobState::Discarded,
            _ => return None,
        })
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A background job: a serializable args struct plus an async `perform`.
///
/// No derive macro, no registration ceremony — a job is a plain struct whose
/// fields are its arguments. The struct is serialized to JSON at enqueue time and
/// deserialized in the worker, so fields must round-trip through serde (keep them
/// to plain data: ids, strings, numbers — not live handles or whole records).
///
/// ```no_run
/// use onrush_jobs::{Job, JobContext};
/// use onrush_core::uuid::Uuid;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize)]
/// struct SendWelcomeEmail {
///     user_id: Uuid,
/// }
///
/// impl Job for SendWelcomeEmail {
///     const NAME: &'static str = "send_welcome_email";
///
///     async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
///         // Re-fetch fresh data through the repo — args carry ids, not records.
///         let _repo = ctx.repo();
///         tracing::info!(user_id = %self.user_id, "sending welcome email");
///         Ok(())
///     }
/// }
/// ```
///
/// Jobs run **at least once**: a worker that crashes mid-perform leaves the job
/// `running` until the reaper releases it for another attempt, and a completed job
/// whose final bookkeeping write is lost can run again. Make `perform` idempotent.
///
/// No `#[async_trait]` needed: `perform` is declared as a native `-> impl Future<…>
/// + Send` method (stable Rust's async-fn-in-traits, with an explicit `Send` bound
/// since the runner boxes the future generically — see `JobRunner::register`), and
/// an ordinary `async fn perform(...) { ... }` in your `impl Job` satisfies it.
pub trait Job: Serialize + DeserializeOwned + Send + 'static {
    /// The job's stable wire name, stored in the `name` column and used to find
    /// the handler at execution time. Pick a unique, snake_case name and never
    /// reuse it for a different payload shape (rows may outlive code changes).
    const NAME: &'static str;

    /// The queue this job runs on. Workers are spawned per queue, so queues are
    /// the unit of concurrency control.
    const QUEUE: &'static str = "default";

    /// Total attempts before the job is `discarded` (first run + retries).
    const MAX_ATTEMPTS: u32 = 5;

    /// The longest one `perform` may run. When it elapses the runner aborts the
    /// task (at its next `.await`), records `timed out after …` as the attempt's
    /// error, and retries or discards the job as for any failure.
    ///
    /// `None` (the default) means the runner's default cap:
    /// [`DEFAULT_TIMEOUT_FRACTION`](crate::DEFAULT_TIMEOUT_FRACTION) (0.9) of its
    /// [`visibility_timeout`](crate::JobRunner::visibility_timeout), 270 s at the
    /// default 300 s, so the attempt is aborted and retried before the reaper could hand
    /// the same row to a second worker. A job that really runs longer sets a larger
    /// `visibility_timeout` on the runner, or opts out with [`UNCAPPED`](Job::UNCAPPED).
    /// An explicit timeout must be above zero and **shorter** than the visibility
    /// timeout (leave headroom: the reaper counts from the claim);
    /// [`JobRunner::start`](crate::JobRunner::start) refuses one that is not. Because the abort lands at an await point, `perform` must stay
    /// idempotent (it already must be: jobs run at least once).
    const TIMEOUT: Option<Duration> = None;

    /// Opt out of the runner's default cap for a job with no [`TIMEOUT`](Job::TIMEOUT).
    /// An uncapped job may run past the runner's `visibility_timeout`; the reaper then
    /// hands the same row to another worker (so `perform` runs twice at once) and the
    /// runner logs a warning every `visibility_timeout` it keeps running. Prefer a
    /// larger `visibility_timeout`. Has no effect when `TIMEOUT` is set.
    const UNCAPPED: bool = false;

    /// Do the work. Returning `Err` schedules a retry (until
    /// [`MAX_ATTEMPTS`](Job::MAX_ATTEMPTS)); a panic counts as a failure too.
    fn perform(self, ctx: &JobContext) -> impl Future<Output = onrush_core::Result<()>> + Send;

    /// How long to wait before retry number `attempt + 1`, given that attempt
    /// number `attempt` (1-based) just failed. Defaults to
    /// [`default_backoff`] (exponential + jitter); override for a custom policy —
    /// tests often return [`Duration::ZERO`] to make retries immediate.
    fn backoff(attempt: u32) -> Duration {
        default_backoff(attempt)
    }
}

/// What a running job can see: the app's [`Repo`], the app's managed values and its own row's
/// metadata.
#[derive(Clone)]
pub struct JobContext {
    pub(crate) repo: Repo,
    pub(crate) state: Option<StateHandle>,
    pub(crate) job_id: JobId,
    pub(crate) inserted_at: String,
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
    pub(crate) queue: String,
}

impl JobContext {
    /// The app's repo — jobs do their database work through the same doorway as
    /// the rest of the app.
    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    /// The time zone of the app (`RUSH_TIME_ZONE`), the same as `state.time_zone()` in a
    /// handler. UTC when the repo did not come from a booted app.
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.repo.time_zone()
    }

    /// The clock of the app: the system clock, except in a test that set another.
    pub fn clock(&self) -> onrush_core::Clock {
        self.repo.clock()
    }

    /// Now, as Unix seconds, by the [clock](Self::clock) of the app.
    pub fn now(&self) -> i64 {
        self.clock().now_secs()
    }

    /// The local day that holds now, in the zone of the app, by the clock of the app. The same
    /// as `state.today()` in a handler: `ctx.today().range()` is "today's" epoch range.
    pub fn today(&self) -> onrush_core::time::LocalDay {
        self.time_zone().today_by(&self.clock())
    }

    /// A value that the app attached with `Onrush::manage`: a `Mailer`, a storage handle, an
    /// HTTP client. This is the way for a job to reach app state, the same as
    /// `state.get::<T>()` in a handler.
    ///
    /// ```no_run
    /// # use onrush_jobs::{Job, JobContext};
    /// # use serde::{Deserialize, Serialize};
    /// # struct Gateway;
    /// # #[derive(Serialize, Deserialize)]
    /// # struct Charge;
    /// # impl Job for Charge {
    /// #     const NAME: &'static str = "charge";
    /// async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
    ///     let _gateway: &Gateway = ctx.get::<Gateway>()?;
    ///     Ok(())
    /// }
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// A `500` that names the type when the app did not manage a `T`. Another `500` says so when
    /// the runner has no app state: serve it with `Onrush::service(runner)`, or in a test call
    /// [`JobRunner::state`](crate::JobRunner::state).
    pub fn get<T: Send + Sync + 'static>(&self) -> onrush_core::Result<&T> {
        self.state()?.require::<T>()
    }

    /// The handle on the app's managed values, for code that wants more than one.
    ///
    /// # Errors
    ///
    /// A `500` when the runner has no app state (see [`get`](Self::get)).
    pub fn state(&self) -> onrush_core::Result<&StateHandle> {
        self.state.as_ref().ok_or_else(|| {
            onrush_core::Error::internal(
                "this job runner has no app state: register it with `Onrush::service(runner)`, \
                 or call `JobRunner::state(app.state().handle())` (a test with `drain` does)",
            )
        })
    }

    /// The id of the job row being executed.
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// When the queue first accepted this job, stable across attempts.
    /// For a delayed job this can be earlier than its scheduled run time.
    pub fn enqueued_at(&self) -> onrush_core::Result<jiff::Timestamp> {
        self.inserted_at
            .parse()
            .map_err(onrush_core::Error::internal)
    }

    /// Which attempt this is, 1-based (1 on the first run).
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// The attempt budget ([`Job::MAX_ATTEMPTS`] captured at enqueue time).
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// The queue the job was claimed from.
    pub fn queue(&self) -> &str {
        &self.queue
    }
}

/// The default retry backoff: exponential in the attempt number (`2^attempt`
/// seconds), capped at one hour, plus up to 25% random jitter so a burst of
/// failures doesn't retry in lockstep.
pub fn default_backoff(attempt: u32) -> Duration {
    use rand::RngExt;
    // 2^attempt seconds: 2s, 4s, 8s, … capped at 3600s. The exponent is clamped
    // so the shift can't overflow for absurd attempt numbers.
    let base = 2u64.saturating_pow(attempt.min(30)).min(3600);
    let jitter = rand::rng().random_range(0..=(base / 4).max(1));
    Duration::from_secs(base + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_state_round_trips_through_strings() {
        for state in [
            JobState::Available,
            JobState::Scheduled,
            JobState::Running,
            JobState::Completed,
            JobState::Retryable,
            JobState::Discarded,
        ] {
            assert_eq!(JobState::parse(state.as_str()), Some(state));
        }
        assert_eq!(JobState::parse("nonsense"), None);
    }

    #[test]
    fn default_backoff_is_exponential_capped_and_jittered() {
        // Base grows as 2^attempt with up to 25% jitter on top.
        for attempt in 1..=5u32 {
            let base = 2u64.pow(attempt);
            for _ in 0..50 {
                let d = default_backoff(attempt).as_secs();
                assert!(d >= base, "attempt {attempt}: {d} < base {base}");
                assert!(
                    d <= base + (base / 4).max(1),
                    "attempt {attempt}: {d} exceeds base + 25% jitter"
                );
            }
        }
        // The cap holds even for huge attempt numbers (no overflow, ≤ 1h + 25%).
        let d = default_backoff(u32::MAX).as_secs();
        assert!((3600..=4500).contains(&d), "capped backoff was {d}");
    }

    #[test]
    fn job_id_displays_as_the_raw_integer() {
        assert_eq!(JobId(42).to_string(), "42");
        assert_eq!(i64::from(JobId(7)), 7);
    }
}
