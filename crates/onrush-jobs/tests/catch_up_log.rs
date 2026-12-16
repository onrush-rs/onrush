//! R8-13: the log line of a catch-up says why the job ran at boot, and a tick that falls due
//! while the runner is up is a plain `periodic job enqueued`.
//!
//! Each test installs its log subscriber for its own thread only (`set_default`), and runs on a
//! `current_thread` runtime: the tasks that the runner spawns are polled on that thread, so they
//! log to it. No global subscriber: the tests cannot conflict.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use onrush_core::Clock;
use onrush_jobs::{Job, JobContext, JobRunner, Schedule};
use onrush_orm::Repo;
use serde::{Deserialize, Serialize};
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl LogBuf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

/// A subscriber that writes the `info` lines of this thread to `logs`, until the guard drops.
fn capture(logs: &LogBuf) -> tracing::subscriber::DefaultGuard {
    tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .with_ansi(false)
        .finish()
        .set_default()
}

#[derive(Serialize, Deserialize, Default)]
struct CatchupLogged;

impl Job for CatchupLogged {
    const NAME: &'static str = "catchup_logged";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

async fn repo(name: &str) -> (Repo, std::path::PathBuf) {
    let dir = onrush_test::unique_temp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("jobs.sqlite").display());
    let repo = Repo::builder().connect(&url).await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    (repo, dir)
}

async fn wait_completed(repo: &Repo, n: u64) {
    for _ in 0..400 {
        if onrush_jobs::stats(repo).await.unwrap().completed >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{n} job(s) did not complete");
}

#[tokio::test(flavor = "current_thread")]
async fn a_catch_up_tick_is_logged_as_a_catch_up() {
    let logs = LogBuf::default();
    let _guard = capture(&logs);
    let (repo, dir) = repo("jobs-catchup-log").await;
    // A 30-day interval: the most recent tick lies in the past, before the runner starts.
    let handle = JobRunner::new(repo.clone())
        .register_periodic::<CatchupLogged>(Schedule::every(Duration::from_secs(30 * 24 * 3600)))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    wait_completed(&repo, 1).await;
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    let text = logs.text();
    assert!(
        text.contains("enqueued as catch-up") && text.contains("catchup_logged"),
        "the log must say that the tick is a catch-up: {text}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_tick_due_after_the_start_is_not_a_catch_up() {
    let logs = LogBuf::default();
    let _guard = capture(&logs);
    let (repo, dir) = repo("jobs-catchup-later").await;
    let clock = Clock::for_test();
    repo.use_clock(clock.clone());
    // 30 seconds past a minute: the minute tick before the start is a catch-up.
    clock.set(1_800_000_030);
    let handle = JobRunner::new(repo.clone())
        .register_periodic::<CatchupLogged>(Schedule::every(Duration::from_secs(60)))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();
    wait_completed(&repo, 1).await;
    // The next tick falls due while the runner is up.
    clock.advance(60);
    wait_completed(&repo, 2).await;
    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
    let text = logs.text();
    assert_eq!(
        text.matches("enqueued as catch-up").count(),
        1,
        "only the tick before the start is a catch-up: {text}"
    );
    assert_eq!(
        text.matches("periodic job enqueued").count(),
        2,
        "both ticks are enqueued: {text}"
    );
}
