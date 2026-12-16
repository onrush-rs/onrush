//! End-to-end coverage for the jobs crate, on SQLite both in-memory (the unit
//! default) and file-backed (where locking is real): enqueue/claim/perform,
//! deterministic retries, discard-with-error, scheduling, unique keys,
//! concurrent runners on one file, graceful shutdown, the reaper, the inline
//! drain harness, and stats.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use onrush_jobs::testing::{assert_enqueued, drain, enqueued};
use onrush_jobs::{Job, JobContext, JobRunner, JobState, Schedule, UniqueEnqueue};
use onrush_orm::Repo;
use onrush_orm::toasty;

// ---------------------------------------------------------------------------
// Scaffolding
// ---------------------------------------------------------------------------

async fn memory_repo() -> Repo {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    repo
}

/// A scratch on-disk SQLite database, removed (with its WAL siblings) on drop.
struct FileDb {
    path: PathBuf,
}

impl FileDb {
    fn new(tag: &str) -> Self {
        let dir = onrush_test::unique_temp_dir(&format!("jobs-{tag}"));
        std::fs::create_dir_all(&dir).unwrap();
        FileDb {
            path: dir.join("jobs.sqlite"),
        }
    }

    fn url(&self) -> String {
        format!("sqlite:{}", self.path.display())
    }

    async fn repo(&self) -> Repo {
        let repo = Repo::builder().connect(&self.url()).await.unwrap();
        onrush_jobs::sync_schema(&repo).await.unwrap();
        repo
    }
}

impl Drop for FileDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
    }
}

/// Poll until `probe` says done (or fail after ~10s) — the integration tests'
/// alternative to sleeping for "long enough".
async fn eventually<F, Fut>(what: &str, probe: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..400 {
        if probe().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// A per-job-type execution log: (tag, attempt, job_id) per perform call.
/// Each test job type gets its own static so parallel tests don't interfere.
type Log = Mutex<Vec<(String, u32, i64)>>;

fn log_of(cell: &'static OnceLock<Log>) -> &'static Log {
    cell.get_or_init(|| Mutex::new(Vec::new()))
}

/// Raw SQL helper for test setup/inspection that the public API deliberately
/// doesn't expose (forcing rows into odd states, reading the error column).
/// The PostgreSQL release-gate tests share one database and one jobs table:
/// run them one at a time, each from an empty table. Two concurrent
/// `sync_schema` calls race on `CREATE TABLE IF NOT EXISTS` (the implicit
/// sequence collides in `pg_class`), and each test's assertions assume it
/// owns every row.
async fn postgres_gate() -> tokio::sync::MutexGuard<'static, ()> {
    static GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

async fn raw_exec(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
}

async fn raw_strings(repo: &Repo, sql: &str) -> Vec<String> {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query(sql)
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|row| match row {
            toasty::stmt::Value::Record(record) => match record.into_iter().next() {
                Some(toasty::stmt::Value::String(s)) => Some(s),
                _ => None,
            },
            toasty::stmt::Value::String(s) => Some(s),
            _ => None,
        })
        .collect()
}

async fn state_of(repo: &Repo, id: i64) -> JobState {
    let rows = raw_strings(
        repo,
        &format!("SELECT state FROM onrush_jobs WHERE id = {id}"),
    )
    .await;
    JobState::parse(&rows[0]).unwrap()
}

// ---------------------------------------------------------------------------
// enqueue → claim → perform happy path
// ---------------------------------------------------------------------------

static ECHO_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Echo {
    tag: String,
}

impl Job for Echo {
    const NAME: &'static str = "echo";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&ECHO_LOG)
            .lock()
            .unwrap()
            .push((self.tag, ctx.attempt(), ctx.job_id().into()));
        Ok(())
    }
}

#[tokio::test]
async fn enqueue_claim_perform_happy_path() {
    let file = FileDb::new("happy");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(
        &repo,
        Echo {
            tag: "happy".into(),
        },
    )
    .await
    .unwrap();

    let handle = JobRunner::new(repo.clone())
        .register::<Echo>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the echo job to complete", || async {
        onrush_jobs::stats(&repo).await.unwrap().completed == 1
    })
    .await;
    handle.shutdown().await;

    // The perform ran exactly once, on attempt 1, with the context's metadata.
    let runs: Vec<_> = log_of(&ECHO_LOG)
        .lock()
        .unwrap()
        .iter()
        .filter(|(tag, _, _)| tag == "happy")
        .cloned()
        .collect();
    assert_eq!(runs, vec![("happy".to_string(), 1, i64::from(id))]);
    assert_eq!(state_of(&repo, id.into()).await, JobState::Completed);
}

// ---------------------------------------------------------------------------
// Retries with backoff, then success — deterministic failure injection
// ---------------------------------------------------------------------------

static FLAKY_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Flaky {
    /// Fail while `attempt <= fail_first`, then succeed.
    fail_first: u32,
}

impl Job for Flaky {
    const NAME: &'static str = "flaky";
    const MAX_ATTEMPTS: u32 = 5;

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&FLAKY_LOG).lock().unwrap().push((
            "flaky".into(),
            ctx.attempt(),
            ctx.job_id().into(),
        ));
        if ctx.attempt() <= self.fail_first {
            return Err(onrush_core::Error::internal(format!(
                "injected failure on attempt {}",
                ctx.attempt()
            )));
        }
        Ok(())
    }

    // Tests must not sleep through real backoffs.
    fn backoff(_attempt: u32) -> Duration {
        Duration::ZERO
    }
}

#[tokio::test]
async fn failing_perform_retries_until_it_succeeds() {
    let file = FileDb::new("retry");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(&repo, Flaky { fail_first: 2 })
        .await
        .unwrap();

    let handle = JobRunner::new(repo.clone())
        .register::<Flaky>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the flaky job to finally complete", || async {
        onrush_jobs::stats(&repo).await.unwrap().completed == 1
    })
    .await;
    handle.shutdown().await;

    // Attempts 1 and 2 failed, attempt 3 succeeded — in order, exactly once each.
    let attempts: Vec<u32> = log_of(&FLAKY_LOG)
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, _, jid)| *jid == i64::from(id))
        .map(|(_, attempt, _)| *attempt)
        .collect();
    assert_eq!(attempts, vec![1, 2, 3]);
    assert_eq!(state_of(&repo, id.into()).await, JobState::Completed);
}

#[tokio::test]
async fn retry_backoff_is_recorded_in_scheduled_at() {
    // A failing job parks as `retryable` with scheduled_at pushed out by the
    // job's backoff — observable deterministically with a huge backoff.
    static SLOW_BACKOFF_LOG: OnceLock<Log> = OnceLock::new();

    #[derive(Serialize, Deserialize)]
    struct SlowBackoff;

    impl Job for SlowBackoff {
        const NAME: &'static str = "slow_backoff";

        async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
            log_of(&SLOW_BACKOFF_LOG).lock().unwrap().push((
                "sb".into(),
                ctx.attempt(),
                ctx.job_id().into(),
            ));
            Err(onrush_core::Error::internal("always fails"))
        }

        fn backoff(_attempt: u32) -> Duration {
            Duration::from_secs(3600)
        }
    }

    let file = FileDb::new("backoff");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(&repo, SlowBackoff).await.unwrap();

    let handle = JobRunner::new(repo.clone())
        .register::<SlowBackoff>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the job to park as retryable", || async {
        onrush_jobs::stats(&repo).await.unwrap().retryable == 1
    })
    .await;
    handle.shutdown().await;

    // It ran exactly once: the hour-long backoff keeps the retry far away even
    // though the runner kept polling.
    assert_eq!(log_of(&SLOW_BACKOFF_LOG).lock().unwrap().len(), 1);
    let scheduled = raw_strings(
        &repo,
        &format!(
            "SELECT scheduled_at FROM onrush_jobs WHERE id = {}",
            i64::from(id)
        ),
    )
    .await;
    let scheduled: jiff::Timestamp = scheduled[0].parse().unwrap();
    let lead = scheduled.duration_since(jiff::Timestamp::now());
    assert!(
        lead > jiff::SignedDuration::from_mins(55),
        "retry should be ~1h out, was {lead}"
    );
    // The error is recorded on the retryable row too.
    let error = raw_strings(
        &repo,
        &format!("SELECT error FROM onrush_jobs WHERE id = {}", i64::from(id)),
    )
    .await;
    assert!(error[0].contains("always fails"), "{}", error[0]);
}

// ---------------------------------------------------------------------------
// MAX_ATTEMPTS exhausted → discarded, error recorded
// ---------------------------------------------------------------------------

static DOOMED_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Doomed {
    tag: String,
}

impl Job for Doomed {
    const NAME: &'static str = "doomed";
    const MAX_ATTEMPTS: u32 = 2;

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&DOOMED_LOG)
            .lock()
            .unwrap()
            .push((self.tag, ctx.attempt(), ctx.job_id().into()));
        Err(onrush_core::Error::internal("the gizmo is unreachable"))
    }

    fn backoff(_attempt: u32) -> Duration {
        Duration::ZERO
    }
}

#[tokio::test]
async fn exhausted_attempts_discard_with_the_error_recorded() {
    let file = FileDb::new("doomed");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(
        &repo,
        Doomed {
            tag: "exhausted".into(),
        },
    )
    .await
    .unwrap();

    let handle = JobRunner::new(repo.clone())
        .register::<Doomed>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the doomed job to be discarded", || async {
        onrush_jobs::stats(&repo).await.unwrap().discarded == 1
    })
    .await;
    handle.shutdown().await;

    // Exactly MAX_ATTEMPTS attempts, then terminal `discarded` with the error.
    // (Filtered by tag: the drain test enqueues its own Doomed.)
    let attempts: Vec<u32> = log_of(&DOOMED_LOG)
        .lock()
        .unwrap()
        .iter()
        .filter(|(tag, _, _)| tag == "exhausted")
        .map(|(_, attempt, _)| *attempt)
        .collect();
    assert_eq!(attempts, vec![1, 2]);
    assert_eq!(state_of(&repo, id.into()).await, JobState::Discarded);
    let error = raw_strings(
        &repo,
        &format!("SELECT error FROM onrush_jobs WHERE id = {}", i64::from(id)),
    )
    .await;
    assert!(
        error[0].contains("the gizmo is unreachable"),
        "{}",
        error[0]
    );
}

// ---------------------------------------------------------------------------
// Scheduling: enqueue_in / enqueue_at don't run early
// ---------------------------------------------------------------------------

static LATER_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Later;

impl Job for Later {
    const NAME: &'static str = "later";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&LATER_LOG)
            .lock()
            .unwrap()
            .push(("later".into(), ctx.attempt(), 0));
        Ok(())
    }
}

#[tokio::test]
async fn scheduled_jobs_do_not_run_early_but_due_ones_do() {
    let file = FileDb::new("scheduled");
    let repo = file.repo().await;
    let far = onrush_jobs::enqueue_in(&repo, Later, Duration::from_secs(3600))
        .await
        .unwrap();
    // Due 50ms from now: must run once the promoter ticks past it.
    let soon = onrush_jobs::enqueue_at(
        &repo,
        Later,
        jiff::Timestamp::now() + jiff::SignedDuration::from_millis(50),
    )
    .await
    .unwrap();

    assert_eq!(state_of(&repo, far.into()).await, JobState::Scheduled);
    assert_eq!(state_of(&repo, soon.into()).await, JobState::Scheduled);

    let handle = JobRunner::new(repo.clone())
        .register::<Later>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the due job to complete", || async {
        onrush_jobs::stats(&repo).await.unwrap().completed == 1
    })
    .await;

    // Give the runner a generous window to (wrongly) run the far-future job.
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.shutdown().await;

    assert_eq!(state_of(&repo, soon.into()).await, JobState::Completed);
    assert_eq!(
        state_of(&repo, far.into()).await,
        JobState::Scheduled,
        "a job scheduled an hour out must not run early"
    );
    assert_eq!(log_of(&LATER_LOG).lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// Unique keys
// ---------------------------------------------------------------------------

static UNIQ_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Uniq {
    n: i64,
}

impl Job for Uniq {
    const NAME: &'static str = "uniq";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&UNIQ_LOG)
            .lock()
            .unwrap()
            .push(("uniq".into(), ctx.attempt(), self.n));
        Ok(())
    }
}

#[tokio::test]
async fn unique_keys_dedupe_while_pending_and_free_up_after() {
    let repo = memory_repo().await;

    let first = onrush_jobs::enqueue_unique(&repo, "digest:7", Uniq { n: 1 })
        .await
        .unwrap();
    assert!(first.inserted());

    // Same key while pending → skipped, reporting the existing job's id.
    let second = onrush_jobs::enqueue_unique(&repo, "digest:7", Uniq { n: 2 })
        .await
        .unwrap();
    assert_eq!(second, UniqueEnqueue::Skipped(first.id()));

    // A different key inserts fine.
    let other = onrush_jobs::enqueue_unique(&repo, "digest:8", Uniq { n: 3 })
        .await
        .unwrap();
    assert!(other.inserted());

    assert_eq!(onrush_jobs::stats(&repo).await.unwrap().available, 2);

    // Run the queue down; the only `n` values performed are 1 and 3.
    let runner = JobRunner::new(repo.clone()).register::<Uniq>();
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!(report.completed, 2);
    let ns: Vec<i64> = log_of(&UNIQ_LOG)
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, n)| *n)
        .collect();
    assert_eq!(ns, vec![1, 3]);

    // Once the keyed job completed, the key is free again.
    let again = onrush_jobs::enqueue_unique(&repo, "digest:7", Uniq { n: 4 })
        .await
        .unwrap();
    assert!(again.inserted());
    assert_ne!(again.id(), first.id());
}

// ---------------------------------------------------------------------------
// Two concurrent runners on one file-backed database never double-claim
// ---------------------------------------------------------------------------

static COUNTED_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Counted {
    n: i64,
}

impl Job for Counted {
    const NAME: &'static str = "counted";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&COUNTED_LOG)
            .lock()
            .unwrap()
            .push(("counted".into(), ctx.attempt(), self.n));
        // A touch of work so claims from the two runners interleave.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let _ = ctx.queue();
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_runners_never_double_claim() {
    const JOBS: i64 = 40;
    let file = FileDb::new("double-claim");
    let repo_a = file.repo().await;
    let repo_b = file.repo().await; // a second pool, like a second process

    for n in 0..JOBS {
        onrush_jobs::enqueue(&repo_a, Counted { n }).await.unwrap();
    }

    let runner_a = JobRunner::new(repo_a.clone())
        .register::<Counted>()
        .concurrency(2)
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    let runner_b = JobRunner::new(repo_b.clone())
        .register::<Counted>()
        .concurrency(2)
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("all 40 jobs to complete across both runners", || async {
        onrush_jobs::stats(&repo_a).await.unwrap().completed == JOBS as u64
    })
    .await;
    runner_a.shutdown().await;
    runner_b.shutdown().await;

    // Every job ran exactly once: 40 distinct `n`s, 40 total executions.
    let ns: Vec<i64> = log_of(&COUNTED_LOG)
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, n)| *n)
        .collect();
    assert_eq!(ns.len(), JOBS as usize, "a job ran twice (or not at all)");
    let distinct: HashSet<i64> = ns.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        JOBS as usize,
        "duplicate executions: {ns:?}"
    );
}

// ---------------------------------------------------------------------------
// Graceful shutdown lets the in-flight job finish
// ---------------------------------------------------------------------------

static SLOW_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Slow {
    ms: u64,
}

impl Job for Slow {
    const NAME: &'static str = "slow";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        tokio::time::sleep(Duration::from_millis(self.ms)).await;
        log_of(&SLOW_LOG)
            .lock()
            .unwrap()
            .push(("slow".into(), ctx.attempt(), 0));
        Ok(())
    }
}

#[tokio::test]
async fn graceful_shutdown_finishes_in_flight_work() {
    let file = FileDb::new("graceful");
    let repo = file.repo().await;
    onrush_jobs::enqueue(&repo, Slow { ms: 400 }).await.unwrap();

    let handle = JobRunner::new(repo.clone())
        .register::<Slow>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the slow job to be claimed", || async {
        onrush_jobs::stats(&repo).await.unwrap().running == 1
    })
    .await;

    // Shut down mid-flight: the worker must finish the job before exiting.
    handle.shutdown().await;

    let stats = onrush_jobs::stats(&repo).await.unwrap();
    assert_eq!(
        stats.completed, 1,
        "in-flight job must finish, not be dropped"
    );
    assert_eq!(stats.running, 0);
    assert_eq!(log_of(&SLOW_LOG).lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// The reaper recovers (or finishes off) stuck `running` jobs
// ---------------------------------------------------------------------------

static REVIVED_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize)]
struct Revived;

impl Job for Revived {
    const NAME: &'static str = "revived";
    const MAX_ATTEMPTS: u32 = 3;

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&REVIVED_LOG).lock().unwrap().push((
            "revived".into(),
            ctx.attempt(),
            ctx.job_id().into(),
        ));
        Ok(())
    }
}

#[tokio::test]
async fn the_reaper_recovers_a_stuck_job() {
    let file = FileDb::new("reaper-recover");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(&repo, Revived).await.unwrap();

    // Simulate a worker that claimed the job and crashed: stuck `running`,
    // attempt already counted, attempted_at far in the past.
    raw_exec(
        &repo,
        &format!(
            "UPDATE onrush_jobs SET state = 'running', attempt = 1, \
             attempted_at = '2020-01-01T00:00:00.000000Z' WHERE id = {}",
            i64::from(id)
        ),
    )
    .await;

    let handle = JobRunner::new(repo.clone())
        .register::<Revived>()
        .poll_interval(Duration::from_millis(10))
        .visibility_timeout(Duration::from_millis(100))
        .start()
        .unwrap();

    eventually(
        "the reaper to release and a worker to finish the job",
        || async { onrush_jobs::stats(&repo).await.unwrap().completed == 1 },
    )
    .await;
    handle.shutdown().await;

    // The re-run was attempt 2: the lost claim still consumed attempt 1.
    let attempts: Vec<u32> = log_of(&REVIVED_LOG)
        .lock()
        .unwrap()
        .iter()
        .map(|(_, attempt, _)| *attempt)
        .collect();
    assert_eq!(attempts, vec![2]);
}

#[tokio::test]
async fn the_reaper_discards_a_stuck_job_with_no_attempts_left() {
    let file = FileDb::new("reaper-discard");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(&repo, Revived).await.unwrap();

    // Stuck on its *final* attempt: the reaper must not re-run it.
    raw_exec(
        &repo,
        &format!(
            "UPDATE onrush_jobs SET state = 'running', attempt = 3, \
             attempted_at = '2020-01-01T00:00:00.000000Z' WHERE id = {}",
            i64::from(id)
        ),
    )
    .await;

    let handle = JobRunner::new(repo.clone())
        .register::<Revived>()
        .poll_interval(Duration::from_millis(10))
        .visibility_timeout(Duration::from_millis(100))
        .start()
        .unwrap();

    eventually("the reaper to discard the exhausted stuck job", || async {
        onrush_jobs::stats(&repo).await.unwrap().discarded == 1
    })
    .await;
    handle.shutdown().await;

    assert_eq!(state_of(&repo, id.into()).await, JobState::Discarded);
    let error = raw_strings(
        &repo,
        &format!("SELECT error FROM onrush_jobs WHERE id = {}", i64::from(id)),
    )
    .await;
    assert!(error[0].contains("visibility timeout"), "{}", error[0]);
}

// ---------------------------------------------------------------------------
// Job::TIMEOUT, start() validation, and the bounded shutdown
// ---------------------------------------------------------------------------

/// Counts dropped `perform` futures: proof that an abort really cancelled them.
static TIMES_OUT_CANCELLED: AtomicUsize = AtomicUsize::new(0);
static HANGS_CANCELLED: AtomicUsize = AtomicUsize::new(0);

struct CountOnDrop(&'static AtomicUsize);

impl Drop for CountOnDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, AtomicOrdering::SeqCst);
    }
}

#[derive(Serialize, Deserialize)]
struct TimesOut;

impl Job for TimesOut {
    const NAME: &'static str = "times_out";
    const MAX_ATTEMPTS: u32 = 2;
    const TIMEOUT: Option<Duration> = Some(Duration::from_millis(100));

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        let _guard = CountOnDrop(&TIMES_OUT_CANCELLED);
        tokio::time::sleep(Duration::from_secs(3600)).await;
        Ok(())
    }

    fn backoff(_attempt: u32) -> Duration {
        Duration::from_secs(3600)
    }
}

#[tokio::test]
async fn a_job_past_its_timeout_is_retried_and_finally_discarded() {
    let file = FileDb::new("timeout");
    let repo = file.repo().await;
    let id = onrush_jobs::enqueue(&repo, TimesOut).await.unwrap();
    let id = i64::from(id);

    let handle = JobRunner::new(repo.clone())
        .register::<TimesOut>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the first attempt to time out", || async {
        state_of(&repo, id).await == JobState::Retryable
    })
    .await;
    let error = raw_strings(
        &repo,
        &format!("SELECT error FROM onrush_jobs WHERE id = {id}"),
    )
    .await;
    assert!(error[0].contains("timed out after 100ms"), "{}", error[0]);
    assert_eq!(TIMES_OUT_CANCELLED.load(AtomicOrdering::SeqCst), 1);

    // Skip the hour-long backoff: the second (final) attempt times out too.
    raw_exec(
        &repo,
        &format!(
            "UPDATE onrush_jobs SET scheduled_at = '2020-01-01T00:00:00.000000Z' WHERE id = {id}"
        ),
    )
    .await;
    eventually("the last attempt to be discarded", || async {
        state_of(&repo, id).await == JobState::Discarded
    })
    .await;
    handle.shutdown().await;

    let error = raw_strings(
        &repo,
        &format!("SELECT error FROM onrush_jobs WHERE id = {id}"),
    )
    .await;
    assert!(error[0].contains("timed out"), "{}", error[0]);
    assert_eq!(TIMES_OUT_CANCELLED.load(AtomicOrdering::SeqCst), 2);
}

#[derive(Serialize, Deserialize)]
struct TimeoutNotBelowVisibility;

impl Job for TimeoutNotBelowVisibility {
    const NAME: &'static str = "timeout_not_below_visibility";
    const TIMEOUT: Option<Duration> = Some(Duration::from_secs(2));

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn start_refuses_a_timeout_that_is_not_below_the_visibility_timeout() {
    let file = FileDb::new("timeout-validate");
    let repo = file.repo().await;
    for visibility in [Duration::from_secs(2), Duration::from_secs(1)] {
        let err = JobRunner::new(repo.clone())
            .register::<TimeoutNotBelowVisibility>()
            .visibility_timeout(visibility)
            .start()
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("TIMEOUT"), "{message}");
        assert!(
            message.contains("timeout_not_below_visibility"),
            "{message}"
        );
    }
    // Strictly below is fine.
    let handle = JobRunner::new(repo)
        .register::<TimeoutNotBelowVisibility>()
        .visibility_timeout(Duration::from_secs(3))
        .start()
        .unwrap();
    handle.shutdown().await;
}

#[derive(Serialize, Deserialize)]
struct ZeroTimeout;

impl Job for ZeroTimeout {
    const NAME: &'static str = "zero_timeout";
    const TIMEOUT: Option<Duration> = Some(Duration::ZERO);

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn start_refuses_a_zero_timeout() {
    let file = FileDb::new("timeout-zero");
    let repo = file.repo().await;
    let err = JobRunner::new(repo)
        .register::<ZeroTimeout>()
        .start()
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("above zero") && err.contains("zero_timeout"),
        "{err}"
    );
}

#[derive(Serialize, Deserialize)]
struct NoTimeout;

impl Job for NoTimeout {
    const NAME: &'static str = "no_timeout";
    const MAX_ATTEMPTS: u32 = 1;

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        Ok(())
    }
}

#[tokio::test]
async fn a_job_without_a_timeout_is_capped_below_the_visibility_timeout() {
    // A 5 s visibility timeout puts the cap at 4.5 s, well clear of the reaper, which only
    // reclaims a row after the full 5 s: the cap, not the reaper, must end the attempt.
    // The outer timeout turns a regression (no cap, a hung shutdown) into a failure.
    tokio::time::timeout(Duration::from_secs(40), async {
        let file = FileDb::new("default-cap");
        let repo = file.repo().await;
        let id = i64::from(onrush_jobs::enqueue(&repo, NoTimeout).await.unwrap());
        let handle = JobRunner::new(repo.clone())
            .register::<NoTimeout>()
            .poll_interval(Duration::from_millis(10))
            .visibility_timeout(Duration::from_secs(5))
            .start()
            .unwrap();
        eventually("the uncapped-by-the-job attempt to time out", || async {
            state_of(&repo, id).await == JobState::Discarded
        })
        .await;
        handle.shutdown().await;
        let error = raw_strings(
            &repo,
            &format!("SELECT error FROM onrush_jobs WHERE id = {id}"),
        )
        .await;
        assert!(error[0].contains("timed out after 4.5s"), "{}", error[0]);
        assert!(error[0].contains("default cap"), "{}", error[0]);
    })
    .await
    .expect("the default cap must end the attempt before the test deadline");
}

#[derive(Serialize, Deserialize)]
struct Hangs;

impl Job for Hangs {
    const NAME: &'static str = "hangs";
    // Opts out of the default cap: the test is about the reaper and the shutdown bound.
    const UNCAPPED: bool = true;

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        let _guard = CountOnDrop(&HANGS_CANCELLED);
        tokio::time::sleep(Duration::from_secs(3600)).await;
        Ok(())
    }
}

#[tokio::test]
async fn shutdown_timeout_aborts_a_hung_job_and_the_reaper_recovers_the_row() {
    let file = FileDb::new("shutdown-timeout");
    let repo = file.repo().await;
    // Four hung jobs on four workers: a limit applied per task in turn would take
    // 4 x 200 ms, past the bound below.
    let id = i64::from(onrush_jobs::enqueue(&repo, Hangs).await.unwrap());
    for _ in 0..3 {
        onrush_jobs::enqueue(&repo, Hangs).await.unwrap();
    }

    let handle = JobRunner::new(repo.clone())
        .register::<Hangs>()
        .concurrency(4)
        .poll_interval(Duration::from_millis(10))
        .visibility_timeout(Duration::from_millis(400))
        .start()
        .unwrap();
    eventually("the hanging jobs to be claimed", || async {
        onrush_jobs::stats(&repo).await.unwrap().running == 4
    })
    .await;

    let started = std::time::Instant::now();
    let drained = handle.shutdown_timeout(Duration::from_millis(200)).await;
    assert!(!drained, "a hung job cannot drain");
    assert!(
        // The limit is shared, not per task: four workers waiting 200 ms each in turn
        // would take 800 ms.
        started.elapsed() < Duration::from_millis(600),
        "shutdown_timeout took {:?}",
        started.elapsed()
    );
    assert_eq!(
        HANGS_CANCELLED.load(AtomicOrdering::SeqCst),
        4,
        "every hung perform is cancelled"
    );
    assert_eq!(state_of(&repo, id).await, JobState::Running);

    // A later runner's reaper releases the row (attempt 1 was consumed) and runs
    // it again as attempt 2.
    let second = JobRunner::new(repo.clone())
        .register::<Hangs>()
        .concurrency(4)
        .poll_interval(Duration::from_millis(10))
        .visibility_timeout(Duration::from_millis(400))
        .start()
        .unwrap();
    eventually("the reaper to release and re-claim the row", || async {
        raw_strings(
            &repo,
            &format!("SELECT CAST(attempt AS TEXT) FROM onrush_jobs WHERE id = {id}"),
        )
        .await
            == ["2"]
            && state_of(&repo, id).await == JobState::Running
    })
    .await;
    assert!(!second.shutdown_timeout(Duration::from_millis(100)).await);
}

#[tokio::test]
async fn shutdown_timeout_returns_true_when_workers_drain_in_time() {
    let file = FileDb::new("shutdown-timeout-ok");
    let repo = file.repo().await;
    let handle = JobRunner::new(repo)
        .register::<Echo>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    assert!(handle.shutdown_timeout(Duration::from_secs(5)).await);
}

// ---------------------------------------------------------------------------
// Unregistered job types are left alone (for another runner), not destroyed
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct SomeoneElses;

impl Job for SomeoneElses {
    const NAME: &'static str = "someone_elses";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn jobs_without_a_registered_handler_are_not_claimed() {
    let file = FileDb::new("foreign");
    let repo = file.repo().await;
    onrush_jobs::enqueue(&repo, SomeoneElses).await.unwrap();
    onrush_jobs::enqueue(&repo, Echo { tag: "mine".into() })
        .await
        .unwrap();

    // This runner only knows `echo` — the other job must stay untouched.
    let handle = JobRunner::new(repo.clone())
        .register::<Echo>()
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("the registered job to complete", || async {
        onrush_jobs::stats(&repo).await.unwrap().completed == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.shutdown().await;

    let stats = onrush_jobs::stats(&repo).await.unwrap();
    assert_eq!(stats.available, 1, "the foreign job must remain available");
    assert_eq!(stats.discarded, 0);
}

// ---------------------------------------------------------------------------
// The test harness: drain + assert_enqueued
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drain_runs_everything_inline_including_scheduled_and_retries() {
    let repo = memory_repo().await;

    onrush_jobs::enqueue(
        &repo,
        Echo {
            tag: "drain-1".into(),
        },
    )
    .await
    .unwrap();
    // Scheduled an hour out: drain ignores schedules and runs it now.
    onrush_jobs::enqueue_in(
        &repo,
        Echo {
            tag: "drain-2".into(),
        },
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    // Fails twice, then succeeds — drain retries inline, immediately.
    onrush_jobs::enqueue(&repo, Flaky { fail_first: 2 })
        .await
        .unwrap();
    // Exhausts its 2 attempts — drain reports it discarded.
    onrush_jobs::enqueue(
        &repo,
        Doomed {
            tag: "drain-doomed".into(),
        },
    )
    .await
    .unwrap();

    let runner = JobRunner::new(repo.clone())
        .register::<Echo>()
        .register::<Flaky>()
        .register::<Doomed>();
    let report = drain(&repo, &runner).await.unwrap();

    assert_eq!(report.completed, 3, "echo ×2 + recovered flaky");
    assert_eq!(report.discarded, 1, "the doomed job");

    let stats = onrush_jobs::stats(&repo).await.unwrap();
    assert_eq!(stats.pending(), 0, "drain leaves nothing runnable behind");
    assert_eq!(stats.completed, 3);
    assert_eq!(stats.discarded, 1);

    // The drained echo jobs really performed.
    let tags: Vec<String> = log_of(&ECHO_LOG)
        .lock()
        .unwrap()
        .iter()
        .filter(|(tag, _, _)| tag.starts_with("drain-"))
        .map(|(tag, _, _)| tag.clone())
        .collect();
    assert_eq!(tags, vec!["drain-1".to_string(), "drain-2".to_string()]);
}

#[tokio::test]
async fn assert_enqueued_returns_args_and_panics_when_empty() {
    let repo = memory_repo().await;

    // Nothing queued yet: the assertion must panic (in a task we can observe).
    {
        let repo = repo.clone();
        let panicked = tokio::spawn(async move {
            let _ = assert_enqueued::<Echo>(&repo).await;
        })
        .await;
        assert!(
            panicked.is_err(),
            "assert_enqueued must panic on an empty queue"
        );
    }
    // And the non-panicking reader reports empty.
    assert!(enqueued::<Echo>(&repo).await.unwrap().is_empty());

    onrush_jobs::enqueue(&repo, Echo { tag: "a".into() })
        .await
        .unwrap();
    onrush_jobs::enqueue_in(&repo, Echo { tag: "b".into() }, Duration::from_secs(60))
        .await
        .unwrap();

    // Both pending jobs come back, oldest first, args intact — scheduled too.
    let queued = assert_enqueued::<Echo>(&repo).await;
    assert_eq!(
        queued.iter().map(|e| e.tag.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
}

// ---------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stats_counts_every_state() {
    let repo = memory_repo().await;

    // Two available, one scheduled.
    onrush_jobs::enqueue(&repo, Echo { tag: "s1".into() })
        .await
        .unwrap();
    onrush_jobs::enqueue(&repo, Echo { tag: "s2".into() })
        .await
        .unwrap();
    onrush_jobs::enqueue_in(&repo, Echo { tag: "s3".into() }, Duration::from_secs(600))
        .await
        .unwrap();
    // Force one row into each remaining state.
    for state in ["running", "completed", "retryable", "discarded"] {
        let id = onrush_jobs::enqueue(
            &repo,
            Echo {
                tag: format!("s-{state}"),
            },
        )
        .await
        .unwrap();
        raw_exec(
            &repo,
            &format!(
                "UPDATE onrush_jobs SET state = '{state}' WHERE id = {}",
                i64::from(id)
            ),
        )
        .await;
    }

    let stats = onrush_jobs::stats(&repo).await.unwrap();
    assert_eq!(stats.available, 2);
    assert_eq!(stats.scheduled, 1);
    assert_eq!(stats.running, 1);
    assert_eq!(stats.completed, 1);
    assert_eq!(stats.retryable, 1);
    assert_eq!(stats.discarded, 1);
    assert_eq!(stats.total(), 7);
    assert_eq!(stats.pending(), 4);

    // An empty table is all zeroes (fresh database).
    let empty = memory_repo().await;
    assert_eq!(
        onrush_jobs::stats(&empty).await.unwrap(),
        onrush_jobs::Stats::default()
    );
}

// ---------------------------------------------------------------------------
// Failure modes of the public surface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_sync_schema_is_an_actionable_error_not_a_panic() {
    // Deliberately no `onrush_jobs::sync_schema`.
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let err = onrush_jobs::enqueue(&repo, Echo { tag: "x".into() })
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("sync_schema"),
        "the error must point at the fix: {err}"
    );
}

#[tokio::test]
async fn a_runner_with_no_jobs_refuses_to_start() {
    let repo = memory_repo().await;
    let err = JobRunner::new(repo).start().unwrap_err();
    assert!(err.to_string().contains("register"), "{err}");
}

#[tokio::test]
async fn a_runner_refuses_in_memory_sqlite_with_an_actionable_error() {
    // Toasty pools `sqlite::memory:` connections, and each *new* pooled
    // connection is a separate empty database — concurrent workers would see
    // missing tables. The runner refuses at boot and points at the fix.
    let repo = memory_repo().await;
    let err = JobRunner::new(repo).register::<Echo>().start().unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("sqlite::memory:"), "{msg}");
    assert!(msg.contains("drain"), "must point tests at drain: {msg}");
}

#[tokio::test]
async fn a_panicking_job_is_a_failure_not_a_dead_worker() {
    static PANICKY_LOG: OnceLock<Log> = OnceLock::new();

    #[derive(Serialize, Deserialize)]
    struct Panicky;

    impl Job for Panicky {
        const NAME: &'static str = "panicky";
        const MAX_ATTEMPTS: u32 = 2;

        async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
            log_of(&PANICKY_LOG).lock().unwrap().push((
                "panicky".into(),
                ctx.attempt(),
                ctx.job_id().into(),
            ));
            panic!("boom on attempt {}", ctx.attempt());
        }

        fn backoff(_attempt: u32) -> Duration {
            Duration::ZERO
        }
    }

    let repo = memory_repo().await;
    let id = onrush_jobs::enqueue(&repo, Panicky).await.unwrap();

    let runner = JobRunner::new(repo.clone()).register::<Panicky>();
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!(report.discarded, 1);

    // Both attempts ran (the panic neither killed the loop nor skipped retries)
    // and the recorded error carries the panic message.
    assert_eq!(log_of(&PANICKY_LOG).lock().unwrap().len(), 2);
    let error = raw_strings(
        &repo,
        &format!("SELECT error FROM onrush_jobs WHERE id = {}", i64::from(id)),
    )
    .await;
    assert!(error[0].contains("boom"), "{}", error[0]);
}

// ---------------------------------------------------------------------------
// Periodic jobs: tick uniqueness, catch-up, the normal lifecycle, the registry
// ---------------------------------------------------------------------------

/// The epoch-aligned tick for `interval`, formatted the way the runner formats
/// unique-key timestamps (fixed-width RFC 3339 UTC, microseconds).
fn aligned_tick(interval_secs: i64) -> String {
    let now = jiff::Timestamp::now().as_second();
    let tick = (now.div_euclid(interval_secs)) * interval_secs;
    jiff::Timestamp::from_second(tick)
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%S.%6fZ")
        .to_string()
}

static HEARTBEAT_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize, Default)]
struct Heartbeat;

impl Job for Heartbeat {
    const NAME: &'static str = "heartbeat";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&HEARTBEAT_LOG).lock().unwrap().push((
            "beat".into(),
            ctx.attempt(),
            ctx.job_id().into(),
        ));
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn periodic_ticks_fire_exactly_once_across_two_runners() {
    let file = FileDb::new("periodic-uniq");
    let repo_a = file.repo().await;
    let repo_b = file.repo().await; // a second pool, like a second process

    // Both runners carry the same schedule — exactly the multi-instance deploy
    // shape. Epoch alignment means they agree on every tick timestamp.
    let every = Schedule::every(Duration::from_millis(50));
    let runner_a = JobRunner::new(repo_a.clone())
        .register_periodic::<Heartbeat>(every.clone())
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    let runner_b = JobRunner::new(repo_b.clone())
        .register_periodic::<Heartbeat>(every)
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    eventually("several heartbeat ticks to complete", || async {
        onrush_jobs::stats(&repo_a).await.unwrap().completed >= 4
    })
    .await;
    runner_a.shutdown().await;
    runner_b.shutdown().await;

    // Every tick produced exactly one row: all unique keys distinct, and every
    // key is this schedule's `periodic:<name>:<tick>` shape.
    let keys = raw_strings(
        &repo_a,
        "SELECT unique_key FROM onrush_jobs WHERE name = 'heartbeat' ORDER BY id",
    )
    .await;
    assert!(keys.len() >= 4, "expected several ticks, got {keys:?}");
    let distinct: HashSet<&String> = keys.iter().collect();
    assert_eq!(
        distinct.len(),
        keys.len(),
        "a tick was enqueued twice: {keys:?}"
    );
    assert!(
        keys.iter().all(|k| k.starts_with("periodic:heartbeat:")),
        "{keys:?}"
    );
}

static CATCHUP_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize, Default)]
struct Catchup;

impl Job for Catchup {
    const NAME: &'static str = "catchup";

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&CATCHUP_LOG).lock().unwrap().push((
            "catchup".into(),
            ctx.attempt(),
            ctx.job_id().into(),
        ));
        Ok(())
    }
}

#[tokio::test]
async fn catch_up_fires_only_the_single_most_recent_tick_and_never_refires() {
    // A 30-day interval: thousands of epoch-aligned ticks lie in the past, as
    // if the runner had been down for all of them. Catch-up must fire exactly
    // one — the most recent — not one per missed tick.
    const INTERVAL_SECS: i64 = 30 * 24 * 3600;
    let file = FileDb::new("periodic-catchup");
    let repo = file.repo().await;

    let handle = JobRunner::new(repo.clone())
        .register_periodic::<Catchup>(Schedule::every(Duration::from_secs(INTERVAL_SECS as u64)))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    eventually("the catch-up tick to complete", || async {
        onrush_jobs::stats(&repo).await.unwrap().completed == 1
    })
    .await;
    handle.shutdown().await;

    let keys = raw_strings(
        &repo,
        "SELECT unique_key FROM onrush_jobs WHERE name = 'catchup'",
    )
    .await;
    assert_eq!(keys.len(), 1, "exactly one catch-up tick: {keys:?}");
    assert_eq!(
        keys[0],
        format!("periodic:catchup:{}", aligned_tick(INTERVAL_SECS))
    );

    // A restart (a fresh runner on the same database) sees the completed tick
    // row — the durable fired-ticks ledger — and does NOT fire it again.
    let repo2 = file.repo().await;
    let handle2 = JobRunner::new(repo2.clone())
        .register_periodic::<Catchup>(Schedule::every(Duration::from_secs(INTERVAL_SECS as u64)))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle2.shutdown().await;

    let stats = onrush_jobs::stats(&repo).await.unwrap();
    assert_eq!(
        stats.completed, 1,
        "the restarted runner must not re-fire the completed tick"
    );
    assert_eq!(log_of(&CATCHUP_LOG).lock().unwrap().len(), 1);
}

static FLAKY_TICK_LOG: OnceLock<Log> = OnceLock::new();

#[derive(Serialize, Deserialize, Default)]
struct FlakyTick;

impl Job for FlakyTick {
    const NAME: &'static str = "flaky_tick";
    const MAX_ATTEMPTS: u32 = 5;

    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        log_of(&FLAKY_TICK_LOG).lock().unwrap().push((
            "flaky-tick".into(),
            ctx.attempt(),
            ctx.job_id().into(),
        ));
        if ctx.attempt() == 1 {
            return Err(onrush_core::Error::internal("first tick attempt fails"));
        }
        Ok(())
    }

    fn backoff(_attempt: u32) -> Duration {
        Duration::ZERO
    }
}

#[tokio::test]
async fn periodic_enqueues_flow_through_the_normal_retry_lifecycle() {
    // One catch-up tick (30-day interval), whose perform fails once: the row
    // must go retryable and be re-attempted like any other job — and the
    // retry must NOT mint a second tick row.
    let file = FileDb::new("periodic-retry");
    let repo = file.repo().await;

    let handle = JobRunner::new(repo.clone())
        .register_periodic::<FlakyTick>(Schedule::every(Duration::from_secs(30 * 24 * 3600)))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    eventually("the tick to retry and complete", || async {
        onrush_jobs::stats(&repo).await.unwrap().completed == 1
    })
    .await;
    handle.shutdown().await;

    let attempts: Vec<u32> = log_of(&FLAKY_TICK_LOG)
        .lock()
        .unwrap()
        .iter()
        .map(|(_, attempt, _)| *attempt)
        .collect();
    assert_eq!(attempts, vec![1, 2], "failed once, then retried");
    let rows = raw_strings(
        &repo,
        "SELECT unique_key FROM onrush_jobs WHERE name = 'flaky_tick'",
    )
    .await;
    assert_eq!(rows.len(), 1, "the retry reused the tick's row: {rows:?}");
}

#[derive(Serialize, Deserialize, Default)]
struct Nightly;

impl Job for Nightly {
    const NAME: &'static str = "nightly_registry_probe";
    const QUEUE: &'static str = "reports";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn periodic_schedules_are_exposed_while_the_runner_runs() {
    let file = FileDb::new("periodic-registry");
    let repo = file.repo().await;

    let handle = JobRunner::new(repo.clone())
        .register_periodic::<Nightly>(Schedule::cron("0 2 * * *"))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    // Visible while running (filtered by name: other periodic tests share the
    // process-wide registry).
    let mine: Vec<_> = onrush_jobs::periodic_schedules()
        .into_iter()
        .filter(|s| s.job == "nightly_registry_probe")
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].queue, "reports");
    assert_eq!(mine[0].schedule, "cron 0 2 * * *");
    let next_at = mine[0].next_at.as_deref().expect("a next occurrence");
    assert!(
        next_at.ends_with('Z') && next_at.contains("T02:00:00"),
        "next_at should be the next 02:00 UTC: {next_at}"
    );
    assert_eq!(mine[0].zone, "UTC");

    // Gone once the handle is dropped (shutdown consumes and drops it).
    handle.shutdown().await;
    assert!(
        onrush_jobs::periodic_schedules()
            .iter()
            .all(|s| s.job != "nightly_registry_probe"),
        "shutdown must withdraw the runner's schedules"
    );
}

/// The tick keys (`periodic:<name>:<instant>`) of the probe job, oldest first.
async fn nightly_ticks(repo: &Repo) -> Vec<String> {
    raw_strings(
        repo,
        "SELECT unique_key FROM onrush_jobs WHERE name = 'nightly_registry_probe' ORDER BY unique_key",
    )
    .await
    .into_iter()
    .map(|k| k.trim_start_matches("periodic:nightly_registry_probe:").to_string())
    .collect()
}

/// Start a runner over a fresh pool of the same file, in the Warsaw zone, on the shared test
/// clock. A fresh pool is a restart.
async fn warsaw_runner(
    file: &FileDb,
    clock: &onrush_core::Clock,
) -> (Repo, onrush_jobs::JobRunnerHandle) {
    let repo = file.repo().await;
    repo.use_clock(clock.clone());
    repo.use_time_zone(onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap());
    let handle = JobRunner::new(repo.clone())
        .register_periodic::<Nightly>(Schedule::cron("0 2 * * *"))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    (repo, handle)
}

fn epoch_of(utc: &str) -> i64 {
    utc.parse::<jiff::Timestamp>().unwrap().as_second()
}

#[tokio::test]
async fn zoned_cron_fires_once_per_local_day_across_both_clock_changes_and_restarts() {
    let file = FileDb::new("periodic-zoned");
    let clock = onrush_core::Clock::for_test();
    clock.set(epoch_of("2026-03-28T12:00:00Z"));
    let (repo, handle) = warsaw_runner(&file, &clock).await;

    // 02:00 CET of 2026-03-28 is 01:00Z: the catch-up tick.
    eventually("the first tick", || async {
        nightly_ticks(&repo).await == ["2026-03-28T01:00:00.000000Z"]
    })
    .await;

    // 2026-03-29: 02:00 does not exist (CET -> CEST). The tick is the end of the gap, 01:00Z.
    clock.set(epoch_of("2026-03-29T00:59:00Z"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        nightly_ticks(&repo).await.len(),
        1,
        "nothing before the gap ends"
    );
    clock.set(epoch_of("2026-03-29T01:00:00Z"));
    eventually("the tick at the end of the gap", || async {
        nightly_ticks(&repo).await.len() == 2
    })
    .await;
    // Past 03:00 CEST, and a restart on the same database: still one tick for the day.
    handle.shutdown().await;
    clock.set(epoch_of("2026-03-29T09:00:00Z"));
    let (repo, handle) = warsaw_runner(&file, &clock).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        nightly_ticks(&repo).await.len(),
        2,
        "a restart fires nothing twice"
    );

    // 2026-10-25: 02:00 happens twice (CEST then CET). One tick, at the first 02:00 (00:00Z).
    clock.set(epoch_of("2026-10-25T00:00:00Z"));
    eventually("the tick of the repeated hour", || async {
        nightly_ticks(&repo).await.len() == 3
    })
    .await;
    clock.set(epoch_of("2026-10-25T01:10:00Z")); // 02:10 CET, the second pass
    tokio::time::sleep(Duration::from_millis(100)).await;
    handle.shutdown().await;
    let (repo, handle) = warsaw_runner(&file, &clock).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        nightly_ticks(&repo).await.len(),
        3,
        "the second 02:00 does not fire"
    );

    // The next day: 02:00 CET is 01:00Z.
    clock.set(epoch_of("2026-10-26T01:00:00Z"));
    eventually("the next day's tick", || async {
        nightly_ticks(&repo).await.len() == 4
    })
    .await;
    handle.shutdown().await;
    assert_eq!(
        nightly_ticks(&repo).await,
        [
            "2026-03-28T01:00:00.000000Z",
            "2026-03-29T01:00:00.000000Z",
            "2026-10-25T00:00:00.000000Z",
            "2026-10-26T01:00:00.000000Z",
        ]
    );
}

/// Start a runner on `repo` (a fresh pool is a restart), in `zone`, with `schedule`.
fn runner_in(
    repo: &Repo,
    clock: &onrush_core::Clock,
    zone: &str,
    schedule: Schedule,
) -> onrush_jobs::JobRunnerHandle {
    repo.use_clock(clock.clone());
    repo.use_time_zone(onrush_core::time::TimeZone::parse(zone).unwrap());
    JobRunner::new(repo.clone())
        .register_periodic::<Nightly>(schedule)
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap()
}

/// The cases of [`a_changed_zone_does_not_fire_a_tick_older_than_the_ledger`]: `(zone, time of
/// the deploy, the first tick of the new schedule)`. East and west of UTC.
const ZONE_UPGRADES: [(&str, &str, &str); 2] = [
    // Warsaw, winter: 02:00 CET is 01:00Z. The old 02:00Z tick ran; deploy at 10:00Z.
    (
        "Europe/Warsaw",
        "2026-01-10T10:00:00Z",
        "2026-01-11T01:00:00.000000Z",
    ),
    // New York, winter: 02:00 EST is 07:00Z. The old 02:00Z tick ran; deploy at 05:00Z, when
    // the latest local 02:00 is the one of the day before (07:00Z of the 9th).
    (
        "America/New_York",
        "2026-01-10T05:00:00Z",
        "2026-01-10T07:00:00.000000Z",
    ),
];

/// An app in a zone other than UTC upgrades from 0.34 (cron in UTC) to 0.35 (cron in the app
/// zone). The ledger holds the UTC tick of the deploy day. The latest past occurrence of the new
/// schedule is earlier than that tick, so it must not fire on boot: ticks of one job only move
/// forward. `connect` opens a fresh pool on one empty database.
async fn zone_upgrade_case<F, Fut>(connect: F, zone: &str, deploy: &str, next: &str)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Repo>,
{
    let clock = onrush_core::Clock::for_test();
    clock.set(epoch_of("2026-01-10T03:00:00Z"));
    // 0.34: the expression read in UTC.
    let repo = connect().await;
    let handle = runner_in(&repo, &clock, zone, Schedule::cron_utc("0 2 * * *"));
    eventually("the old UTC tick", || async {
        nightly_ticks(&repo).await == ["2026-01-10T02:00:00.000000Z"]
    })
    .await;
    handle.shutdown().await;

    // 0.35: the same text in the app zone, on the same database.
    clock.set(epoch_of(deploy));
    let repo = connect().await;
    let handle = runner_in(&repo, &clock, zone, Schedule::cron("0 2 * * *"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        nightly_ticks(&repo).await,
        ["2026-01-10T02:00:00.000000Z"],
        "{zone}: the upgrade fires no second run for the deploy day"
    );
    clock.set(epoch_of(next) + 1);
    eventually("the first local tick", || async {
        nightly_ticks(&repo).await.len() == 2
    })
    .await;
    handle.shutdown().await;
    assert_eq!(
        nightly_ticks(&repo).await,
        ["2026-01-10T02:00:00.000000Z", next],
        "{zone}"
    );
}

#[tokio::test]
async fn a_changed_zone_does_not_fire_a_tick_older_than_the_ledger() {
    for (zone, deploy, next) in ZONE_UPGRADES {
        let file = FileDb::new("periodic-zone-upgrade");
        zone_upgrade_case(|| file.repo(), zone, deploy, next).await;
    }
}

#[tokio::test]
#[ignore = "requires real PostgreSQL and TEST_DATABASE_URL; run this release gate explicitly"]
async fn a_changed_zone_does_not_fire_a_tick_older_than_the_ledger_postgres() {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is mandatory for the PostgreSQL release gate");
    assert!(
        url.starts_with("postgres://") || url.starts_with("postgresql://"),
        "the PostgreSQL release gate requires a PostgreSQL URL"
    );
    let _gate = postgres_gate().await;
    let connect = || async {
        let repo = Repo::builder().connect(&url).await.unwrap();
        onrush_jobs::sync_schema(&repo).await.unwrap();
        repo
    };
    for (zone, deploy, next) in ZONE_UPGRADES {
        raw_exec(&connect().await, "DELETE FROM onrush_jobs").await;
        zone_upgrade_case(connect, zone, deploy, next).await;
    }
}

#[tokio::test]
async fn cron_utc_ignores_the_zone_and_the_list_names_the_zone() {
    let file = FileDb::new("periodic-zone-list");
    let repo = file.repo().await;
    repo.use_time_zone(onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap());
    let clock = onrush_core::Clock::for_test();
    clock.set(epoch_of("2026-07-10T00:00:00Z"));
    repo.use_clock(clock);
    let runner =
        JobRunner::new(repo.clone()).register_periodic::<Nightly>(Schedule::cron("0 2 * * *"));
    let listed = runner.periodic_schedules();
    assert_eq!(listed[0].zone, "Europe/Warsaw");
    assert!(
        listed[0]
            .next_at
            .as_deref()
            .unwrap()
            .starts_with("2026-07-11T00:00:00")
    );
    // The same text with `cron_utc` stays at 02:00 UTC in the same zone.
    let runner =
        JobRunner::new(repo.clone()).register_periodic::<Nightly>(Schedule::cron_utc("0 2 * * *"));
    let listed = runner.periodic_schedules();
    assert_eq!(listed[0].zone, "UTC");
    assert_eq!(listed[0].schedule, "cron 0 2 * * * (UTC)");
    assert!(
        listed[0]
            .next_at
            .as_deref()
            .unwrap()
            .starts_with("2026-07-10T02:00:00")
    );
}

#[derive(Serialize, Deserialize, Default)]
struct ZonedListProbe;

impl Job for ZonedListProbe {
    const NAME: &'static str = "zoned_list_probe";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

/// The free `periodic_schedules()` (what introspection reads) uses the clock and the zone of the
/// repo of the started runner, not the system clock and UTC.
#[tokio::test]
async fn the_free_schedule_list_reads_the_clock_and_zone_of_the_runner() {
    let file = FileDb::new("periodic-free-list");
    let repo = file.repo().await;
    repo.use_time_zone(onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap());
    let clock = onrush_core::Clock::for_test();
    clock.set(epoch_of("2030-07-10T00:00:00Z"));
    repo.use_clock(clock);
    let handle = JobRunner::new(repo)
        .register_periodic::<ZonedListProbe>(Schedule::cron("0 2 * * *"))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    let mine: Vec<_> = onrush_jobs::periodic_schedules()
        .into_iter()
        .filter(|s| s.job == "zoned_list_probe")
        .collect();
    handle.shutdown().await;
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(mine[0].zone, "Europe/Warsaw");
    assert_eq!(
        mine[0].next_at.as_deref(),
        Some("2030-07-11T00:00:00.000000Z"),
        "02:00 CEST of the next day, by the settable clock"
    );
}

#[tokio::test]
async fn runner_lists_its_periodic_schedules_without_starting() {
    let file = FileDb::new("periodic-runner-list");
    let repo = file.repo().await;

    let runner = JobRunner::new(repo).register_periodic::<Nightly>(Schedule::cron("0 2 * * *"));
    let listed = runner.periodic_schedules();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].job, "nightly_registry_probe");
    assert_eq!(listed[0].queue, "reports");
    assert_eq!(listed[0].schedule, "cron 0 2 * * *");
    assert!(
        listed[0]
            .next_at
            .as_deref()
            .is_some_and(|t| t.contains("T02:00:00"))
    );
}

// ---------------------------------------------------------------------------
// The migrations differ ignores the jobs table
// ---------------------------------------------------------------------------

mod differ {
    use super::*;
    use onrush_orm::Resource;

    /// A model the app declares — the differ plans for *its* table only.
    #[derive(Clone, toasty::Model, Resource)]
    struct DifferGizmo {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        #[rush(required)]
        name: String,
    }

    #[tokio::test]
    async fn db_diff_leaves_onrush_jobs_alone() {
        let file = FileDb::new("differ");
        let repo = Repo::builder()
            .register::<DifferGizmo>()
            .connect(&file.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        onrush_jobs::sync_schema(&repo).await.unwrap();
        onrush_jobs::enqueue(&repo, Echo { tag: "diff".into() })
            .await
            .unwrap();

        // The differ plans a CREATE for `onrush_jobs` only when the database
        // lacks it (a table of an extension). Here the table exists: no CREATE,
        // no ALTER, and crucially no destructive drop suggestions.
        let plan = onrush_orm::migrations::diff(&repo).await.unwrap();
        assert!(
            plan.is_empty(),
            "db diff must ignore the jobs table, planned: {}",
            plan.summary()
        );
        let sql = plan.to_sql();
        assert!(!sql.contains("onrush_jobs"), "{sql}");
    }
}

// Deterministic real-worker claim fencing: each execution pauses at a semaphore,
// allowing the test to reap/cancel/reclaim before releasing the stale outcome.
mod claim_fencing {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    struct Control {
        calls: AtomicUsize,
        started: Semaphore,
        first: Semaphore,
        second: Semaphore,
    }
    static CONTROLS: OnceLock<Mutex<std::collections::HashMap<String, Arc<Control>>>> =
        OnceLock::new();
    #[derive(Serialize, Deserialize)]
    struct Fenced {
        tag: String,
        fail: bool,
    }
    impl Job for Fenced {
        const NAME: &'static str = "audit_fenced_attempt";
        async fn perform(self, _: &JobContext) -> onrush_core::Result<()> {
            let control = CONTROLS.get().unwrap().lock().unwrap()[&self.tag].clone();
            let call = control.calls.fetch_add(1, Ordering::SeqCst);
            control.started.add_permits(1);
            if call == 0 {
                control.first.acquire().await.unwrap().forget();
                if self.fail {
                    return Err(onrush_core::Error::internal("obsolete failure"));
                }
            } else {
                control.second.acquire().await.unwrap().forget();
            }
            Ok(())
        }
    }
    async fn started(c: &Control) {
        tokio::time::timeout(Duration::from_secs(10), c.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }
    async fn check(repo: Repo) {
        for cancelled in [false, true] {
            for fail in [false, true] {
                let tag = format!("{}-{cancelled}-{fail}", rand::random::<u64>());
                let control = Arc::new(Control {
                    calls: AtomicUsize::new(0),
                    started: Semaphore::new(0),
                    first: Semaphore::new(0),
                    second: Semaphore::new(0),
                });
                CONTROLS
                    .get_or_init(Mutex::default)
                    .lock()
                    .unwrap()
                    .insert(tag.clone(), control.clone());
                let id = onrush_jobs::enqueue(
                    &repo,
                    Fenced {
                        tag: tag.clone(),
                        fail,
                    },
                )
                .await
                .unwrap();
                if cancelled && fail {
                    raw_exec(
                        &repo,
                        &format!(
                            "UPDATE onrush_jobs SET max_attempts = 1 WHERE id = {}",
                            id.0
                        ),
                    )
                    .await;
                }
                let make = || {
                    JobRunner::new(repo.clone())
                        .register::<Fenced>()
                        .concurrency(1)
                        .poll_interval(Duration::from_millis(10))
                        .visibility_timeout(Duration::from_secs(3600))
                };
                let first = make().start().unwrap();
                started(&control).await;
                // Initiate graceful shutdown while attempt 1 is still paused.
                let shutdown = tokio::spawn(first.shutdown());
                tokio::task::yield_now().await;
                if cancelled {
                    assert!(onrush_jobs::cancel(&repo, id.0, "operator").await.unwrap());
                    assert!(onrush_jobs::retry(&repo, id.0).await.unwrap());
                } else {
                    // The second runner's real maintenance loop reaps this claim.
                    raw_exec(&repo, &format!("UPDATE onrush_jobs SET attempted_at = '2000-01-01T00:00:00.000000Z' WHERE id = {}", id.0)).await;
                }
                let second = make().start().unwrap();
                started(&control).await;
                control.first.add_permits(1);
                shutdown.await.unwrap();
                assert_eq!(
                    state_of(&repo, id.0).await,
                    JobState::Running,
                    "stale outcome changed the current claim"
                );
                control.second.add_permits(1);
                eventually("second claim completes", || async {
                    state_of(&repo, id.0).await == JobState::Completed
                })
                .await;
                second.shutdown().await;
                CONTROLS.get().unwrap().lock().unwrap().remove(&tag);
            }
        }
    }
    #[tokio::test]
    async fn stale_claims_cannot_change_reaped_or_manually_retried_jobs_sqlite() {
        let db = FileDb::new("fence");
        check(db.repo().await).await;
    }
    #[tokio::test]
    #[ignore = "requires real PostgreSQL and TEST_DATABASE_URL; run this release gate explicitly"]
    async fn stale_claims_cannot_change_reaped_or_manually_retried_jobs_postgres() {
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("TEST_DATABASE_URL is mandatory for the PostgreSQL release gate");
        assert!(
            url.starts_with("postgres://") || url.starts_with("postgresql://"),
            "the PostgreSQL release gate requires a PostgreSQL URL"
        );
        let _gate = postgres_gate().await;
        let repo = Repo::builder().connect(&url).await.unwrap();
        onrush_jobs::sync_schema(&repo).await.unwrap();
        raw_exec(&repo, "DELETE FROM onrush_jobs").await;
        check(repo).await;
    }
}

// Rows written before the chrono -> jiff swap. The literals below are the exact
// text the chrono-era code stored (`to_rfc3339_opts(SecondsFormat::Micros, true)`
// for every timestamp column, and `periodic:<name>:<that text>` for a tick key),
// so a rolling deploy where old and new runners share one table keeps promoting,
// ordering and deduplicating the same rows.
mod pre_jiff_rows {
    use super::*;

    static OLD_ROW_LOG: OnceLock<Log> = OnceLock::new();

    #[derive(Serialize, Deserialize)]
    struct OldRow {
        tag: String,
    }
    impl Job for OldRow {
        const NAME: &'static str = "compat_old_row";
        async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
            log_of(&OLD_ROW_LOG).lock().unwrap().push((
                self.tag,
                ctx.attempt(),
                ctx.job_id().into(),
            ));
            Ok(())
        }
    }

    /// Never registered on a runner: these rows only exercise the column order.
    #[derive(Serialize, Deserialize)]
    struct Ordered {
        tag: String,
    }
    impl Job for Ordered {
        const NAME: &'static str = "compat_order";
        async fn perform(self, _: &JobContext) -> onrush_core::Result<()> {
            Ok(())
        }
    }

    static OLD_TICK_LOG: OnceLock<Log> = OnceLock::new();

    #[derive(Serialize, Deserialize, Default)]
    struct OldTick;
    impl Job for OldTick {
        const NAME: &'static str = "compat_tick";
        async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
            log_of(&OLD_TICK_LOG).lock().unwrap().push((
                "tick".into(),
                ctx.attempt(),
                ctx.job_id().into(),
            ));
            Ok(())
        }
    }

    /// An `every` interval whose current tick is the fixed instant
    /// 1234567890 (2009-02-13T23:31:30Z) until 2048.
    const TICK_INTERVAL_SECS: u64 = 1_234_567_890;
    const OLD_TICK_KEY: &str = "periodic:compat_tick:2009-02-13T23:31:30.000000Z";

    fn insert_old(
        name: &str,
        tag: &str,
        state: &str,
        key: Option<&str>,
        scheduled_at: &str,
    ) -> String {
        let key = key.map_or("NULL".to_string(), |k| format!("'{k}'"));
        format!(
            "INSERT INTO onrush_jobs \
             (name, queue, args, state, attempt, max_attempts, unique_key, inserted_at, scheduled_at) \
             VALUES ('{name}', 'default', '{{\"tag\":\"{tag}\"}}', '{state}', 0, 5, {key}, \
             '2024-01-02T03:04:05.123456Z', '{scheduled_at}')"
        )
    }

    fn at(secs: i64, nanos: i32) -> jiff::Timestamp {
        jiff::Timestamp::new(secs, nanos).unwrap()
    }

    async fn check(repo: Repo) {
        assert!(
            jiff::Timestamp::now().as_second() < 2 * TICK_INTERVAL_SECS as i64,
            "OLD_TICK_KEY assumes the current tick is 1234567890; pick a new interval"
        );

        // 1. Ordering: old-written and new-written rows interleave chronologically.
        // 2999-01-01T00:00:00Z is 32472144000.
        const BASE: i64 = 32_472_144_000;
        raw_exec(
            &repo,
            &insert_old(
                "compat_order",
                "o1",
                "scheduled",
                None,
                "2999-01-01T00:00:00.000001Z",
            ),
        )
        .await;
        raw_exec(
            &repo,
            &insert_old(
                "compat_order",
                "o2",
                "scheduled",
                None,
                "2999-01-01T00:00:01.000000Z",
            ),
        )
        .await;
        for (tag, nanos) in [("n1", 500), ("n2", 500_000_000), ("n3", 999_999_999)] {
            onrush_jobs::enqueue_at(&repo, Ordered { tag: tag.into() }, at(BASE, nanos))
                .await
                .unwrap();
        }
        let order = raw_strings(
            &repo,
            "SELECT args FROM onrush_jobs WHERE name = 'compat_order' ORDER BY scheduled_at, id",
        )
        .await;
        let tags: Vec<String> = order
            .iter()
            .map(|a| serde_json::from_str::<Ordered>(a).unwrap().tag)
            .collect();
        assert_eq!(tags, ["n1", "o1", "n2", "n3", "o2"]);
        let stored = raw_strings(
            &repo,
            "SELECT scheduled_at FROM onrush_jobs WHERE name = 'compat_order' ORDER BY scheduled_at, id",
        )
        .await;
        assert_eq!(
            stored,
            [
                "2999-01-01T00:00:00.000000Z",
                "2999-01-01T00:00:00.000001Z",
                "2999-01-01T00:00:00.500000Z",
                "2999-01-01T00:00:00.999999Z",
                "2999-01-01T00:00:01.000000Z",
            ]
        );

        // 2. Promotion: an old-written past row runs, an old-written future row waits.
        raw_exec(
            &repo,
            &insert_old(
                "compat_old_row",
                "past",
                "scheduled",
                None,
                "2000-01-01T00:00:00.123456Z",
            ),
        )
        .await;
        raw_exec(
            &repo,
            &insert_old(
                "compat_old_row",
                "future",
                "scheduled",
                None,
                "2999-12-31T23:59:59.999999Z",
            ),
        )
        .await;

        // 3. Tick dedup: the old runner already fired (and finished) this tick.
        raw_exec(
            &repo,
            &insert_old(
                "compat_tick",
                "x",
                "completed",
                Some(OLD_TICK_KEY),
                "2009-02-13T23:31:30.000000Z",
            ),
        )
        .await;

        let handle = JobRunner::new(repo.clone())
            .register::<OldRow>()
            .register_periodic::<OldTick>(Schedule::every(Duration::from_secs(TICK_INTERVAL_SECS)))
            .poll_interval(Duration::from_millis(10))
            .start()
            .unwrap();
        eventually("the past old-format row to run", || async {
            log_of(&OLD_ROW_LOG)
                .lock()
                .unwrap()
                .iter()
                .any(|(tag, ..)| tag == "past")
        })
        .await;
        // A few more maintenance passes for the periodic loop to (not) fire.
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.shutdown().await;

        let ran: Vec<String> = log_of(&OLD_ROW_LOG)
            .lock()
            .unwrap()
            .iter()
            .map(|(t, ..)| t.clone())
            .collect();
        assert_eq!(ran, ["past"], "the future old-format row must not run");
        let future_state = raw_strings(
            &repo,
            "SELECT state FROM onrush_jobs WHERE name = 'compat_old_row' AND args LIKE '%future%'",
        )
        .await;
        assert_eq!(future_state, ["scheduled"]);

        let keys = raw_strings(
            &repo,
            "SELECT unique_key FROM onrush_jobs WHERE name = 'compat_tick'",
        )
        .await;
        assert_eq!(
            keys,
            [OLD_TICK_KEY],
            "the tick the old code fired must not re-fire"
        );
        assert!(log_of(&OLD_TICK_LOG).lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pre_jiff_rows_promote_order_and_dedupe_sqlite() {
        let db = FileDb::new("pre-jiff");
        check(db.repo().await).await;
    }

    #[tokio::test]
    #[ignore = "requires real PostgreSQL and TEST_DATABASE_URL; run this release gate explicitly"]
    async fn pre_jiff_rows_promote_order_and_dedupe_postgres() {
        let url = std::env::var("TEST_DATABASE_URL")
            .expect("TEST_DATABASE_URL is mandatory for the PostgreSQL release gate");
        assert!(
            url.starts_with("postgres://") || url.starts_with("postgresql://"),
            "the PostgreSQL release gate requires a PostgreSQL URL"
        );
        let _gate = postgres_gate().await;
        let repo = Repo::builder().connect(&url).await.unwrap();
        onrush_jobs::sync_schema(&repo).await.unwrap();
        raw_exec(&repo, "DELETE FROM onrush_jobs").await;
        check(repo).await;
    }
}
