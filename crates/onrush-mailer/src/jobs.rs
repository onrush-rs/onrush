//! Background delivery (the `jobs` feature): enqueue a rendered email onto the
//! `onrush-jobs` queue and let a worker send it.
//!
//! A [`Mailer`] is not serializable, so the job carries only the finished [`Email`]. The worker
//! reads the app's [`Mailer`] from the managed state of its runner (`ctx.get::<Mailer>()`). Manage
//! it once with `Onrush::manage`, in the same `build_app` that wires the runner.
//! [`Mailer::deliver_later`] fully renders and validates the message up front, so the enqueued
//! [`EmailJob`] carries a finished email and the worker just delivers it.
//!
//! In a split web/worker deployment the worker process builds its own app. It must manage a
//! `Mailer` too, and register [`EmailJob`] on its own runner. Without a managed `Mailer`
//! [`EmailJob::perform`] fails, retries up to `MAX_ATTEMPTS` and is then discarded.

use std::time::Duration;

use jiff::Timestamp;
use onrush_core::Result;
use onrush_jobs::{Job, JobContext, JobId, TxJobs};
use onrush_orm::{Repo, TxRepo};
use serde::{Deserialize, Serialize};

use crate::email::Email;
use crate::mailer::Mailer;

/// The background job carrying a fully-rendered email. `pub` so an app can register it
/// on its runner: `JobRunner::new(repo).register::<onrush_mailer::EmailJob>()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailJob {
    /// The finished message (from/recipients applied, validated at enqueue).
    pub email: Email,
}

impl Job for EmailJob {
    const NAME: &'static str = "onrush_mailer.deliver";
    const QUEUE: &'static str = "mailer";

    async fn perform(self, ctx: &JobContext) -> Result<()> {
        // A runner without app state, or an app that never managed a `Mailer`, is a wiring
        // bug. The error names the fix. In a split deployment the worker needs its own `Mailer`.
        ctx.get::<Mailer>()?.deliver(self.email).await
    }
}

impl Mailer {
    /// Enqueue `email` for background delivery on the `onrush-jobs` queue, returning
    /// the [`JobId`]. Applies the default `from` and **validates synchronously**, so a
    /// missing sender/recipient surfaces here — not silently in a worker.
    pub async fn deliver_later(&self, repo: &Repo, email: Email) -> Result<JobId> {
        let email = self.prepare(email)?;
        onrush_jobs::enqueue(repo, EmailJob { email }).await
    }

    /// Like [`deliver_later`](Self::deliver_later), delayed by `delay`.
    pub async fn deliver_later_in(
        &self,
        repo: &Repo,
        email: Email,
        delay: Duration,
    ) -> Result<JobId> {
        let email = self.prepare(email)?;
        onrush_jobs::enqueue_in(repo, EmailJob { email }, delay).await
    }

    /// Like [`deliver_later`](Self::deliver_later), scheduled for `at`.
    pub async fn deliver_later_at(
        &self,
        repo: &Repo,
        email: Email,
        at: Timestamp,
    ) -> Result<JobId> {
        let email = self.prepare(email)?;
        onrush_jobs::enqueue_at(repo, EmailJob { email }, at).await
    }

    /// Like [`deliver_later`](Self::deliver_later), on an open transaction: the email job
    /// commits with the transaction and vanishes with a rollback. Use it to mail about a write,
    /// so that no mail goes out for a write that did not commit.
    pub async fn deliver_later_tx(&self, tx: &mut TxRepo<'_>, email: Email) -> Result<JobId> {
        let email = self.prepare(email)?;
        tx.enqueue(EmailJob { email }).await
    }

    /// Apply the default `from` (if unset) and validate — shared by the deliver_later
    /// variants so bad input is rejected at enqueue time.
    fn prepare(&self, mut email: Email) -> Result<Email> {
        if email.from.is_none()
            && let Some(default) = self.default_from()
        {
            email.from = Some(default.clone());
        }
        email.validate()?;
        Ok(email)
    }
}
