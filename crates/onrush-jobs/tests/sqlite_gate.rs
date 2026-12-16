//! The job runner on a SQLite *file* database shares the write gate of `Repo::transaction`.
//!
//! `Repo::transaction` queues SQLite writers on an async gate, because the driver waits for a
//! held lock by blocking its thread. The runner's own writes (claim, complete, ...) must queue
//! on the same gate. If they do not, they block the runtime threads in the busy handler while
//! the gated transaction of a job waits for a thread, and the stall lasts for the 5 s busy
//! timeout. Six tiny jobs then take 5 s instead of tens of milliseconds.

#[path = "common/in_tx_cases.rs"]
mod cases;

use std::time::{Duration, Instant};

use cases::Parcel;
use onrush_core::Result;
use onrush_jobs::{Job, JobContext, JobRunner};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
struct CountInATransaction;

impl Job for CountInATransaction {
    const NAME: &'static str = "count_in_a_transaction";
    async fn perform(self, ctx: &JobContext) -> Result<()> {
        ctx.repo()
            .transaction(async |tx| tx.count::<Parcel>().await.map(|_| ()))
            .await
    }
}

/// Two workers on a two-thread runtime: the shape that stalls without the shared gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_small_transactional_jobs_finish_quickly_on_a_sqlite_file() {
    let (repo, dir) = cases::sqlite_repo("gate").await;
    let mut worst = Duration::ZERO;
    for _round in 0..3 {
        for _ in 0..6 {
            onrush_jobs::enqueue(&repo, CountInATransaction)
                .await
                .unwrap();
        }
        let started = Instant::now();
        let handle = JobRunner::new(repo.clone())
            .register::<CountInATransaction>()
            .concurrency(2)
            .poll_interval(Duration::from_millis(20))
            .start()
            .unwrap();
        loop {
            let stats = onrush_jobs::stats(&repo).await.unwrap();
            if (stats.available == 0 && stats.running == 0) || started.elapsed().as_secs() > 20 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.shutdown().await;
        worst = worst.max(started.elapsed());
    }
    let _ = std::fs::remove_dir_all(dir);
    assert!(
        worst < Duration::from_secs(2),
        "six tiny jobs took {worst:?} in the worst round"
    );
}

/// Every write path of the framework queues on the gate. A held permit makes each of them
/// time out with a `503` (a short `write_wait`); a path that skipped the gate would not wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_outside_a_transaction_queue_on_the_write_gate() {
    use onrush_core::Error;
    use onrush_orm::Repo;
    use std::collections::BTreeMap;

    let dir = onrush_test::unique_temp_dir("jobs-gate-held");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .register::<Parcel>()
        .write_wait(Duration::from_millis(150))
        .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    let params: BTreeMap<String, String> = [("name".to_string(), "box".to_string())].into();
    let parcel = repo.create::<Parcel>(&params).await.unwrap();

    let permit = repo.write_permit().await.unwrap();
    let busy = |what: &str, outcome: Result<()>| match outcome {
        Err(Error::ServiceUnavailable(_)) => {}
        other => panic!("{what} did not wait for the write gate: {other:?}"),
    };
    busy("create", repo.create::<Parcel>(&params).await.map(|_| ()));
    busy(
        "update",
        repo.update::<Parcel>(parcel.id, &params).await.map(|_| ()),
    );
    busy(
        "destroy",
        repo.destroy::<Parcel>(parcel.id).await.map(|_| ()),
    );
    busy(
        "destroy_all",
        repo.query::<Parcel>().destroy_all().await.map(|_| ()),
    );
    busy(
        "enqueue",
        onrush_jobs::enqueue(&repo, CountInATransaction)
            .await
            .map(|_| ()),
    );
    // Reads are not gated.
    repo.list::<Parcel>().await.unwrap();
    onrush_jobs::stats(&repo).await.unwrap();

    drop(permit);
    repo.create::<Parcel>(&params).await.unwrap();
    onrush_jobs::enqueue(&repo, CountInATransaction)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// The job ends while another writer holds the gate past `write_wait`. Its outcome waits for
/// the gate again: the job completes once. A lost outcome would leave the row `running`
/// until the reaper runs the job a second time.
#[derive(Default, Serialize, Deserialize)]
struct EndsWhileTheGateIsHeld;

impl Job for EndsWhileTheGateIsHeld {
    const NAME: &'static str = "ends_while_the_gate_is_held";
    async fn perform(self, ctx: &JobContext) -> Result<()> {
        let repo = ctx.repo().clone();
        let (held, is_held) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            repo.transaction(async |_tx| {
                let _ = held.send(());
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(())
            })
            .await
        });
        let _ = is_held.await;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_outcome_outlasts_a_long_hold_of_the_write_gate() {
    use onrush_orm::Repo;

    let dir = onrush_test::unique_temp_dir("jobs-gate-outcome");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .write_wait(Duration::from_millis(100))
        .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
        .await
        .unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    onrush_jobs::enqueue(&repo, EndsWhileTheGateIsHeld)
        .await
        .unwrap();
    let handle = JobRunner::new(repo.clone())
        .register::<EndsWhileTheGateIsHeld>()
        .concurrency(1)
        .poll_interval(Duration::from_millis(20))
        .start()
        .unwrap();
    let started = Instant::now();
    let stats = loop {
        let stats = onrush_jobs::stats(&repo).await.unwrap();
        if stats.completed == 1 || started.elapsed().as_secs() > 5 {
            break stats;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(stats.completed, 1, "the outcome was lost: {stats:?}");
    assert_eq!(stats.running, 0, "{stats:?}");
}
