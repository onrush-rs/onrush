//! A job reads the zone and the clock of its app, and its schedule follows the clock.

use std::sync::Mutex;
use std::time::Duration;

use onrush_core::Clock;
use onrush_core::time::TimeZone;
use onrush_jobs::testing::drain;
use onrush_jobs::{Job, JobContext, JobRunner};
use onrush_orm::Repo;
use serde::{Deserialize, Serialize};

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[derive(Serialize, Deserialize)]
struct Where;

impl Job for Where {
    const NAME: &'static str = "clock_where";
    async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
        SEEN.lock().unwrap().push(format!(
            "{} {} {}",
            ctx.time_zone().name(),
            ctx.today().date(),
            ctx.clock().now_secs()
        ));
        Ok(())
    }
}

// 2026-12-09 23:30 in Warsaw is still 22:30 UTC the same day; 2026-12-10 00:30 Warsaw is
// 23:30 UTC on the 9th.
const DEC_9_2330_UTC: i64 = 1_796_859_000;

#[tokio::test]
async fn a_job_sees_the_zone_and_the_clock_of_the_app() {
    let dir = onrush_test::unique_temp_dir("jobs-clock");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .connect(&format!("sqlite:{}", dir.join("jobs.sqlite").display()))
        .await
        .unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    let clock = Clock::for_test();
    repo.use_clock(clock.clone());
    repo.use_time_zone(TimeZone::parse("Europe/Warsaw").unwrap());
    clock.set(DEC_9_2330_UTC);

    onrush_jobs::enqueue(&repo, Where).await.unwrap();
    onrush_jobs::enqueue_in(&repo, Where, Duration::from_secs(3600))
        .await
        .unwrap();
    // The schedule follows the clock of the app: 2026-12-09T23:30:00Z plus one hour.
    let rows = onrush_jobs::recent_active(&repo, 10).await.unwrap();
    let mut rows: Vec<_> = rows
        .iter()
        .map(|j| (j.scheduled_at.as_str(), j.state.as_str()))
        .collect();
    rows.sort();
    assert_eq!(rows[0].0, "2026-12-09T23:30:00.000000Z");
    assert_eq!(rows[0].1, "available");
    assert_eq!(rows[1].0, "2026-12-10T00:30:00.000000Z");
    assert_eq!(rows[1].1, "scheduled");

    // `drain` ignores `scheduled_at`, so both jobs run, and both see the app zone and clock.
    let runner = JobRunner::new(repo.clone()).register::<Where>();
    let report = drain(&repo, &runner).await.unwrap();
    assert_eq!(report.completed, 2);
    let seen = SEEN.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0],
        format!("Europe/Warsaw 2026-12-10 {DEC_9_2330_UTC}")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[derive(Serialize, Deserialize)]
struct Later;

impl Job for Later {
    const NAME: &'static str = "clock_later";
    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

/// A job enqueued inside a transaction reads the clock of the repo too: "now" is available at
/// the frozen instant, and a delay counts from it.
#[tokio::test]
async fn a_job_enqueued_in_a_transaction_follows_the_clock() {
    use onrush_jobs::TxJobs;
    let dir = onrush_test::unique_temp_dir("jobs-clock-tx");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .connect(&format!("sqlite:{}", dir.join("jobs.sqlite").display()))
        .await
        .unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    let clock = Clock::for_test();
    repo.use_clock(clock.clone());
    clock.set(DEC_9_2330_UTC);

    repo.transaction(async |tx| {
        tx.enqueue(Later).await?;
        tx.enqueue_in(Later, Duration::from_secs(60)).await?;
        tx.enqueue_unique("clock-later", Later).await?;
        Ok(())
    })
    .await
    .unwrap();
    let mut rows: Vec<_> = onrush_jobs::recent_active(&repo, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|j| (j.scheduled_at, j.state))
        .collect();
    rows.sort();
    let rows: Vec<_> = rows
        .iter()
        .map(|(at, state)| (at.as_str(), state.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("2026-12-09T23:30:00.000000Z", "available"),
            ("2026-12-09T23:30:00.000000Z", "available"),
            ("2026-12-09T23:31:00.000000Z", "scheduled"),
        ]
    );
    let _ = std::fs::remove_dir_all(dir);
}
