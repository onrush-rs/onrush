//! Enqueueing inside a transaction: the transactional outbox.
//!
//! [`enqueue`](crate::enqueue) takes a [`Repo`] and writes the job row in its own statement. If
//! the caller then rolls back its own write, the job still runs. If the caller commits first and
//! enqueues after, a crash between the two loses the job. Both are wrong for "send a receipt
//! after checkout".
//!
//! The jobs table lives in the app's database. So the job row can join the transaction of the
//! write that caused it. The row commits with that write or not at all, and no worker sees it
//! before the commit. Two traits add the verbs, one for each handle:
//!
//! - [`TxJobs`] on [`TxRepo`] (inside `repo.transaction(..)`);
//! - [`ActionJobs`] on [`ActionContext`] (inside a typed action).
//!
//! ```ignore
//! // ignore: this crate cannot name the `onrush` umbrella. The same code is a compiled doctest
//! // in the book chapter `docs/src/jobs.md`.
//! # use onrush::prelude::*;
//! # use onrush::jobs::{Job, JobContext};
//! # use serde::{Deserialize, Serialize};
//! # #[derive(Serialize, Deserialize)]
//! # struct SendReceipt { order_id: Uuid }
//! # impl Job for SendReceipt {
//! #     const NAME: &'static str = "send_receipt";
//! #     async fn perform(self, _ctx: &JobContext) -> Result<()> { Ok(()) }
//! # }
//! # #[onrush::resource]
//! # struct Order { #[key] #[auto] id: Uuid, #[rush(readonly)] paid: bool }
//! #[onrush::actions]
//! impl Order {
//!     /// Take payment.
//!     #[action]
//!     async fn checkout(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         ctx.enqueue(SendReceipt { order_id: self.id }).await?;
//!         Ok(Changeset::new().put(Order::PAID, true))
//!     }
//! }
//! ```

use std::future::Future;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use onrush_core::{Error, Result};
use onrush_orm::toasty::stmt::Type;
use onrush_orm::{ActionContext, SqlBackend, TxRepo};

use crate::db::{self, Bind};
use crate::enqueue::{Prepared, UniqueEnqueue, is_unique_violation, missing_column};
use crate::job::{Job, JobId};
use crate::schema::Backend;
use crate::sql;

/// Job verbs on an open transaction. Import the trait to call them on a [`TxRepo`].
///
/// Each verb writes the job row on the connection of the transaction. The row is invisible to
/// workers until the transaction commits. It vanishes if the transaction rolls back, or if the
/// savepoint that holds it rolls back. The verbs mirror the free functions of the same name in
/// [`crate::enqueue`] and return the same ids.
pub trait TxJobs {
    /// Enqueue `job` to run as soon as a worker is free, once this transaction commits.
    fn enqueue<J: Job>(&mut self, job: J) -> impl Future<Output = Result<JobId>> + Send;

    /// Enqueue `job` to become runnable `delay` after now, once this transaction commits.
    /// The delay counts from this call, not from the commit.
    fn enqueue_in<J: Job>(
        &mut self,
        job: J,
        delay: Duration,
    ) -> impl Future<Output = Result<JobId>> + Send;

    /// Enqueue `job` to become runnable at `at`, once this transaction commits.
    fn enqueue_at<J: Job>(
        &mut self,
        job: J,
        at: Timestamp,
    ) -> impl Future<Output = Result<JobId>> + Send;

    /// Enqueue `job` unless a pending job carries `key`. See [`crate::enqueue_unique`].
    ///
    /// The check sees this transaction's own uncommitted jobs. A job of another open
    /// transaction with the same key makes this call wait for that transaction, then skip.
    fn enqueue_unique<J: Job>(
        &mut self,
        key: &str,
        job: J,
    ) -> impl Future<Output = Result<UniqueEnqueue>> + Send;
}

/// The same verbs on the [`ActionContext`] of a typed action. The job row joins the transaction
/// of the action: it commits with the action's own update, and a failed action, a refused
/// changeset or a `run_many` that rolls back leaves no job.
///
/// The job runs later with no actor. Put into its args whatever it needs, and have it check
/// the rest.
///
/// Each verb needs the action's transaction. While a guard from `ctx.tx()` or
/// `ctx.unscoped_tx()` is alive, the call fails at once with an error that names the verb (it
/// would wait forever, because the same task holds the guard). Drop the guard first, or use the
/// [`TxJobs`] verb on the guard (`tx.enqueue(job)`).
pub trait ActionJobs {
    /// See [`TxJobs::enqueue`].
    fn enqueue<J: Job>(&self, job: J) -> impl Future<Output = Result<JobId>> + Send;

    /// See [`TxJobs::enqueue_in`].
    fn enqueue_in<J: Job>(
        &self,
        job: J,
        delay: Duration,
    ) -> impl Future<Output = Result<JobId>> + Send;

    /// See [`TxJobs::enqueue_at`].
    fn enqueue_at<J: Job>(
        &self,
        job: J,
        at: Timestamp,
    ) -> impl Future<Output = Result<JobId>> + Send;

    /// See [`TxJobs::enqueue_unique`].
    fn enqueue_unique<J: Job>(
        &self,
        key: &str,
        job: J,
    ) -> impl Future<Output = Result<UniqueEnqueue>> + Send;
}

impl TxJobs for TxRepo<'_> {
    async fn enqueue<J: Job>(&mut self, job: J) -> Result<JobId> {
        let row = Prepared::new(&job, self.clock().timestamp(), None, None)?;
        insert_in(self, row).await
    }

    async fn enqueue_in<J: Job>(&mut self, job: J, delay: Duration) -> Result<JobId> {
        let out_of_range =
            |e: jiff::Error| Error::bad_request(format!("job delay out of range: {e}"));
        let delay = SignedDuration::try_from(delay).map_err(out_of_range)?;
        let now = self.clock().timestamp();
        let at = now.checked_add(delay).map_err(out_of_range)?;
        let row = Prepared::new(&job, now, Some(at), None)?;
        insert_in(self, row).await
    }

    async fn enqueue_at<J: Job>(&mut self, job: J, at: Timestamp) -> Result<JobId> {
        let row = Prepared::new(&job, self.clock().timestamp(), Some(at), None)?;
        insert_in(self, row).await
    }

    async fn enqueue_unique<J: Job>(&mut self, key: &str, job: J) -> Result<UniqueEnqueue> {
        let be = backend_of(self)?;
        let row = Prepared::new(&job, self.clock().timestamp(), None, Some(key))?;
        drop(job);
        // As the free function: check, insert, and on a unique violation check again. The
        // insert runs in a savepoint, because PostgreSQL aborts the whole transaction on a
        // failed statement. The savepoint keeps the outer transaction usable.
        for _ in 0..3 {
            if let Some(id) = pending_id(self, be, key).await? {
                return Ok(UniqueEnqueue::Skipped(id));
            }
            let row = &row;
            let inserted = self
                .transaction(async |sp| row.insert_on(sp.executor(), be).await)
                .await;
            match inserted {
                Ok(id) => return Ok(UniqueEnqueue::Inserted(id)),
                Err(e) if is_unique_violation(&e) => {
                    tracing::debug!(key, "unique job raced a concurrent enqueue; re-checking");
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::internal(format!(
            "could not enqueue unique job `{key}`: kept racing concurrent enqueues"
        )))
    }
}

impl ActionJobs for ActionContext<'_, '_> {
    async fn enqueue<J: Job>(&self, job: J) -> Result<JobId> {
        self.checked_unscoped_tx("enqueue")
            .await?
            .enqueue(job)
            .await
    }

    async fn enqueue_in<J: Job>(&self, job: J, delay: Duration) -> Result<JobId> {
        self.checked_unscoped_tx("enqueue_in")
            .await?
            .enqueue_in(job, delay)
            .await
    }

    async fn enqueue_at<J: Job>(&self, job: J, at: Timestamp) -> Result<JobId> {
        self.checked_unscoped_tx("enqueue_at")
            .await?
            .enqueue_at(job, at)
            .await
    }

    async fn enqueue_unique<J: Job>(&self, key: &str, job: J) -> Result<UniqueEnqueue> {
        self.checked_unscoped_tx("enqueue_unique")
            .await?
            .enqueue_unique(key, job)
            .await
    }
}

async fn insert_in(tx: &mut TxRepo<'_>, row: Prepared) -> Result<JobId> {
    let be = backend_of(tx)?;
    row.insert_on(tx.executor(), be).await
}

fn backend_of(tx: &TxRepo<'_>) -> Result<Backend> {
    match tx.sql_backend() {
        Ok(SqlBackend::Sqlite) => Ok(Backend::Sqlite),
        Ok(SqlBackend::Postgres) => Ok(Backend::Postgres),
        Ok(_) => Err(unsupported("an unknown")),
        Err(scheme) => Err(unsupported(&format!("the `{scheme}`"))),
    }
}

fn unsupported(backend: &str) -> Error {
    Error::internal(format!(
        "onrush-jobs does not support {backend} backend (supported: sqlite, postgres)"
    ))
}

async fn pending_id(tx: &mut TxRepo<'_>, be: Backend, key: &str) -> Result<Option<JobId>> {
    let rows = db::query_on(
        tx.executor(),
        &sql::pending_id_by_key(be),
        &[Bind::Text(key.to_string())],
        vec![Type::I64],
    )
    .await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let mut fields = db::record_fields(row).into_iter();
    let id = db::field_i64(fields.next().ok_or_else(|| missing_column("id"))?, "id")?;
    Ok(Some(JobId(id)))
}
