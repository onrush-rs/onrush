//! The [`JobRunner`]: tokio workers that poll, claim, execute, and record jobs,
//! plus the maintenance loop (scheduled-job promotion, the stuck-job reaper,
//! and the periodic-schedule ticker) and graceful shutdown via
//! [`JobRunnerHandle`].

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::Instrument;

use onrush_core::{Error, Result};
use onrush_orm::Repo;
use onrush_orm::toasty::stmt::Type;

use crate::db::{self, Bind};
use crate::job::{Job, JobContext, JobId};
use crate::schedule::{self, Schedule};
use crate::schema::{Backend, backend};
use crate::sql;
use onrush_core::service::StateHandle;

/// Distinguishes runners in the process-wide schedule registry (a handle's
/// drop withdraws exactly its own runner's schedules).
static NEXT_RUNNER_ID: AtomicU64 = AtomicU64::new(0);

/// The future a registered handler produces for one execution.
type PerformFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// Deserialize a claimed row's args and produce the perform future — or fail
/// synchronously when the payload doesn't decode (a permanent error: retrying
/// won't fix a shape mismatch).
type CallFn = Box<dyn Fn(&str, JobContext) -> Result<PerformFuture> + Send + Sync>;

/// One registered job type: how to deserialize its args and run it, plus its
/// retry policy.
pub(crate) struct Handler {
    name: &'static str,
    queue: &'static str,
    call: CallFn,
    backoff: fn(u32) -> Duration,
    timeout: Option<Duration>,
    /// `Job::UNCAPPED`: keep `timeout` at `None` even under a runner.
    uncapped: bool,
    /// `timeout` is the runner's default cap, not the job's own `TIMEOUT`.
    default_cap: bool,
}

/// Give every handler with neither a `Job::TIMEOUT` nor `Job::UNCAPPED` the default cap, so
/// the reaper never hands a still-running row to a second worker. A zero visibility timeout
/// leaves nothing to cap against.
fn apply_default_cap(handlers: &mut HashMap<&'static str, Handler>, visibility: Duration) {
    if visibility.is_zero() {
        return;
    }
    let cap = visibility.mul_f64(DEFAULT_TIMEOUT_FRACTION);
    for handler in handlers.values_mut() {
        if handler.timeout.is_none() && !handler.uncapped {
            handler.timeout = Some(cap);
            handler.default_cap = true;
        }
    }
}

/// The default cap for a job without a `Job::TIMEOUT`, as a fraction of the runner's
/// `visibility_timeout`: the attempt is aborted before the reaper treats it as stuck.
pub const DEFAULT_TIMEOUT_FRACTION: f64 = 0.9;

/// A claimed row, as returned by the claim statement.
pub(crate) struct Claimed {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) queue: String,
    pub(crate) args: String,
    pub(crate) lease: i64,
    inserted_at: String,
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
}

/// How one execution ended (used for logging and the drain report).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Obsolete,
    Completed,
    Retrying,
    Discarded,
}

/// Builds and starts the background workers.
///
/// ```no_run
/// # use onrush_jobs::{Job, JobContext, JobRunner};
/// # use onrush_core::uuid::Uuid;
/// # use serde::{Deserialize, Serialize};
/// # #[derive(Serialize, Deserialize)]
/// # struct SendWelcomeEmail { user_id: Uuid }
/// # impl Job for SendWelcomeEmail {
/// #     const NAME: &'static str = "send_welcome_email";
/// #     async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> { Ok(()) }
/// # }
/// # async fn demo(repo: onrush_orm::Repo) -> onrush_core::Result<()> {
/// let runner = JobRunner::new(repo)
///     .register::<SendWelcomeEmail>()
///     .concurrency(4); // workers per queue
/// let jobs = runner.start()?;
/// // … serve the app …
/// jobs.shutdown().await; // in-flight jobs finish first
/// # Ok(())
/// # }
/// ```
pub struct JobRunner {
    repo: Repo,
    state: Option<StateHandle>,
    handlers: HashMap<&'static str, Handler>,
    periodic: Vec<PeriodicJob>,
    default_concurrency: usize,
    queue_concurrency: HashMap<String, usize>,
    poll_interval: Duration,
    visibility_timeout: Duration,
}

/// One registered periodic job: everything a tick insert needs, captured at
/// registration time.
struct PeriodicJob {
    name: &'static str,
    queue: &'static str,
    /// `J::default()` serialized once — periodic jobs carry no per-tick args.
    args: String,
    max_attempts: u32,
    schedule: Schedule,
}

/// A periodic job plus the last tick this runner attempted (the in-memory
/// guard that keeps one runner from re-attempting a tick every pass; the
/// database key is what dedupes *across* runners).
struct PeriodicState {
    job: PeriodicJob,
    last_tick: Option<Timestamp>,
    /// When this runner started: a tick before it is a catch-up (only for the log line).
    started_at: Timestamp,
}

impl JobRunner {
    /// Start configuring a runner over the app's repo (a cheap clone — workers
    /// share the same pool as the rest of the app).
    pub fn new(repo: Repo) -> Self {
        JobRunner {
            repo,
            state: None,
            handlers: HashMap::new(),
            periodic: Vec::new(),
            default_concurrency: 2,
            queue_concurrency: HashMap::new(),
            poll_interval: Duration::from_millis(1000),
            visibility_timeout: Duration::from_secs(300),
        }
    }

    /// Give the jobs of this runner the app's managed values: `ctx.get::<Mailer>()` in
    /// `perform` reads what the app attached with `Onrush::manage`.
    ///
    /// A runner that you hand to `Onrush::service` gets them without this call. Call it for a
    /// runner that you start or drain yourself, as a test does:
    /// `JobRunner::new(repo).state(app.state().handle())`.
    pub fn state(mut self, state: StateHandle) -> Self {
        self.state = Some(state);
        self
    }

    pub(crate) fn state_handle(&self) -> Option<&StateHandle> {
        self.state.as_ref()
    }

    /// Register a job type. Only registered types are claimed — a job whose
    /// handler isn't registered on this runner stays `available` for another
    /// runner (and shows up in [`stats`](crate::stats)) instead of failing.
    pub fn register<J: Job>(mut self) -> Self {
        let handler = Handler {
            name: J::NAME,
            queue: J::QUEUE,
            call: Box::new(|args, ctx| {
                let job: J = serde_json::from_str(args).map_err(|e| {
                    Error::internal(format!(
                        "could not deserialize args for job `{}`: {e}",
                        J::NAME
                    ))
                })?;
                Ok(Box::pin(async move { job.perform(&ctx).await }) as PerformFuture)
            }),
            backoff: J::backoff,
            timeout: J::TIMEOUT,
            uncapped: J::UNCAPPED,
            default_cap: false,
        };
        if let Some(previous) = self.handlers.insert(J::NAME, handler) {
            // Two types with one NAME would silently steal each other's rows.
            panic!(
                "two job types registered under the name `{}` (queue `{}`) — \
                 every Job::NAME must be unique",
                previous.name, previous.queue
            );
        }
        self
    }

    /// Register a job type **and** a [`Schedule`] that fires it — the
    /// "register" half of cron: no separate scheduler process, the runner's
    /// maintenance loop enqueues a job row per due tick.
    ///
    /// The job must implement [`Default`]: each tick enqueues `J::default()`
    /// (periodic jobs are argument-less — derive state from the database in
    /// `perform`, not from args). Registering the handler is included, so don't
    /// also call [`register`](Self::register) for the same type; one schedule
    /// per job type.
    ///
    /// **Ticks fire exactly once across N runner instances**: every runner
    /// computes the same tick instant (schedules are deterministic for one zone)
    /// and enqueues under the unique key `periodic:<name>:<tick in UTC>`; the
    /// insert is conditional on no row carrying that key in *any* state, with the
    /// partial unique index catching concurrent racers. The tick's job row
    /// (including `completed`) is the durable fired-ticks ledger — deleting
    /// periodic rows re-arms their ticks.
    ///
    /// **Catch-up policy**: each maintenance pass enqueues at most the single
    /// most recent occurrence at-or-before *now*. A runner that was down across
    /// several ticks fires only the latest missed one when it comes back;
    /// older missed ticks never fire. (Corollary: a brand-new schedule fires
    /// its most recent past occurrence once, on first boot.)
    ///
    /// **Ticks only move forward**: a tick is not enqueued when the ledger
    /// already holds a *later* tick of the same job. So a changed schedule or
    /// zone (an edited expression, a new `RUSH_TIME_ZONE`, the 0.35 move of
    /// `Schedule::cron` to the app zone) does not fire its most recent past
    /// occurrence again when the old schedule already ran after it.
    ///
    /// Once enqueued, a tick is a perfectly ordinary job: it runs through the
    /// normal lifecycle — retries with backoff, `MAX_ATTEMPTS`, `discarded`
    /// with the error recorded.
    ///
    /// ```no_run
    /// # use onrush_jobs::{Job, JobContext, JobRunner, Schedule};
    /// # use serde::{Deserialize, Serialize};
    /// # use std::time::Duration;
    /// # #[derive(Serialize, Deserialize, Default)]
    /// # struct NightlyDigest;
    /// # impl Job for NightlyDigest {
    /// #     const NAME: &'static str = "nightly_digest";
    /// #     async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> { Ok(()) }
    /// # }
    /// # #[derive(Serialize, Deserialize, Default)]
    /// # struct RefreshFeeds;
    /// # impl Job for RefreshFeeds {
    /// #     const NAME: &'static str = "refresh_feeds";
    /// #     async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> { Ok(()) }
    /// # }
    /// # async fn demo(repo: onrush_orm::Repo) -> onrush_core::Result<()> {
    /// let jobs = JobRunner::new(repo)
    ///     .register_periodic::<NightlyDigest>(Schedule::cron("0 2 * * *")) // 02:00 in the app zone
    ///     .register_periodic::<RefreshFeeds>(Schedule::every(Duration::from_secs(900)))
    ///     .start()?;
    /// # jobs.shutdown().await;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `J::NAME` is already registered (a job type gets one
    /// schedule) or when `J::default()` doesn't serialize.
    pub fn register_periodic<J: Job + Default>(mut self, schedule: Schedule) -> Self {
        let args = serde_json::to_string(&J::default()).unwrap_or_else(|e| {
            panic!(
                "could not serialize the default args for periodic job `{}`: {e}",
                J::NAME
            )
        });
        self = self.register::<J>(); // panics on a duplicate NAME
        self.periodic.push(PeriodicJob {
            name: J::NAME,
            queue: J::QUEUE,
            args,
            max_attempts: J::MAX_ATTEMPTS.max(1),
            schedule,
        });
        self
    }

    /// The periodic schedules registered on this runner, sorted by job name.
    ///
    /// The runner need not run. Use this in a test to assert that the app schedules a job:
    /// `periodic_schedules()` (the free function) lists only runners that are running.
    /// `next_at` is computed at call time.
    ///
    /// ```
    /// # use onrush_jobs::{Job, JobContext, JobRunner, Schedule};
    /// # use onrush_orm::Repo;
    /// # #[derive(Default, serde::Serialize, serde::Deserialize)]
    /// # struct Nightly;
    /// # impl Job for Nightly {
    /// #     const NAME: &'static str = "nightly_doc_probe";
    /// #     async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> { Ok(()) }
    /// # }
    /// # async fn demo(repo: Repo) {
    /// let runner = JobRunner::new(repo).register_periodic::<Nightly>(Schedule::cron("0 2 * * *"));
    /// let schedules = runner.periodic_schedules();
    /// assert_eq!(schedules[0].job, "nightly_doc_probe");
    /// assert_eq!(schedules[0].schedule, "cron 0 2 * * *");
    /// # }
    /// ```
    #[must_use]
    pub fn periodic_schedules(&self) -> Vec<schedule::PeriodicScheduleInfo> {
        let now = self.repo.clock().timestamp();
        let zone = self.repo.time_zone();
        let mut schedules: Vec<_> = self
            .periodic
            .iter()
            .map(|p| schedule::PeriodicScheduleInfo {
                job: p.name.to_string(),
                queue: p.queue.to_string(),
                schedule: p.schedule.to_string(),
                zone: p.schedule.zone_name(&zone),
                next_at: p.schedule.next_occurrence(now, &zone).map(db::ts),
            })
            .collect();
        schedules.sort_by(|a, b| a.job.cmp(&b.job));
        schedules
    }

    /// Workers per queue (the default for queues without an explicit override).
    pub fn concurrency(mut self, workers: usize) -> Self {
        self.default_concurrency = workers.max(1);
        self
    }

    /// Workers for one specific queue.
    pub fn queue_concurrency(mut self, queue: impl Into<String>, workers: usize) -> Self {
        self.queue_concurrency.insert(queue.into(), workers.max(1));
        self
    }

    /// How long an idle worker sleeps between claim attempts (default 1s; a
    /// little jitter is added so workers don't poll in lockstep). The
    /// maintenance loop (promotion + reaper) runs on the same cadence.
    pub fn poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// How long a job may sit in `running` before the reaper assumes its worker
    /// crashed and recovers it (default 5 minutes). Jobs that legitimately run
    /// longer than this will be re-attempted — size it above your slowest job,
    /// and keep `perform` idempotent.
    pub fn visibility_timeout(mut self, timeout: Duration) -> Self {
        self.visibility_timeout = timeout;
        self
    }

    pub(crate) fn handlers(&self) -> &HashMap<&'static str, Handler> {
        &self.handlers
    }

    /// The queues this runner serves, each with the job names registered on it.
    pub(crate) fn queues(&self) -> HashMap<&'static str, Vec<String>> {
        let mut queues: HashMap<&'static str, Vec<String>> = HashMap::new();
        for handler in self.handlers.values() {
            queues
                .entry(handler.queue)
                .or_default()
                .push(handler.name.to_string());
        }
        for names in queues.values_mut() {
            names.sort(); // deterministic SQL/bind order
        }
        queues
    }

    /// Spawn the workers and the maintenance loop; returns the handle that owns
    /// them. Fails fast — at boot, not from inside a worker — when no job type
    /// is registered, the backend is unsupported, or the database is in-memory
    /// SQLite (see below).
    ///
    /// # Why not `sqlite::memory:`?
    ///
    /// Toasty pools in-memory SQLite connections, and every **new** pooled
    /// connection opens a separate, empty database — so the moment concurrent
    /// workers force a second connection, they see a database without the app's
    /// tables. A background runner is concurrent by nature, so it refuses to
    /// start rather than corrupt the run. Use a file-backed database
    /// (`sqlite:dev.db`) or Postgres; in tests, run jobs inline with
    /// [`testing::drain`](crate::testing::drain), which works fine in memory.
    pub fn start(mut self) -> Result<JobRunnerHandle> {
        if self.handlers.is_empty() {
            return Err(Error::internal(
                "JobRunner has no registered job types — call `.register::<MyJob>()` \
                 before `.start()`",
            ));
        }
        let mut too_long: Vec<String> = self
            .handlers
            .values()
            .filter_map(|h| {
                let timeout = h.timeout?;
                (timeout.is_zero() || timeout >= self.visibility_timeout)
                    .then(|| format!("`{}` (TIMEOUT {})", h.name, format_duration(timeout)))
            })
            .collect();
        if !too_long.is_empty() {
            too_long.sort();
            return Err(Error::internal(format!(
                "Job::TIMEOUT must be above zero (zero times out every attempt at once) and \
                 shorter than the runner's visibility_timeout ({}), or the reaper would hand a \
                 still-running job to a second worker: {}",
                format_duration(self.visibility_timeout),
                too_long.join(", ")
            )));
        }
        apply_default_cap(&mut self.handlers, self.visibility_timeout);
        let be = backend(&self.repo)?;
        if self.repo.db().driver().url() == "sqlite::memory:" {
            return Err(Error::internal(
                "JobRunner cannot run on `sqlite::memory:` — each new pooled in-memory \
                 connection is a separate empty database, so concurrent workers would see \
                 missing tables; use a file-backed database (`sqlite:dev.db`) or postgres, \
                 and in tests run jobs inline with `onrush_jobs::testing::drain`",
            ));
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // Stable iteration order keeps worker spawn order deterministic.
        let mut queues: Vec<(&'static str, Vec<String>)> = self.queues().into_iter().collect();
        queues.sort_by_key(|(queue, _)| *queue);
        let handlers = Arc::new(self.handlers);
        let mut tasks = Vec::new();

        for (queue, names) in queues {
            let workers = self
                .queue_concurrency
                .get(queue)
                .copied()
                .unwrap_or(self.default_concurrency);
            let claim_sql = sql::claim(be, names.len());
            for worker in 0..workers {
                tasks.push(tokio::spawn(worker_loop(
                    self.repo.clone(),
                    self.state.clone(),
                    Arc::clone(&handlers),
                    self.visibility_timeout,
                    queue.to_string(),
                    names.clone(),
                    claim_sql.clone(),
                    self.poll_interval,
                    shutdown_rx.clone(),
                    worker,
                )));
            }
        }

        // Publish the schedules so introspection can list them without holding
        // this handle; the handle's drop withdraws them again.
        let runner_id = NEXT_RUNNER_ID.fetch_add(1, Ordering::Relaxed);
        schedule::register_runner(
            self.periodic
                .iter()
                .map(|p| schedule::RegisteredSchedule {
                    runner: runner_id,
                    job: p.name,
                    queue: p.queue,
                    schedule: p.schedule.clone(),
                    repo: self.repo.clone(),
                })
                .collect(),
        );
        let started_at = self.repo.clock().timestamp();
        let periodic = self
            .periodic
            .into_iter()
            .map(|job| PeriodicState {
                job,
                last_tick: None,
                started_at,
            })
            .collect();

        tasks.push(tokio::spawn(maintenance_loop(
            self.repo.clone(),
            be,
            self.poll_interval,
            self.visibility_timeout,
            periodic,
            shutdown_rx,
        )));

        Ok(JobRunnerHandle {
            shutdown: shutdown_tx,
            tasks,
            runner_id,
        })
    }
}

/// Owns the spawned workers. Dropping it signals shutdown (workers exit after
/// their in-flight job); [`shutdown`](Self::shutdown) additionally **waits** for
/// that drain — mirror of `serve`'s graceful drain, so `main` reads:
/// spawn the runner before `serve`, shut it down after.
#[must_use = "dropping the JobRunnerHandle stops every worker; keep it alive past serve() and call shutdown().await"]
pub struct JobRunnerHandle {
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    runner_id: u64,
}

impl JobRunnerHandle {
    /// Signal every worker to stop and wait until in-flight jobs have finished
    /// and all workers have exited.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        for task in self.tasks.drain(..) {
            // A worker that panicked is already gone; nothing to propagate here.
            let _ = task.await;
        }
        tracing::debug!("job runner drained and stopped");
    }

    /// Like [`shutdown`](Self::shutdown), but waits **at most `limit`** for
    /// in-flight jobs to finish, then aborts whatever is left. Returns `true`
    /// when every worker drained in time.
    ///
    /// An aborted job's row stays `running` (its outcome is never recorded) and
    /// the reaper recovers it once the
    /// [`visibility_timeout`](JobRunner::visibility_timeout) has passed, so the job runs again, here or
    /// on another runner. This is the shutdown to use under a supervisor with a
    /// hard kill deadline; keep `perform` idempotent.
    pub async fn shutdown_timeout(mut self, limit: Duration) -> bool {
        let _ = self.shutdown.send(true);
        // An unrepresentable deadline (`Duration::MAX`) means wait forever.
        let deadline = tokio::time::Instant::now().checked_add(limit);
        let mut aborted = Vec::new();
        for mut task in self.tasks.drain(..) {
            let timed_out = match deadline {
                // `Err` = the deadline passed first; a finished task is not polled again.
                Some(d) => tokio::time::timeout_at(d, &mut task).await.is_err(),
                None => {
                    let _ = (&mut task).await;
                    false
                }
            };
            if timed_out {
                // Cancelling the worker drops its `execute_claimed` future, which
                // aborts the job's own task.
                task.abort();
                aborted.push(task);
            }
        }
        if aborted.is_empty() {
            tracing::debug!("job runner drained and stopped");
            return true;
        }
        let stragglers = aborted.len();
        for task in aborted {
            let _ = task.await; // an aborted task resolves at once
        }
        tracing::warn!(
            aborted = stragglers,
            "job runner shutdown timed out; in-flight jobs aborted (their rows stay `running` until the reaper recovers them)"
        );
        false
    }
}

/// Lets a runner be handed to `Onrush::service(runner)`: `serve` starts it after boot
/// and, once the HTTP drain is over, stops it with
/// [`shutdown_timeout`](JobRunnerHandle::shutdown_timeout) under the service deadline.
impl onrush_core::service::Service for JobRunner {
    fn name(&self) -> &str {
        "jobs"
    }

    fn attach_state(&mut self, state: StateHandle) {
        // An explicit `JobRunner::state` wins: the caller chose it on purpose.
        self.state.get_or_insert(state);
    }

    fn start(
        self: Box<Self>,
    ) -> onrush_core::service::BoxFuture<
        'static,
        Result<Box<dyn onrush_core::service::RunningService>>,
    > {
        Box::pin(async move {
            let handle = JobRunner::start(*self)?;
            Ok(Box::new(handle) as Box<dyn onrush_core::service::RunningService>)
        })
    }
}

impl onrush_core::service::RunningService for JobRunnerHandle {
    fn shutdown(
        self: Box<Self>,
        deadline: Duration,
    ) -> onrush_core::service::BoxFuture<'static, ()> {
        Box::pin(async move {
            (*self).shutdown_timeout(deadline).await;
        })
    }
}

impl Drop for JobRunnerHandle {
    fn drop(&mut self) {
        // `shutdown()` drains `tasks`; anything left means the handle was dropped
        // while workers were live (typically returned out of `build_app`).
        if !self.tasks.is_empty() && !*self.shutdown.borrow() {
            tracing::warn!(
                workers = self.tasks.len(),
                "JobRunnerHandle dropped without shutdown(): job workers are stopping; \
                 keep the handle alive while serving and call `shutdown().await` after"
            );
        }
        // Best-effort: dropping the handle can't await, but the signal still
        // reaches the workers, which finish their current job and exit.
        let _ = self.shutdown.send(true);
        // This runner's schedules leave the process-wide registry with it.
        schedule::unregister_runner(self.runner_id);
    }
}

impl std::fmt::Debug for JobRunnerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobRunnerHandle")
            .field("workers", &self.tasks.len())
            .field("shutdown_signalled", &*self.shutdown.borrow())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Worker + maintenance loops
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)] // one call site; splitting hurts readability
async fn worker_loop(
    repo: Repo,
    state: Option<StateHandle>,
    handlers: Arc<HashMap<&'static str, Handler>>,
    visibility_timeout: Duration,
    queue: String,
    names: Vec<String>,
    claim_sql: String,
    poll_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
    worker: usize,
) {
    tracing::debug!(queue = %queue, worker, "job worker started");
    loop {
        if *shutdown.borrow() {
            break;
        }
        match claim(&repo, &claim_sql, &queue, &names).await {
            Ok(Some(claimed)) => {
                // Shutdown is *not* selected against here: an in-flight job
                // always finishes (graceful drain).
                if let Err(e) = execute_claimed(
                    &repo,
                    state.as_ref(),
                    &handlers,
                    Some(visibility_timeout),
                    claimed,
                )
                .await
                {
                    // The job ran but its bookkeeping write failed; the row stays
                    // `running` until the reaper recovers it (at-least-once).
                    tracing::error!(queue = %queue, worker, error = %e, "job bookkeeping failed");
                }
            }
            Ok(None) => {
                if wait_or_shutdown(&mut shutdown, jittered(poll_interval)).await {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(queue = %queue, worker, error = %e, "job claim failed; backing off");
                if wait_or_shutdown(&mut shutdown, jittered(poll_interval)).await {
                    break;
                }
            }
        }
    }
    tracing::debug!(queue = %queue, worker, "job worker stopped");
}

/// Promotion + reaper + periodic ticks, on the poll cadence. Runs once
/// immediately so jobs that became due while the app was down are promoted —
/// and the most recent missed periodic tick is enqueued — on the first pass.
async fn maintenance_loop(
    repo: Repo,
    be: Backend,
    poll_interval: Duration,
    visibility_timeout: Duration,
    mut periodic: Vec<PeriodicState>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        if let Err(e) = promote_due(&repo, be).await {
            tracing::warn!(error = %e, "scheduled-job promotion failed");
        }
        if let Err(e) = reap_stuck(&repo, be, visibility_timeout).await {
            tracing::warn!(error = %e, "stuck-job reaping failed");
        }
        fire_periodic(&repo, be, &mut periodic).await;
        if wait_or_shutdown(&mut shutdown, jittered(poll_interval)).await {
            break;
        }
    }
}

/// Enqueue every periodic schedule's currently-due tick (its most recent
/// occurrence at-or-before now), once. Failures are logged per schedule and
/// retried on the next pass — one broken schedule must not starve the others
/// or the promoter.
async fn fire_periodic(repo: &Repo, be: Backend, periodic: &mut [PeriodicState]) {
    for entry in periodic.iter_mut() {
        let zone = repo.time_zone();
        let Some(tick) = entry
            .job
            .schedule
            .current_tick(repo.clock().timestamp(), &zone)
        else {
            continue; // no occurrence yet within the search horizon
        };
        if entry.last_tick.is_some_and(|last| last >= tick) {
            continue; // this runner already attempted this tick
        }
        match enqueue_tick(repo, be, &entry.job, tick).await {
            Ok(inserted) => {
                entry.last_tick = Some(tick);
                if inserted && tick < entry.started_at {
                    // The tick was due before this runner started: a catch-up. Say so, because
                    // a cron job that runs at boot, hours before its time, looks like a bug.
                    tracing::info!(
                        job.name = entry.job.name,
                        job.queue = entry.job.queue,
                        tick = %db::ts(tick),
                        "periodic job enqueued as catch-up: its tick was due before this runner \
                         started. A runner that was down, or a new schedule, fires the most \
                         recent past tick once"
                    );
                } else if inserted {
                    tracing::info!(
                        job.name = entry.job.name,
                        job.queue = entry.job.queue,
                        tick = %db::ts(tick),
                        "periodic job enqueued"
                    );
                } else {
                    tracing::debug!(
                        job.name = entry.job.name,
                        tick = %db::ts(tick),
                        "periodic tick already enqueued (another runner won)"
                    );
                }
            }
            // A racer slipped past the NOT EXISTS; the partial unique index
            // caught it — the tick is enqueued, just not by us.
            Err(e) if crate::enqueue::is_unique_violation(&e) => {
                entry.last_tick = Some(tick);
                tracing::debug!(
                    job.name = entry.job.name,
                    tick = %db::ts(tick),
                    "periodic tick raced a concurrent runner; skipped"
                );
            }
            // Transient (the database hiccuped): leave last_tick unset so the
            // next pass retries — the conditional insert keeps retries safe.
            Err(e) => {
                tracing::warn!(
                    job.name = entry.job.name,
                    error = %e,
                    "periodic enqueue failed; will retry next pass"
                );
            }
        }
    }
}

/// Insert one tick's job row under its `periodic:<name>:<tick>` key, unless a
/// row in any state already carries that key. Returns whether this call
/// inserted.
async fn enqueue_tick(
    repo: &Repo,
    be: Backend,
    job: &PeriodicJob,
    tick: Timestamp,
) -> Result<bool> {
    let key = format!("periodic:{}:{}", job.name, db::ts(tick));
    let binds = [
        Bind::Text(job.name.to_string()),
        Bind::Text(job.queue.to_string()),
        Bind::Text(job.args.clone()),
        Bind::I64(i64::from(job.max_attempts)),
        Bind::Text(key),
        Bind::Text(db::now_ts(repo)),
        Bind::Text(db::ts(tick)),
    ];
    let rows = db::query_write(repo, &sql::insert_periodic(be), &binds, vec![Type::I64]).await?;
    Ok(!rows.is_empty())
}

/// Sleep `nap`, returning early — and `true` — when shutdown is signalled.
async fn wait_or_shutdown(shutdown: &mut watch::Receiver<bool>, nap: Duration) -> bool {
    tokio::select! {
        _ = shutdown.changed() => *shutdown.borrow(),
        _ = tokio::time::sleep(nap) => false,
    }
}

/// Spread workers out so they don't all hit the table on the same tick:
/// `interval` plus up to 25% additive jitter.
fn jittered(interval: Duration) -> Duration {
    use rand::RngExt;
    let percent: u64 = rand::rng().random_range(0..=25);
    let extra = (interval.as_micros() as u64).saturating_mul(percent) / 100;
    interval + Duration::from_micros(extra)
}

/// Move due `scheduled`/`retryable` jobs to `available`.
pub(crate) async fn promote_due(repo: &Repo, be: Backend) -> Result<u64> {
    db::execute(repo, &sql::promote(be), &[Bind::Text(db::now_ts(repo))]).await
}

/// Recover jobs stuck in `running` longer than `visibility_timeout`: exhausted
/// ones are discarded with an explanatory error, the rest go back to
/// `available` for another worker.
pub(crate) async fn reap_stuck(
    repo: &Repo,
    be: Backend,
    visibility_timeout: Duration,
) -> Result<()> {
    let timeout = SignedDuration::try_from(visibility_timeout)
        .unwrap_or_else(|_| SignedDuration::from_secs(300));
    // A timeout so long that "now minus timeout" is not an instant means no
    // running job can have been stuck that long: nothing to reap.
    let Ok(cutoff) = repo.clock().timestamp().checked_sub(timeout) else {
        return Ok(());
    };
    let cutoff = db::ts(cutoff);
    let discarded = db::execute(
        repo,
        &sql::reap_discard(be),
        &[
            Bind::Text(db::now_ts(repo)),
            Bind::Text(
                "job was stuck in `running` past the visibility timeout (worker \
                 crash?) with no attempts left"
                    .to_string(),
            ),
            Bind::Text(cutoff.clone()),
        ],
    )
    .await?;
    let released = db::execute(repo, &sql::reap_release(be), &[Bind::Text(cutoff)]).await?;
    if discarded > 0 || released > 0 {
        tracing::info!(discarded, released, "reaper recovered stuck jobs");
    }
    Ok(())
}

/// Claim the next runnable job on `queue` for this runner's `names`, or `None`.
pub(crate) async fn claim(
    repo: &Repo,
    claim_sql: &str,
    queue: &str,
    names: &[String],
) -> Result<Option<Claimed>> {
    let mut binds = Vec::with_capacity(2 + names.len());
    binds.push(Bind::Text(db::now_ts(repo)));
    binds.push(Bind::Text(queue.to_string()));
    binds.extend(names.iter().map(|n| Bind::Text(n.clone())));
    let rows = db::query_write(
        repo,
        claim_sql,
        &binds,
        vec![
            Type::I64,    // id
            Type::String, // name
            Type::String, // queue
            Type::String, // args
            Type::I64,    // attempt
            Type::I64,    // max_attempts
            Type::I64,    // lease
            Type::String, // inserted_at
        ],
    )
    .await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let mut fields = db::record_fields(row).into_iter();
    let mut next = |column: &'static str| {
        fields
            .next()
            .ok_or_else(|| Error::internal(format!("claim row missing `{column}`")))
    };
    Ok(Some(Claimed {
        id: db::field_i64(next("id")?, "id")?,
        name: db::field_string(next("name")?, "name")?,
        queue: db::field_string(next("queue")?, "queue")?,
        args: db::field_string(next("args")?, "args")?,
        attempt: db::field_i64(next("attempt")?, "attempt")?.max(0) as u32,
        max_attempts: db::field_i64(next("max_attempts")?, "max_attempts")?.max(1) as u32,
        lease: db::field_i64(next("lease")?, "lease")?,
        inserted_at: db::field_string(next("inserted_at")?, "inserted_at")?,
    }))
}

/// Execute one claimed job and record the outcome. Shared by the runner's
/// workers and the test harness's [`drain`](crate::testing::drain).
///
/// The perform future runs in its own task so a **panic** is contained and
/// counted as a failure (retry/discard) instead of killing the worker.
///
/// A handler with a [`Job::TIMEOUT`] (or, under a runner, the default cap of 0.9 x
/// `visibility_timeout`) is aborted when it elapses and the attempt fails with
/// `timed out after …`. Only a [`Job::UNCAPPED`] job (or one run without a runner,
/// where `visibility_timeout` is unknown) can outlive `visibility_timeout`; it logs a
/// warning every `visibility_timeout`, because the reaper is about to run it in parallel.
pub(crate) async fn execute_claimed(
    repo: &Repo,
    state: Option<&StateHandle>,
    handlers: &HashMap<&'static str, Handler>,
    visibility_timeout: Option<Duration>,
    job: Claimed,
) -> Result<Outcome> {
    let be = backend(repo)?;
    let span = tracing::info_span!(
        "job",
        job.id = job.id,
        job.name = %job.name,
        job.queue = %job.queue,
        job.attempt = job.attempt,
    );
    let started = Instant::now();

    // The claim filters on registered names, so a missing handler can only mean
    // the registry changed under us — treat it like a permanent failure.
    let Some(handler) = handlers.get(job.name.as_str()) else {
        let error = format!("no handler registered for job `{}`", job.name);
        tracing::error!(parent: &span, error = %error, "job has no handler");
        return discard(repo, be, job.id, job.lease, &error).await;
    };

    let ctx = JobContext {
        repo: repo.clone(),
        state: state.cloned(),
        job_id: JobId(job.id),
        inserted_at: job.inserted_at.clone(),
        attempt: job.attempt,
        max_attempts: job.max_attempts,
        queue: job.queue.clone(),
    };

    let result = match (handler.call)(&job.args, ctx) {
        // Undecodable args are permanent: no retry will change the payload.
        Err(e) => {
            let error = e.to_string();
            tracing::error!(parent: &span, error = %error, "job args undecodable; discarding");
            return discard(repo, be, job.id, job.lease, &error).await;
        }
        Ok(future) => {
            let task = AbortOnDrop(tokio::spawn(future.instrument(span.clone())));
            match supervise(task, handler.timeout, visibility_timeout, &span).await {
                None => Err(Error::internal(format!(
                    "job timed out after {}{}",
                    format_duration(handler.timeout.unwrap_or_default()),
                    if handler.default_cap {
                        " (the default cap of 0.9 x visibility_timeout; set Job::TIMEOUT, raise \
                         visibility_timeout, or set Job::UNCAPPED)"
                    } else {
                        ""
                    }
                ))),
                Some(Ok(result)) => result,
                Some(Err(join_err)) if join_err.is_panic() => {
                    let panic = join_err.into_panic();
                    let msg = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "<non-string panic>".to_string());
                    Err(Error::internal(format!("job panicked: {msg}")))
                }
                Some(Err(join_err)) => Err(Error::internal(format!("job task failed: {join_err}"))),
            }
        }
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(()) => {
            tracing::info!(parent: &span, duration_ms, handler_outcome = "completed", "job handler completed; recording fenced outcome");
            let affected = db::execute_outcome(
                repo,
                &sql::complete(be),
                &[
                    Bind::Text(db::now_ts(repo)),
                    Bind::I64(job.id),
                    Bind::I64(job.lease),
                ],
            )
            .await?;
            Ok(fenced_outcome(affected, Outcome::Completed))
        }
        Err(e) if job.attempt >= job.max_attempts => {
            let error = e.to_string();
            tracing::error!(
                parent: &span,
                duration_ms,
                handler_outcome = "failed",
                error = %error,
                "job handler failed; recording fenced discard"
            );
            discard(repo, be, job.id, job.lease, &error).await
        }
        Err(e) => {
            let error = e.to_string();
            let delay = (handler.backoff)(job.attempt);
            let delay_signed =
                SignedDuration::try_from(delay).unwrap_or_else(|_| SignedDuration::from_hours(1));
            let now = repo.clock().timestamp();
            let retry_at = now
                .checked_add(delay_signed)
                .unwrap_or_else(|_| now + SignedDuration::from_hours(1));
            tracing::warn!(
                parent: &span,
                duration_ms,
                handler_outcome = "failed",
                retry_in_secs = delay.as_secs(),
                error = %error,
                "job handler failed; recording fenced retry"
            );
            let affected = db::execute_outcome(
                repo,
                &sql::retry(be),
                &[
                    Bind::Text(db::ts(retry_at)),
                    Bind::Text(error),
                    Bind::I64(job.id),
                    Bind::I64(job.lease),
                ],
            )
            .await?;
            Ok(fenced_outcome(affected, Outcome::Retrying))
        }
    }
}

/// A spawned `perform` task that is aborted when this guard is dropped, so
/// cancelling the worker (`shutdown_timeout`) or timing a job out never leaves
/// the job running detached.
struct AbortOnDrop(JoinHandle<Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort(); // a no-op once the task has finished
    }
}

/// Wait for the job task. `None` means `timeout` elapsed first (the task is
/// aborted when the guard drops). While waiting on a job with no timeout, warn
/// every `visibility_timeout`: the reaper treats it as stuck by then.
async fn supervise(
    mut task: AbortOnDrop,
    timeout: Option<Duration>,
    visibility_timeout: Option<Duration>,
    span: &tracing::Span,
) -> Option<std::result::Result<Result<()>, tokio::task::JoinError>> {
    use tokio::time::{Instant, sleep_until};
    let started = Instant::now();
    // `checked_add`: `Duration::MAX` ("never") must mean no deadline, not an
    // `Instant` overflow panic.
    let deadline = timeout.and_then(|t| started.checked_add(t));
    let warn_every = visibility_timeout.filter(|v| timeout.is_none() && !v.is_zero());
    let mut next_warn = warn_every.and_then(|v| started.checked_add(v));
    loop {
        tokio::select! {
            // `biased`: a job that has finished wins over a deadline that passed while the
            // worker was not polled, so a completed job is never recorded as timed out (and
            // run again). The branches are polled in this order.
            biased;
            joined = &mut task.0 => return Some(joined),
            _ = until(deadline) => return None,
            _ = until(next_warn) => {
                if let Some(v) = warn_every {
                    tracing::warn!(
                        parent: span,
                        running_secs = started.elapsed().as_secs(),
                        "job has run past the visibility timeout; the reaper may start it \
                         again on another worker (set Job::TIMEOUT, or raise visibility_timeout)"
                    );
                    next_warn = Instant::now().checked_add(v);
                }
            }
        }
    }

    async fn until(at: Option<Instant>) {
        match at {
            Some(at) => sleep_until(at).await,
            None => std::future::pending().await,
        }
    }
}

/// `100ms`, `30s`, `1.5s`: how timeouts read in errors and logs.
fn format_duration(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{}s", d.as_secs())
    } else if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

async fn discard(repo: &Repo, be: Backend, id: i64, lease: i64, error: &str) -> Result<Outcome> {
    let affected = db::execute_outcome(
        repo,
        &sql::discard(be),
        &[
            Bind::Text(db::now_ts(repo)),
            Bind::Text(error.to_string()),
            Bind::I64(id),
            Bind::I64(lease),
        ],
    )
    .await?;
    Ok(fenced_outcome(affected, Outcome::Discarded))
}

fn fenced_outcome(affected: u64, outcome: Outcome) -> Outcome {
    if affected == 0 {
        tracing::info!("obsolete job claim outcome ignored");
        Outcome::Obsolete
    } else {
        outcome
    }
}

#[cfg(test)]
mod supervise_tests {
    use super::*;

    fn guard() -> AbortOnDrop {
        AbortOnDrop(tokio::spawn(async { Ok(()) }))
    }

    /// The job finishes, then the worker is not polled until its deadline has passed too:
    /// `supervise` must report the result, not a timeout (an unbiased select picked the
    /// deadline about a third of the time, and the job ran again).
    #[tokio::test(flavor = "current_thread")]
    async fn a_job_that_finished_before_its_deadline_is_never_reported_timed_out() {
        let span = tracing::Span::none();
        for _ in 0..200 {
            let task = guard();
            // Runs after the job task, holding the only thread past the 2 ms deadline.
            tokio::spawn(async { std::thread::sleep(Duration::from_millis(4)) });
            let r = supervise(task, Some(Duration::from_millis(2)), None, &span).await;
            assert!(
                matches!(r, Some(Ok(Ok(())))),
                "a job that finished in time was reported as timed out"
            );
        }
    }

    /// Counts WARN events on the current thread.
    struct CountWarnings(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl tracing::Subscriber for CountWarnings {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A job without a TIMEOUT warns once per visibility_timeout it runs past — a handful,
    /// not a flood — and a job with a TIMEOUT never does.
    #[tokio::test(flavor = "current_thread")]
    async fn the_past_visibility_warning_is_rate_limited() {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _guard = tracing::subscriber::set_default(CountWarnings(count.clone()));
        let span = tracing::Span::none();
        let sleeper = |ms| {
            AbortOnDrop(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(())
            }))
        };
        let r = supervise(sleeper(1000), None, Some(Duration::from_millis(300)), &span).await;
        assert!(matches!(r, Some(Ok(Ok(())))));
        let warned = count.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (2..=4).contains(&warned),
            "warned {warned} times in 1 s at a 300 ms period"
        );

        count.store(0, std::sync::atomic::Ordering::SeqCst);
        let capped = supervise(
            sleeper(400),
            Some(Duration::from_secs(5)),
            Some(Duration::from_millis(100)),
            &span,
        )
        .await;
        assert!(matches!(capped, Some(Ok(Ok(())))));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn handler(timeout: Option<Duration>, uncapped: bool) -> Handler {
        Handler {
            name: "h",
            queue: "default",
            call: Box::new(|_, _| Err(Error::internal("unused"))),
            backoff: |_| Duration::ZERO,
            timeout,
            uncapped,
            default_cap: false,
        }
    }

    /// A job with no TIMEOUT is capped at 0.9 x visibility_timeout; an explicit TIMEOUT and
    /// `UNCAPPED` are left alone; a zero visibility timeout caps nothing.
    #[test]
    fn jobs_without_a_timeout_get_the_default_cap() {
        let mut handlers = HashMap::new();
        handlers.insert("plain", handler(None, false));
        handlers.insert("explicit", handler(Some(Duration::from_secs(7)), false));
        handlers.insert("uncapped", handler(None, true));
        apply_default_cap(&mut handlers, Duration::from_secs(300));
        assert_eq!(handlers["plain"].timeout, Some(Duration::from_secs(270)));
        assert!(handlers["plain"].default_cap);
        assert_eq!(handlers["explicit"].timeout, Some(Duration::from_secs(7)));
        assert!(!handlers["explicit"].default_cap);
        assert_eq!(handlers["uncapped"].timeout, None);

        let mut off = HashMap::new();
        off.insert("plain", handler(None, false));
        apply_default_cap(&mut off, Duration::ZERO);
        assert_eq!(off["plain"].timeout, None);
    }

    #[tokio::test]
    async fn huge_durations_do_not_overflow_instant() {
        let span = tracing::Span::none();
        let r = supervise(guard(), None, Some(Duration::MAX), &span).await;
        assert!(matches!(r, Some(Ok(Ok(())))));
        let r = supervise(guard(), Some(Duration::MAX), Some(Duration::MAX), &span).await;
        assert!(matches!(r, Some(Ok(Ok(())))));
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Tick;

    impl crate::Job for Tick {
        const NAME: &'static str = "clock_tick";
        async fn perform(self, _ctx: &crate::JobContext) -> Result<()> {
            Ok(())
        }
    }

    async fn states(repo: &Repo) -> Vec<String> {
        crate::recent_active(repo, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|j| j.state)
            .collect()
    }

    /// The promoter reads the clock of the repo: a delayed job waits while a frozen clock is
    /// before its time, even when the system clock is long past it.
    #[tokio::test]
    async fn the_promoter_follows_the_clock_of_the_repo() {
        let dir = onrush_test::unique_temp_dir("jobs-promote-clock");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo::builder()
            .connect(&format!("sqlite:{}", dir.join("jobs.sqlite").display()))
            .await
            .unwrap();
        crate::sync_schema(&repo).await.unwrap();
        let clock = onrush_core::Clock::for_test();
        repo.use_clock(clock.clone());
        clock.set(1_000_000_000); // 2001: far behind the system clock
        crate::enqueue_in(&repo, Tick, Duration::from_secs(3600))
            .await
            .unwrap();
        let be = crate::schema::backend(&repo).unwrap();
        assert_eq!(promote_due(&repo, be).await.unwrap(), 0);
        assert_eq!(states(&repo).await, ["scheduled"]);
        clock.advance(3600);
        assert_eq!(promote_due(&repo, be).await.unwrap(), 1);
        assert_eq!(states(&repo).await, ["available"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    /// Each write of the runner itself (claim, the periodic insert, promote, reap) queues on
    /// the SQLite write gate. A held permit makes each of them wait and end with a `503`; a
    /// site that skipped the gate would run at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_runner_writes_queue_on_the_write_gate() {
        let dir = onrush_test::unique_temp_dir("jobs-runner-gate");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo::builder()
            .write_wait(Duration::from_millis(150))
            .connect(&format!("sqlite:{}", dir.join("jobs.sqlite").display()))
            .await
            .unwrap();
        crate::sync_schema(&repo).await.unwrap();
        let be = crate::schema::backend(&repo).unwrap();
        let names = vec!["gate_job".to_string()];
        let claim_sql = sql::claim(be, names.len());
        let periodic = PeriodicJob {
            name: "gate_tick",
            queue: "default",
            args: "null".to_string(),
            max_attempts: 1,
            schedule: crate::Schedule::every(Duration::from_secs(60)),
        };
        let tick = repo.clock().timestamp();

        let permit = repo.write_permit().await.unwrap();
        let busy = |what: &str, outcome: Result<()>| match outcome {
            Err(Error::ServiceUnavailable(_)) => {}
            other => panic!("{what} did not wait for the write gate: {other:?}"),
        };
        busy(
            "claim",
            claim(&repo, &claim_sql, "default", &names)
                .await
                .map(|_| ()),
        );
        busy(
            "periodic insert",
            enqueue_tick(&repo, be, &periodic, tick).await.map(|_| ()),
        );
        busy("promote", promote_due(&repo, be).await.map(|_| ()));
        busy("reap", reap_stuck(&repo, be, Duration::from_secs(60)).await);
        drop(permit);

        assert!(
            claim(&repo, &claim_sql, "default", &names)
                .await
                .unwrap()
                .is_none()
        );
        assert!(enqueue_tick(&repo, be, &periodic, tick).await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}
