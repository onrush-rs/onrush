//! # onrush-jobs
//!
//! Database-backed background jobs for onrush, in the shape of Elixir's
//! [Oban](https://hexdocs.pm/oban): jobs are **rows in your existing database**
//! (one `onrush_jobs` table — no Redis, no broker), workers are tokio tasks that
//! claim and execute them, and failures retry with exponential backoff until they
//! complete or are discarded with the error recorded.
//!
//! ```no_run
//! use onrush_jobs::{Job, JobContext, JobRunner};
//! use onrush_core::uuid::Uuid;
//! use serde::{Deserialize, Serialize};
//!
//! // 1. A job is a serializable args struct with an async `perform`.
//! #[derive(Serialize, Deserialize)]
//! struct SendWelcomeEmail {
//!     user_id: Uuid,
//! }
//!
//! impl Job for SendWelcomeEmail {
//!     const NAME: &'static str = "send_welcome_email";
//!     // const QUEUE: &'static str = "mailers";  // default: "default"
//!     // const MAX_ATTEMPTS: u32 = 5;            // then `discarded`
//!
//!     async fn perform(self, ctx: &JobContext) -> onrush_core::Result<()> {
//!         let _user = ctx.repo(); // jobs get the app's repo
//!         tracing::info!(user_id = %self.user_id, "sending welcome email");
//!         Ok(())
//!     }
//! }
//!
//! # async fn demo(repo: onrush_orm::Repo) -> onrush_core::Result<()> {
//! // 2. At boot: create the table, start the workers.
//! onrush_jobs::sync_schema(&repo).await?;
//! let jobs = JobRunner::new(repo.clone())
//!     .register::<SendWelcomeEmail>()
//!     .start()?;
//!
//! // 3. Anywhere you hold the repo: enqueue.
//! onrush_jobs::enqueue(&repo, SendWelcomeEmail { user_id: Uuid::now_v7() }).await?;
//!
//! // 4. At shutdown: drain gracefully (in-flight jobs finish).
//! jobs.shutdown().await;
//! # Ok(())
//! # }
//! ```
//!
//! In an onrush app, prefer handing the runner to the server: `JobRunner` implements
//! `onrush_core::service::Service`, so `serve` starts it after boot and drains it
//! after the HTTP drain (the `start()` / `shutdown()` pair above is the
//! "driving it yourself" alternative):
//!
//! ```ignore
//! let runner = JobRunner::new(repo.clone()).register::<SendWelcomeEmail>();
//! app.service(runner).serve(router).await
//! ```
//!
//! ## The pieces
//!
//! - [`Job`] — the trait: `NAME`, optional `QUEUE` / `MAX_ATTEMPTS` / `backoff`,
//!   and an async `perform(self, &JobContext)`.
//! - [`enqueue`] / [`enqueue_in`] / [`enqueue_at`] / [`enqueue_unique`] — put
//!   work on the queue, now, later, or deduplicated by key.
//! - [`TxJobs`] / [`ActionJobs`] — the same verbs on an open transaction and in an action
//!   (`tx.enqueue(job)`, `ctx.enqueue(job)`): the job row commits or rolls back with the write.
//! - [`JobContext::get`] — the values that the app attached with `Onrush::manage`, in `perform`.
//! - [`JobRunner`] / [`JobRunnerHandle`] — per-queue tokio workers with
//!   configurable concurrency, a scheduled-job promoter, a stuck-job reaper, and
//!   graceful shutdown.
//! - [`Schedule`] + [`JobRunner::register_periodic`] — recurring jobs on a
//!   fixed-rate interval or a five-field cron expression (in the time zone of the
//!   app, or UTC with `Schedule::cron_utc`), firing exactly once per tick across N
//!   runner instances.
//! - [`stats`] — counts by [`JobState`], the one-call queue health view — plus
//!   [`stats_by_queue`], [`recent_discarded`], and [`periodic_schedules`], the
//!   reads behind `onrush-introspect`'s `jobs_stats` tool.
//! - [`testing`] — `assert_enqueued::<J>()` and `drain()` for app tests: no
//!   workers, no polling, no sleeps.
//!
//! ## States (Oban's vocabulary)
//!
//! `available → running → completed`, with detours through `scheduled` (not due
//! yet), `retryable` (failed, waiting out a backoff), and `discarded` (failed
//! `MAX_ATTEMPTS` times; the last error is recorded on the row). See [`JobState`].
//!
//! ## Backends and locking
//!
//! The table lives in the app's database, and claims are safe under concurrency
//! on both supported backends: PostgreSQL workers lock candidate rows with
//! `FOR UPDATE SKIP LOCKED`; SQLite claims are a single atomic
//! `UPDATE … RETURNING` (one writer at a time), with transient `database is
//! locked` contention retried internally. Delivery is **at least once** — write
//! `perform` idempotently.
//!
//! The `onrush_jobs` table has no model. This crate registers it as a table of
//! an extension (`onrush_orm::FrameworkTable`): `rush db baseline` and
//! `rush db diff` write its `CREATE TABLE IF NOT EXISTS` into the migration
//! files, and `Repo::sync_schema` creates it. The differ never suggests dropping
//! or altering it, the same way `schema_migrations` is left alone.

#![forbid(unsafe_code)]

#[cfg(feature = "dashboard")]
pub mod dashboard;
mod db;
mod enqueue;
mod in_tx;
mod job;
mod ops;
mod runner;
mod schedule;
mod schema;
mod sql;
mod stats;
pub mod testing;

pub use enqueue::{UniqueEnqueue, enqueue, enqueue_at, enqueue_in, enqueue_unique};
pub use in_tx::{ActionJobs, TxJobs};
pub use job::{Job, JobContext, JobId, JobState, default_backoff};
pub use ops::{ActiveJob, cancel, prune, recent_active, retry};
pub use runner::{DEFAULT_TIMEOUT_FRACTION, JobRunner, JobRunnerHandle};
pub use schedule::{PeriodicScheduleInfo, Schedule, periodic_schedules};
pub use schema::sync_schema;
pub use stats::{DiscardedJob, QueueStats, Stats, recent_discarded, stats, stats_by_queue};
