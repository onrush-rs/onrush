//! Transactions — run several writes atomically through the same validated,
//! mass-assignment-safe verbs the plain [`Repo`] exposes.
//!
//! [`Repo::transaction`] opens a database transaction, hands your closure a
//! [`TxRepo`] — a `Repo`-like handle whose every operation runs on the
//! transaction's connection — and commits when the closure returns `Ok`, or
//! rolls back when it returns `Err` (or panics/drops early):
//!
//! ```no_run
//! # use onrush_orm::prelude::*;
//! # use std::collections::BTreeMap;
//! # #[derive(Clone, toasty::Model, onrush_orm::Resource)]
//! # struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String }
//! # #[derive(Clone, toasty::Model, onrush_orm::Resource)]
//! # struct Comment { #[key] #[auto] id: Uuid, #[rush(required)] body: String, post_id: Uuid }
//! # async fn demo(repo: &Repo, params: BTreeMap<String, String>) -> onrush_core::Result<()> {
//! let (post, comment) = repo
//!     .transaction(async |tx| {
//!         let post: Post = tx.create(&params).await?;
//!         let comment: Comment = tx
//!             .create_with(Comment::changeset(&params).put(Comment::POST_ID, post.id))
//!             .await?;
//!         Ok((post, comment))
//!     })
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! Everything the closure does through the handle — changeset validation,
//! `#[rush(private)]` mass-assignment stripping, owner-presence guards, soft-delete
//! semantics — behaves exactly like the same call on `Repo`; only the connection
//! differs. Returning any `Err` (including a validation error) rolls the whole
//! transaction back, so a half-created parent never survives a failed child.
//!
//! Nested [`TxRepo::transaction`] calls become savepoints: an inner `Err` rolls
//! back only the inner scope, and the outer transaction decides its own fate.
//!
//! On SQLite the transaction opens with `BEGIN IMMEDIATE`, taking the write lock up
//! front: a deferred `BEGIN` that reads and then writes must upgrade its read lock,
//! and SQLite fails that upgrade at once with `SQLITE_BUSY` when another writer got
//! there first (the busy timeout cannot help — waiting would deadlock). Within one
//! process, read-write transactions on a [`Repo`] additionally queue on a gate (with the
//! other writes of onrush, see [`Repo::write_permit`]) so they never sit blocked in the
//! driver's busy-wait; a transaction that waits there
//! longer than [`RepoBuilder::write_wait`](crate::RepoBuilder::write_wait) (15 s by
//! default) fails instead. That bound also catches a `Repo::transaction` opened inside
//! another transaction's closure on the same repo, which would otherwise wait for
//! itself forever — nest with [`TxRepo::transaction`] (a savepoint) instead. That
//! timeout, and contention that outlasts the driver's busy timeout, surface as a
//! `503` ([`Error::ServiceUnavailable`](onrush_core::Error::ServiceUnavailable)), which is safe to retry.
//! [`Repo::transaction_with`] takes [`TxOptions`] for another mode, an isolation level
//! or a read-only transaction (PostgreSQL honours the latter two; use
//! `IsolationLevel::Serializable` there for read-then-write sequences and
//! retry on a `503`/serialization failure).
//!
//! The query builder runs on the transaction too. [`TxRepo::query`] is the trusted query of
//! [`Repo::query`] (filters, order, windows, preload, aggregates, `paginate`, and the bulk
//! writes `update_all` and `destroy_all`), and [`TxRepo::as_actor`] gives [`ScopedTx`], the
//! scoped one: the same owner, policy and parent rules as [`Repo::as_actor`], in the same
//! transaction. A bulk write queues its change notice like every other write: it leaves after
//! the commit and never on a rollback.
//!
//! The closure runs while a pooled connection is held: keep it short and don't `.await`
//! unrelated work (an HTTP call, a channel) inside it.

use std::any::TypeId;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use toasty::db::Transaction;

use onrush_core::{Actor, Result};

pub use toasty_core::driver::operation::{IsolationLevel, TransactionMode};

use crate::audit::AuditWho;
use crate::changes::{ChangeHub, ChangeKind, NoticeBuf, Outbox};
use crate::changeset::Changeset;
use crate::field::FieldRef;
use crate::query::{Query, Target};
use crate::repo::{
    Repo, SqlBackend, conflict_to_validation, ensure_registered_in, map_toasty_err, not_found,
    require_owner_present,
};
use crate::resource::Resource;
use crate::value::FindKey;

impl Repo {
    /// Run `f` inside a database transaction: commit if it returns `Ok`, roll back
    /// if it returns `Err`. The closure receives a [`TxRepo`] carrying the full
    /// validated CRUD surface — see the [module docs](crate::tx) for the semantics
    /// and a worked example.
    ///
    /// The value/error is returned unchanged either way, so
    /// `Err(Error::Validation(_))` from a changeset inside the closure still
    /// pattern-matches at the call site for form re-rendering.
    ///
    /// A commit that itself fails (e.g. a deferred constraint) is reported as the
    /// mapped database error; the work is not persisted.
    pub async fn transaction<T, F>(&self, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut TxRepo<'_>) -> Result<T>,
    {
        self.transaction_with(TxOptions::default(), f).await
    }

    /// Like [`transaction`](Self::transaction), with explicit [`TxOptions`] — a
    /// lock-acquisition mode, isolation level or read-only flag.
    pub async fn transaction_with<T, F>(&self, options: TxOptions, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut TxRepo<'_>) -> Result<T>,
    {
        self.transaction_for(AuditWho::system(), options, f).await
    }

    /// [`transaction`](Self::transaction) for a write that `actor` makes: an audit row of an
    /// audited resource names `actor` (and the operator of [`impersonating`](crate::audit::impersonating),
    /// when there is one). The plain `transaction` writes as `System`.
    pub(crate) async fn transaction_as<T, F>(&self, actor: Actor, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut TxRepo<'_>) -> Result<T>,
    {
        self.transaction_for(AuditWho::of(actor), TxOptions::default(), f)
            .await
    }

    pub(crate) async fn transaction_for<T, F>(
        &self,
        who: AuditWho,
        options: TxOptions,
        f: F,
    ) -> Result<T>
    where
        F: AsyncFnOnce(&mut TxRepo<'_>) -> Result<T>,
    {
        // Toasty's `Db::transaction_builder` takes `&mut self` purely to lock the
        // handle while the transaction is open; `Db` is a cheap pool handle, so a
        // clone gives us a mutable one without affecting the shared repo.
        let sqlite = self.sql_backend() == Ok(SqlBackend::Sqlite);
        // SQLite allows one writer, and the driver waits for a held lock by blocking
        // its thread: with the lock holder needing a runtime thread to finish, enough
        // queued writers would stall every worker until the busy timeout. Queue
        // read-write transactions here instead, without blocking a thread. The permit
        // is held until the transaction has committed or rolled back.
        // The wait is bounded: a transaction opened from inside another one's closure
        // on this repo could otherwise wait for itself forever.
        let permit = if sqlite && !options.read_only {
            Some(self.gate_permit().await?)
        } else {
            None
        };
        let mut db = self.db().clone();
        let mut builder = db.transaction_builder();
        if let Some(level) = options.isolation {
            builder = builder.isolation(level);
        }
        if options.read_only {
            builder = builder.read_only(true);
        }
        match options.mode {
            Some(mode) => builder = builder.mode(mode),
            // Take SQLite's write lock up front; see the module docs.
            None if sqlite && !options.read_only => {
                builder = builder.mode(TransactionMode::Immediate);
            }
            None => {}
        }
        let tx = builder.begin().await.map_err(map_toasty_err)?;
        // SQLite serializes writers only when the transaction took the write lock up
        // front; a hooked update refuses to run in one that did not (see `RowLocker`).
        let writer_serialized = !sqlite
            || matches!(
                options.mode,
                None | Some(TransactionMode::Immediate) | Some(TransactionMode::Exclusive)
            ) && !options.read_only;
        let lock = crate::aggregate::RowLocker::for_repo(self, writer_serialized);
        let mut pending = NoticeBuf::for_who(who);
        pending.locker = Some(lock.clone());
        let mut txr = TxRepo {
            tx,
            registered: Arc::clone(&self.registered),
            lock,
            sqlite,
            hub: Arc::clone(&self.changes),
            pending,
            after_commit: AfterCommit::default(),
            backend: self.sql_backend(),
        };
        let outcome = match f(&mut txr).await {
            Ok(value) => txr.settle().await.map(|()| value),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(value) => {
                // Notices leave only after `COMMIT` returned `Ok`. A failed commit, an `Err`,
                // a panic or a dropped future drops the buffer with `txr`: nothing is sent.
                txr.tx.commit().await.map_err(map_toasty_err)?;
                self.changes.publish(&txr.pending.into_batch());
                // Release the SQLite write permit before the callbacks run. Then a slow
                // callback does not hold up the next writer.
                drop(permit);
                txr.after_commit.run();
                Ok(value)
            }
            Err(e) => {
                // Rollback would also happen on drop; doing it explicitly surfaces
                // a rollback failure in the logs instead of losing it.
                if let Err(rb) = txr.tx.rollback().await {
                    tracing::error!(error = %rb, "transaction rollback failed");
                }
                Err(e)
            }
        }
    }
}

/// Options for [`Repo::transaction_with`]. The default matches
/// [`Repo::transaction`]: the driver's default isolation, read-write, and — on
/// SQLite — an immediate (write-locking) `BEGIN`.
#[derive(Debug, Clone, Default)]
pub struct TxOptions {
    /// Isolation level; `None` keeps the database default.
    pub isolation: Option<IsolationLevel>,
    /// Open the transaction read-only (PostgreSQL enforces it; SQLite has no such
    /// mode, so a read-only transaction there keeps the deferred `BEGIN`).
    pub read_only: bool,
    /// Lock-acquisition mode; `None` picks `Immediate` on SQLite and the driver
    /// default elsewhere.
    pub mode: Option<TransactionMode>,
}

/// A [`Repo`]-like handle whose operations all run on one open transaction.
/// Created by [`Repo::transaction`]; every verb mirrors the same-named `Repo`
/// method — validation, private-field stripping, owner guards and soft-delete
/// semantics included.
///
/// Methods take `&mut self` because the underlying connection is exclusive to
/// the transaction; sequential `.await`s (the natural style inside the closure)
/// need no extra care.
pub struct TxRepo<'t> {
    pub(crate) tx: Transaction<'t>,
    registered: Arc<HashSet<TypeId>>,
    /// How to lock one row for the hook's stored-row read (PostgreSQL `FOR UPDATE`).
    pub(crate) lock: crate::aggregate::RowLocker,
    /// Whether the backend is SQLite (the query folder lowers `ILIKE` for it).
    pub(crate) sqlite: bool,
    /// Where committed notices go once the outermost transaction commits.
    hub: Arc<ChangeHub>,
    /// This transaction's (or savepoint's) change notices, not yet published.
    pending: NoticeBuf,
    /// The callbacks of [`after_commit`](Self::after_commit), not yet run.
    after_commit: AfterCommit,
    /// The backend of the repo that opened this transaction.
    backend: std::result::Result<SqlBackend, String>,
}

/// The `after_commit` callbacks of one transaction or savepoint, in registration order.
#[derive(Default)]
struct AfterCommit(Vec<Box<dyn FnOnce() + Send>>);

impl AfterCommit {
    /// Run every callback. A panic in one is logged and does not stop the others, because the
    /// transaction has committed and nothing can undo it.
    fn run(self) {
        for callback in self.0 {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)).is_err() {
                tracing::error!(
                    "an `after_commit` callback panicked; the transaction is committed"
                );
            }
        }
    }
}

impl<'t> TxRepo<'t> {
    /// The open transaction and the outbox that buffers a write's notice on it: what every
    /// write through the funnel takes, so the executor and the buffer borrow disjointly.
    pub(crate) fn split(&mut self) -> (&mut Transaction<'t>, Outbox<'_>) {
        (&mut self.tx, Outbox::buffered(&self.hub, &mut self.pending))
    }
}

impl TxRepo<'_> {
    /// The clock of the repo that opened this transaction (see [`Repo::clock`](crate::Repo::clock)).
    pub fn clock(&self) -> onrush_core::Clock {
        self.hub.clock()
    }

    /// Now, as Unix seconds, by the clock of the repo that opened this transaction.
    pub fn now(&self) -> i64 {
        self.hub.clock().now_secs()
    }

    /// The time zone of the repo that opened this transaction (see
    /// [`Repo::time_zone`](crate::Repo::time_zone)).
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.hub.time_zone()
    }

    /// Judge the subject rows that aggregate `#[invariant]`s mark as touched, before the
    /// outermost commit (ADR 0060). A refusal is the error of the rule: the caller rolls back.
    async fn settle(&mut self) -> Result<()> {
        let touched = self.pending.touched.take();
        if touched.is_empty() {
            return Ok(());
        }
        let mut ctx = crate::invariant::InvariantCtx::new(self);
        crate::invariant::settle(&mut ctx, touched).await
    }

    /// Run `callback` once this transaction has **committed**, never before and never when it
    /// rolls back.
    ///
    /// Use it for a side effect that is not a database write: a pub/sub broadcast, a cache
    /// eviction, a metric. A database write that must commit with the data (a job, an audit
    /// row) belongs in the transaction itself: for a job, see `onrush::jobs::TxJobs`.
    ///
    /// - Callbacks run in registration order, on the task that committed, after the change
    ///   notices of the transaction left. Keep them short and sync. To do async work, spawn it.
    /// - A transaction that returns `Err`, fails to commit, panics or drops early runs none.
    /// - In a savepoint ([`transaction`](Self::transaction)) a callback joins the enclosing
    ///   transaction when the savepoint releases. A savepoint that rolls back drops its own
    ///   callbacks.
    /// - A callback that panics is logged. It does not undo the commit and does not stop the
    ///   next callback.
    pub fn after_commit(&mut self, callback: impl FnOnce() + Send + 'static) {
        self.after_commit.0.push(Box::new(callback));
    }

    /// Run `f` with the `#[invariant]` rules of every resource switched **off**, for a repair
    /// that must write a state the rules forbid (ADR 0053). A bulk write (`update_all`,
    /// `destroy_all`, `purge_all`) that an invariant refuses is allowed inside `f`. The field
    /// rules, the validate hook, the policies of an actor and the audit trail still apply.
    ///
    /// The switch is explicit and local: it ends when `f` returns, and a savepoint inside `f`
    /// keeps it. Never call it for input of a client.
    pub async fn without_invariants<T, F>(&mut self, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut TxRepo<'_>) -> Result<T>,
    {
        let before = std::mem::replace(&mut self.pending.skip_invariants, true);
        let out = f(self).await;
        self.pending.skip_invariants = before;
        out
    }

    /// The SQL dialect of this transaction, as [`Repo::sql_backend`] reports it.
    pub fn sql_backend(&self) -> std::result::Result<SqlBackend, String> {
        self.backend.clone()
    }

    /// The open transaction as a raw executor, for an extension that owns its own table and
    /// must write it **in the same transaction** (the job queue does). Whatever runs on it
    /// commits or rolls back with the rest of the transaction.
    ///
    /// Raw SQL here bypasses every resource rule (validation, scope, change notices). App code
    /// should use the typed verbs of this handle.
    pub fn executor(&mut self) -> &mut dyn toasty::Executor {
        &mut self.tx
    }

    pub(crate) fn ensure_registered<R: Resource>(&self) -> Result<()> {
        ensure_registered_in::<R>(&self.registered)
    }

    /// Transactional [`Repo::create`]: create a resource from raw params, running
    /// its changeset. Like the repo method, this is the *trusted* path — an
    /// actor-owned resource needs its owner column set via
    /// [`create_with`](Self::create_with) + [`Changeset::put`].
    pub async fn create<R: Resource>(&mut self, params: &BTreeMap<String, String>) -> Result<R> {
        self.ensure_registered::<R>()?;
        let changes = R::changeset(params)
            .into_raw()
            .finish_create::<R>()
            .apply()?;
        require_owner_present::<R>(&changes)?;
        let (exec, out) = self.split();
        crate::write::create::<R>(exec, out, &changes, None)
            .await
            .map_err(conflict_to_validation::<R>)
    }

    /// Transactional [`Repo::create_with`]: create from a pre-built changeset
    /// (mass-assigned private fields are dropped; `put` survives).
    pub async fn create_with<R: Resource>(&mut self, changeset: Changeset<R>) -> Result<R> {
        self.ensure_registered::<R>()?;
        let changes = changeset.into_raw().finish_create::<R>().apply()?;
        require_owner_present::<R>(&changes)?;
        let (exec, out) = self.split();
        crate::write::create::<R>(exec, out, &changes, None)
            .await
            .map_err(conflict_to_validation::<R>)
    }

    /// Transactional [`Repo::fetch`] — reads see the transaction's own
    /// uncommitted writes.
    pub async fn fetch<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.ensure_registered::<R>()?;
        R::rush_get(&mut self.tx, id).await
    }

    /// Transactional [`Repo::fetch_or_404`].
    pub async fn fetch_or_404<R: Resource>(&mut self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// Transactional [`Repo::list`].
    pub async fn list<R: Resource>(&mut self) -> Result<Vec<R>> {
        self.ensure_registered::<R>()?;
        R::rush_list(&mut self.tx).await
    }

    /// Transactional [`Repo::find_by`] — one record by a **unique** field.
    pub async fn find_by<R: Resource, T: FindKey, W>(
        &mut self,
        field: FieldRef<R, T, W>,
        value: impl Into<T::Key>,
    ) -> Result<Option<R>> {
        self.find_by_column::<R>(field.name(), &T::find_key_text(value.into()))
            .await
    }

    /// Transactional [`Repo::find_by_column`]: a run-time column name and a text value.
    pub async fn find_by_column<R: Resource>(
        &mut self,
        field: &str,
        value: &str,
    ) -> Result<Option<R>> {
        self.ensure_registered::<R>()?;
        R::rush_find_unique(&mut self.tx, field, value).await
    }

    /// Update only if the stored `#[rush(lock_version)]` still equals `version`.
    /// A stale edit returns a 409 and leaves the row unchanged. Use
    /// [`update_with`](Self::update_with) for an unconditional server-side write.
    pub async fn update_with_version<R: Resource>(
        &mut self,
        id: R::Id,
        version: i64,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.ensure_registered::<R>()?;
        crate::trusted_as::update_in_tx::<R>(
            self,
            &Actor::System,
            id,
            changeset.into_raw(),
            false,
            Some(version),
        )
        .await
    }

    /// Transactional [`Repo::update`] — the same Ecto-like partial-update
    /// semantics (an absent `required` field keeps its current value).
    pub async fn update<R: Resource>(
        &mut self,
        id: R::Id,
        params: &BTreeMap<String, String>,
    ) -> Result<R> {
        if let Some(version) = crate::repo::submitted_version::<R>(params)? {
            return self
                .update_with_version(id, version, R::changeset(params))
                .await;
        }
        self.ensure_registered::<R>()?;
        self.lock_for_hook::<R>(id).await?;
        let current = crate::repo::stored_view::<R>(&mut self.tx, id, false).await?;
        let changes = R::changeset(params)
            .into_raw()
            .finish_update::<R>(current)
            .apply()?;
        let (exec, out) = self.split();
        crate::write::update::<R>(exec, out, id, &changes, None, false)
            .await
            .map_err(conflict_to_validation::<R>)
    }

    /// Lock the row a hooked update is about to read, so the hook's view of the stored
    /// record cannot go stale before the write (PostgreSQL `SELECT … FOR UPDATE`; on
    /// SQLite the transaction's write lock already serializes writers). A no-op for a
    /// resource without a `#[rush(validate = …)]` hook.
    pub(crate) async fn lock_for_hook<R: Resource>(&mut self, id: R::Id) -> Result<()> {
        // The parent of a child with an invariant comes first (ADR 0053).
        {
            let (exec, out) = self.split();
            crate::invariant::lock_parent_first::<R>(exec, &out, id).await?;
        }
        // An audited update reads the stored row for its before values, so it locks too.
        if R::RUSH_VALIDATE.is_none() && !R::RUSH_AUDITED {
            return Ok(());
        }
        let why = if R::RUSH_VALIDATE.is_some() {
            crate::aggregate::LockFor::Hook
        } else {
            crate::aggregate::LockFor::Audit
        };
        self.lock.lock_row::<R>(&mut self.tx, id, why).await
    }

    /// Lock the row a typed action is about to read, hook or no hook: the action computes
    /// its changeset from the stored record (`self.count + 1`), so a concurrent write between
    /// the read and the write would be lost (PostgreSQL `SELECT … FOR UPDATE`; on SQLite the
    /// transaction's write lock already serializes writers).
    pub(crate) async fn lock_for_action<R: Resource>(&mut self, id: R::Id) -> Result<()> {
        // A child whose rule reads its parent: the parent first (ADR 0046).
        crate::policy::lock_parent_first::<R>(self, id).await?;
        {
            let (exec, out) = self.split();
            crate::invariant::lock_parent_first::<R>(exec, &out, id).await?;
        }
        self.lock
            .lock_row::<R>(&mut self.tx, id, crate::aggregate::LockFor::Action)
            .await
    }

    /// Lock the row `id` for the rest of this transaction, so no other transaction can write
    /// it or lock it until this one ends. Read the state that a decision rests on **after**
    /// this call, never before.
    ///
    /// PostgreSQL runs `SELECT … FOR UPDATE`. On SQLite the transaction already holds the
    /// write lock from its first statement, so the call only checks that this is so. A
    /// transaction opened with a deferred SQLite mode is refused. A missing row is not an
    /// error: the call locks nothing and returns `Ok`. A soft-deleted row is locked like any
    /// other. To lock and read in one step, call [`fetch_locked`](Self::fetch_locked).
    /// Every writer that must exclude this one has to take the same lock.
    pub async fn lock_row<R: Resource>(&mut self, id: R::Id) -> Result<()> {
        self.ensure_registered::<R>()?;
        self.lock
            .lock_row::<R>(&mut self.tx, id, crate::aggregate::LockFor::Explicit)
            .await
    }

    /// Lock the row `id` (see [`lock_row`](Self::lock_row)), then read it. `None` when the
    /// row is missing or soft-deleted: that is not an error, and a missing row locks nothing.
    ///
    /// Use it for a decision that rests on a row other than the one a typed action runs on.
    /// The engine locks only the row of the action. A read-then-write on another row, such as
    /// "take stock if enough is left", needs this call. Without it, two transactions both read
    /// the same stock on PostgreSQL. SQLite serializes write transactions, so a missing lock
    /// passes every SQLite test: run a race test on PostgreSQL.
    ///
    /// A trusted read: no actor scope applies. For the scoped form, see
    /// [`ScopedTx::fetch_locked`].
    pub async fn fetch_locked<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.lock_row::<R>(id).await?;
        self.fetch::<R>(id).await
    }

    /// How many rows match `filter` (soft-deleted rows hidden), read on this transaction.
    /// A trusted read: no actor scope applies.
    pub async fn count_where<R: Resource>(
        &mut self,
        filter: crate::query::Filter<R>,
    ) -> Result<u64> {
        self.ensure_registered::<R>()?;
        let spec = crate::query::QuerySpec {
            filters: vec![filter.into_node()],
            ..Default::default()
        };
        let sqlite = self.sqlite;
        crate::query::count_on::<R>(&mut self.tx, sqlite, spec).await
    }

    /// [`update_with`](Self::update_with) that does **not** run the `#[rush(validate = …)]`
    /// hook of `R`. It is the one-row form of
    /// [`Query::update_all_skipping_hook`](crate::Query::update_all_skipping_hook), on the open
    /// transaction. The per-field rules and the readonly/private guards still apply.
    ///
    /// Use it only for a deliberate server-side write, never for client input. `onrush-auth`
    /// uses it to turn TOTP off on the user model of the app: an app rule must not block that
    /// write. The call does not lock the row. To decide on the stored state, call
    /// [`lock_row`](Self::lock_row) first.
    pub async fn update_with_skipping_hook<R: Resource>(
        &mut self,
        id: R::Id,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.ensure_registered::<R>()?;
        self.lock_for_hook::<R>(id).await?;
        let changes = changeset.into_raw().finish_bulk::<R>().apply()?;
        let (exec, out) = self.split();
        crate::write::update::<R>(exec, out, id, &changes, None, false)
            .await
            .map_err(conflict_to_validation::<R>)
    }

    /// Transactional [`Repo::update_with`].
    pub async fn update_with<R: Resource>(
        &mut self,
        id: R::Id,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.ensure_registered::<R>()?;
        self.lock_for_hook::<R>(id).await?;
        let current = crate::repo::stored_view::<R>(&mut self.tx, id, false).await?;
        let changes = changeset.into_raw().finish_update::<R>(current).apply()?;
        let (exec, out) = self.split();
        crate::write::update::<R>(exec, out, id, &changes, None, false)
            .await
            .map_err(conflict_to_validation::<R>)
    }

    /// Transactional [`Repo::destroy`]; `true` if a row was removed (soft-delete
    /// aware, exactly like the repo method).
    pub async fn destroy<R: Resource>(&mut self, id: R::Id) -> Result<bool> {
        self.ensure_registered::<R>()?;
        let (exec, out) = self.split();
        crate::write::delete::<R>(exec, out, id).await
    }

    /// Transactional [`Repo::purge`] — a real `DELETE` even for a
    /// `#[rush(soft_delete)]` resource.
    pub async fn purge<R: Resource>(&mut self, id: R::Id) -> Result<bool> {
        self.ensure_registered::<R>()?;
        let (exec, out) = self.split();
        crate::write::purge::<R>(exec, out, id).await
    }

    /// Transactional [`Repo::restore`] — clear a soft-delete marker.
    pub async fn restore<R: Resource>(&mut self, id: R::Id) -> Result<bool> {
        self.ensure_registered::<R>()?;
        let (exec, out) = self.split();
        crate::write::restore::<R>(exec, out, id).await
    }

    /// Record a change notice for a write the ORM did not make itself (raw Toasty, raw SQL):
    /// the notice is **buffered** with the transaction's own and published only after the
    /// outermost commit succeeds, dropped on a rollback, exactly like a notice from
    /// [`create`](Self::create) and friends. It lists the ids you name and no columns.
    /// `ids` may be empty for [`ChangeKind::Bulk`]. See also
    /// [`Repo::notify_changed_now`](crate::Repo::notify_changed_now) for a write outside a
    /// transaction.
    pub fn notify_changed<R: Resource>(
        &mut self,
        kind: ChangeKind,
        ids: impl IntoIterator<Item = R::Id>,
    ) -> Result<()> {
        self.ensure_registered::<R>()?;
        let (_, out) = self.split();
        crate::write::manual::<R>(out, kind, ids);
        Ok(())
    }

    /// Transactional [`Repo::count`].
    pub async fn count<R: Resource>(&mut self) -> Result<u64> {
        self.ensure_registered::<R>()?;
        R::rush_count(&mut self.tx).await
    }

    /// A nested transaction, implemented as a **savepoint** on the open
    /// transaction: an inner `Err` rolls back only the work done inside the inner
    /// closure, leaving the outer transaction free to continue or abort on its own
    /// terms. Same commit/rollback contract as [`Repo::transaction`].
    pub async fn transaction<T, F>(&mut self, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut TxRepo<'_>) -> Result<T>,
    {
        let tx = self.tx.transaction().await.map_err(map_toasty_err)?;
        let mut pending = NoticeBuf::for_who(self.pending.who);
        pending.locker = self.pending.locker.clone();
        pending.skip_invariants = self.pending.skip_invariants;
        let mut inner = TxRepo {
            tx,
            registered: Arc::clone(&self.registered),
            lock: self.lock.clone(),
            sqlite: self.sqlite,
            hub: Arc::clone(&self.hub),
            pending,
            after_commit: AfterCommit::default(),
            backend: self.backend.clone(),
        };
        match f(&mut inner).await {
            Ok(value) => {
                inner.tx.commit().await.map_err(map_toasty_err)?;
                // Released: the savepoint's notices and callbacks now belong to the enclosing
                // transaction and live or die with it. A rolled-back savepoint (below) drops
                // its own.
                self.pending.merge(inner.pending);
                self.after_commit.0.append(&mut inner.after_commit.0);
                Ok(value)
            }
            Err(e) => {
                if let Err(rb) = inner.tx.rollback().await {
                    tracing::error!(error = %rb, "savepoint rollback failed");
                }
                Err(e)
            }
        }
    }
}

impl crate::query::TxAccess for TxRepo<'_> {
    fn parts(&mut self) -> crate::query::TxParts<'_> {
        crate::query::TxParts {
            exec: &mut self.tx,
            out: Outbox::buffered(&self.hub, &mut self.pending),
        }
    }

    fn clock(&self) -> onrush_core::Clock {
        self.hub.clock()
    }

    fn backend(&self) -> std::result::Result<SqlBackend, String> {
        self.lock.backend()
    }

    fn registered(&self) -> &HashSet<TypeId> {
        &self.registered
    }

    fn writer_serialized(&self) -> bool {
        self.lock.writer_serialized()
    }
}

impl<'t> TxRepo<'t> {
    /// A query over `R` on this transaction: the whole builder of [`Repo::query`] (`filter`,
    /// `order_by`, `limit`, `offset`, `preload`, `with_trashed`, `all`, `first`, `count`,
    /// `paginate`, the aggregates, the bulk writes `update_all` and `destroy_all`, and
    /// [`lock_rows`](Query::lock_rows)). Every statement runs on the transaction: it sees the
    /// writes the transaction made, and it commits or rolls back with them.
    ///
    /// This is the **trusted** query, like [`Repo::query`]: no actor scope applies. For a
    /// query that carries an actor's read scope, use [`as_actor`](Self::as_actor).
    ///
    /// A bulk write queues its change notice on the transaction, like every other write. It
    /// goes out after the commit and never on a rollback.
    pub fn query<R: Resource>(&mut self) -> Query<'_, R> {
        Query::new(Target::Tx(self))
    }

    /// This transaction **scoped to `actor`**: [`ScopedTx`], whose `fetch`, `list`, `count`,
    /// `find_by` and `query` carry the read scope of the resource (its `#[policy(read)]`
    /// filter, else the owner rule) exactly as [`Repo::as_actor`] does. The scope is part of
    /// every query and no builder method drops it. A resource that is not actor-aware is
    /// refused (`403`), and a `#[rush(parent)]` child is reached through
    /// [`ScopedTx::under`]. [`Actor::System`] is unscoped.
    ///
    /// The handle borrows the transaction: drop it to go on with the unscoped verbs.
    pub fn as_actor(&mut self, actor: Actor) -> ScopedTx<'_, '_, 't> {
        ScopedTx::borrowed(self, actor, None)
    }
}

/// [`TxRepo::with_trashed`]: reads, a lock and a write by key that reach a **soft-deleted**
/// row on purpose (ADR 0052).
///
/// Every other verb still hides a soft-deleted row, and writing one by mistake is still the
/// plain `404` (a `warn` log line says that the row is soft-deleted). This handle is the explicit opt-in, like
/// `query().with_trashed()` for reads. It is the **trusted** form: no actor scope applies. For
/// the scoped form, see [`ScopedTx::with_trashed`].
///
/// A write keeps everything that a write of a live row has: the field rules, the
/// `#[rush(validate = ..)]` hook, the audit row and the change notice. The row stays
/// soft-deleted. To bring it back, call [`TxRepo::restore`].
///
/// The handle borrows the transaction: drop it to go on with the other verbs.
pub struct TrashedTx<'a, 't> {
    tx: &'a mut TxRepo<'t>,
}

impl TrashedTx<'_, '_> {
    /// [`TxRepo::fetch`], a soft-deleted row included.
    pub async fn fetch<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.tx.ensure_registered::<R>()?;
        R::rush_get_trashed(&mut self.tx.tx, id).await
    }

    /// [`fetch`](Self::fetch) or `404`.
    pub async fn fetch_or_404<R: Resource>(&mut self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// Lock the row `id` (see [`TxRepo::lock_row`]), then read it, a soft-deleted row
    /// included. `None` when the row is missing, and then nothing is locked.
    ///
    /// Read the stock of a product that left the catalogue after this call, never before:
    /// two transactions that restock it at once would both read the old number on PostgreSQL.
    pub async fn fetch_locked<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.tx.lock_row::<R>(id).await?;
        self.fetch::<R>(id).await
    }

    /// [`TxRepo::update_with`] of a row that may be soft-deleted. The row stays
    /// soft-deleted. A missing row is a plain `404`.
    pub async fn update_with<R: Resource>(
        &mut self,
        id: R::Id,
        changeset: Changeset<R>,
    ) -> Result<R> {
        let tx = &mut *self.tx;
        tx.ensure_registered::<R>()?;
        tx.lock_for_hook::<R>(id).await?;
        let current = crate::repo::stored_view::<R>(&mut tx.tx, id, true).await?;
        let changes = changeset.into_raw().finish_update::<R>(current).apply()?;
        let (exec, out) = tx.split();
        crate::write::update::<R>(exec, out, id, &changes, None, true)
            .await
            .map_err(conflict_to_validation::<R>)
    }
}

impl<'t> TxRepo<'t> {
    /// Reads, a lock and a write by key that reach a **soft-deleted** row on purpose: see
    /// [`TrashedTx`].
    pub fn with_trashed(&mut self) -> TrashedTx<'_, 't> {
        TrashedTx { tx: self }
    }
}

/// [`ScopedTx::with_trashed`]: a read, a lock and a write by key of a **soft-deleted** row,
/// as the actor of the handle (ADR 0052). The rules that judge a live row judge it:
///
/// - the read scope (`#[policy(read)]`, else the owner rule) hides it: `None` or `404`, the
///   plain text, never `403`;
/// - the update rule (`#[policy(update)]`, else the owner rule) refuses it with `403`;
/// - a child of [`ScopedTx::under`] must belong to that parent.
///
/// A write keeps the field rules, the hook, the references, the audit row (it names the
/// actor) and the change notice. The row stays soft-deleted.
pub struct ScopedTrashedTx<'a, 'g, 'ga, 't> {
    tx: &'a mut ScopedTx<'g, 'ga, 't>,
}

impl ScopedTrashedTx<'_, '_, '_, '_> {
    /// [`ScopedTx::fetch`], a soft-deleted row included.
    pub async fn fetch<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.tx
            .query::<R>()?
            .with_trashed()
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .first()
            .await
    }

    /// [`fetch`](Self::fetch) or `404`.
    pub async fn fetch_or_404<R: Resource>(&mut self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// [`ScopedTx::fetch_locked`], a soft-deleted row included. A row the actor cannot
    /// read is `None`, and nothing is locked.
    pub async fn fetch_locked<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.tx
            .query::<R>()?
            .with_trashed()
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .lock_rows()
            .await?;
        self.fetch::<R>(id).await
    }

    /// Write a row that may be soft-deleted, as the actor, **inside this transaction**.
    /// The row is locked first. The row stays soft-deleted.
    pub async fn update_with<R: Resource>(
        &mut self,
        id: R::Id,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.tx.update_row(id, changeset, true, None).await
    }
}

impl<'g, 'a, 't> ScopedTx<'g, 'a, 't> {
    /// A read, a lock and a write by key of a **soft-deleted** row, as the actor: see
    /// [`ScopedTrashedTx`].
    pub fn with_trashed(&mut self) -> ScopedTrashedTx<'_, 'g, 'a, 't> {
        ScopedTrashedTx { tx: self }
    }
}

/// The guard that [`ActionContext::unscoped_tx`](crate::ActionContext::unscoped_tx) returns.
///
/// It holds the lock on the transaction of the action and **dereferences to [`TxRepo`]**, so
/// `tx.fetch(..)` works, `&mut tx` coerces to `&mut TxRepo` in a call
/// (`restock(&mut tx, id)`), and `&mut *tx` is a `&mut TxRepo` where no coercion applies, such as
/// a generic argument (the old `MutexGuard<&mut TxRepo>` needed `&mut **` there). It is also a
/// type that a helper can name.
/// It holds the same lock as the guard of [`ActionContext::tx`](crate::ActionContext::tx). Drop
/// it before you call `ctx.tx()` or `ctx.unscoped_tx()` again: otherwise the call fails at once,
/// and the action ends with a `500` (the log says "Drop the earlier guard first"). `ctx.enqueue` of
/// `onrush::jobs` fails the same way: call `enqueue` on the guard. To read as the actor, call
/// `as_actor(*ctx.actor())` on the guard. [`ctx.after_commit`](crate::ActionContext::after_commit)
/// works with the guard alive.
pub struct UnscopedTx<'g, 'a, 't>(ActionTxGuard<'g, 'a, 't>);

impl<'g, 'a, 't> UnscopedTx<'g, 'a, 't> {
    pub(crate) fn new(guard: ActionTxGuard<'g, 'a, 't>) -> Self {
        UnscopedTx(guard)
    }
}

/// The lock on the transaction of an action. A guard that `ctx.tx()` or `ctx.unscoped_tx()`
/// handed to the body counts itself in `mark` while it lives, so the context can tell a guard
/// of the body (a wait on it from the same task never ends) from a short hold of its own.
pub(crate) struct ActionTxGuard<'g, 'a, 't> {
    guard: tokio::sync::MutexGuard<'g, &'a mut TxRepo<'t>>,
    mark: Option<&'g std::sync::atomic::AtomicUsize>,
}

impl<'g, 'a, 't> ActionTxGuard<'g, 'a, 't> {
    pub(crate) fn new(
        guard: tokio::sync::MutexGuard<'g, &'a mut TxRepo<'t>>,
        mark: Option<&'g std::sync::atomic::AtomicUsize>,
    ) -> Self {
        if let Some(mark) = mark {
            mark.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        ActionTxGuard { guard, mark }
    }
}

impl Drop for ActionTxGuard<'_, '_, '_> {
    fn drop(&mut self) {
        if let Some(mark) = self.mark {
            mark.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl<'t> std::ops::Deref for ActionTxGuard<'_, '_, 't> {
    type Target = TxRepo<'t>;
    fn deref(&self) -> &TxRepo<'t> {
        &self.guard
    }
}

impl<'t> std::ops::DerefMut for ActionTxGuard<'_, '_, 't> {
    fn deref_mut(&mut self) -> &mut TxRepo<'t> {
        &mut self.guard
    }
}

impl<'t> std::ops::Deref for UnscopedTx<'_, '_, 't> {
    type Target = TxRepo<'t>;
    fn deref(&self) -> &TxRepo<'t> {
        &self.0
    }
}

impl<'t> std::ops::DerefMut for UnscopedTx<'_, '_, 't> {
    fn deref_mut(&mut self) -> &mut TxRepo<'t> {
        &mut self.0
    }
}

/// How a [`ScopedTx`] reaches its transaction: through the lock of an action's context, or by
/// a plain borrow.
enum Held<'g, 'a, 't> {
    Guard(ActionTxGuard<'g, 'a, 't>),
    Borrowed(&'g mut TxRepo<'t>, std::marker::PhantomData<&'a ()>),
}

/// A transaction scoped to an actor: [`TxRepo::as_actor`], and
/// [`ActionContext::tx`](crate::ActionContext::tx) inside a typed action.
///
/// It reads as `repo.as_actor(actor)` does, and the rules are the same code:
///
/// - every read carries the resource's read scope (its `#[policy(read)]` filter, else the
///   owner rule) as a mandatory filter that no builder method can drop;
/// - a resource that is not actor-aware is refused (`403`), and so is one that eagerly loads
///   an actor-aware model, a `preload` of such a relation and a relation predicate over one;
/// - a hidden row is absent (`fetch` gives `None`, never `403`);
/// - a `#[rush(parent)]` child is reachable only through [`under`](Self::under), which reads
///   the parent through the scope of the actor (a hidden parent is `404`) and narrows the
///   handle to it;
/// - [`Actor::System`] is unscoped.
///
/// [`query`](Self::query) returns the full [`Query`]. Its bulk writes (`update_all`,
/// `destroy_all`, `purge_all`, `delete_unless_last`) carry the write rule of the resource as a
/// `WHERE`, and a per-record `Access` policy refuses them, as on an `ActorRepo`. The reads and
/// the writes see the transaction's own uncommitted writes.
///
/// [`create_with`](Self::create_with) and [`update_with`](Self::update_with) write one row
/// as the actor. [`with_trashed`](Self::with_trashed) explicitly includes soft-deleted rows.
pub struct ScopedTx<'g, 'a, 't> {
    held: Held<'g, 'a, 't>,
    actor: Actor,
    under: Option<crate::parent::ParentGuard>,
}

impl<'g, 'a, 't> ScopedTx<'g, 'a, 't> {
    pub(crate) fn from_guard(guard: ActionTxGuard<'g, 'a, 't>, actor: Actor) -> Self {
        ScopedTx {
            held: Held::Guard(guard),
            actor,
            under: None,
        }
    }

    fn borrowed(
        tx: &'g mut TxRepo<'t>,
        actor: Actor,
        under: Option<crate::parent::ParentGuard>,
    ) -> Self {
        ScopedTx {
            held: Held::Borrowed(tx, std::marker::PhantomData),
            actor,
            under,
        }
    }

    pub(crate) fn txr(&mut self) -> &mut TxRepo<'t> {
        match &mut self.held {
            Held::Guard(guard) => guard,
            Held::Borrowed(tx, _) => tx,
        }
    }

    pub(crate) async fn recheck_parent(&mut self, guard: crate::parent::ParentGuard) -> Result<()> {
        let actor = self.actor;
        let raw = guard.fk.to_display_string();
        (guard.load_in_tx)(
            crate::parent::TxTarget(Target::Tx(self.txr())),
            &actor,
            &raw,
            0,
        )
        .await?;
        self.under = Some(guard);
        Ok(())
    }

    /// Update a live row as this actor. The parent match, read scope and update
    /// policy are checked on the locked row before applying the changeset.
    pub async fn update_with<R: Resource>(
        &mut self,
        id: R::Id,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.update_row(id, changeset, false, None).await
    }

    /// Scoped [`TxRepo::update_with_version`]. Authorization precedes the version check.
    pub async fn update_with_version<R: Resource>(
        &mut self,
        id: R::Id,
        version: i64,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.update_row(id, changeset, false, Some(version)).await
    }

    async fn update_row<R: Resource>(
        &mut self,
        id: R::Id,
        changeset: Changeset<R>,
        trashed: bool,
        expected: Option<i64>,
    ) -> Result<R> {
        let (actor, under) = (self.actor, self.under.clone());
        let txr = self.txr();
        // The audit row names the actor of this handle, as `ScopedTx::create_with` does.
        let who = txr.pending.who;
        if !actor.is_system() {
            txr.pending.who = AuditWho::of(actor);
        }
        let written = crate::repo::scoped_update::<R>(
            txr,
            &actor,
            under.as_ref(),
            id,
            changeset.into_raw(),
            trashed,
            expected,
        )
        .await;
        txr.pending.who = who;
        written
    }

    /// The actor these reads run as.
    pub fn actor(&self) -> Actor {
        self.actor
    }

    /// This handle **narrowed to one parent**, as [`ActorRepo::under`](crate::ActorRepo::under):
    /// `tx.under::<Order>(order_id).await?` reads the order through the scope of the actor (a
    /// hidden or missing order is `404`, up a `#[rush(parent)]` chain too) and returns a handle
    /// on which the children of the order (`OrderLine`, with `#[rush(parent)] order_id`) are
    /// reachable, and only they. Reads and bulk writes carry `order_id = <order>` in the same SQL
    /// as the read scope of the child.
    ///
    /// The returned handle borrows this one. Drop it to use this handle again.
    pub async fn under<P: Resource>(&mut self, id: P::Id) -> Result<ScopedTx<'_, '_, 't>> {
        let actor = self.actor;
        let fk =
            crate::parent::load_parent_id_in_tx::<P>(Target::Tx(self.txr()), &actor, id, 0).await?;
        let guard = crate::parent::ParentGuard {
            parent: P::resource_schema().name,
            parent_type: TypeId::of::<P>(),
            load_in_tx: crate::parent::load_parent_in_tx_at::<P>,
            fk,
        };
        Ok(ScopedTx::borrowed(self.txr(), actor, Some(guard)))
    }

    /// Create a row as the actor, **inside this transaction**: the one-row write that an action
    /// needs for a child. Every rule of `ActorRepo::create_with` applies, and they run in the
    /// same transaction as the action:
    ///
    /// - on a handle from [`under`](Self::under), the `#[rush(parent)]` key is stamped from the
    ///   parent (a `put` of another parent is `403`). A child created with no `under` is a `500`;
    /// - the create pre-check, the mass-assignment guard, the field rules and the `validate`
    ///   hook run, and the owner column is stamped from the actor (a `put` of another owner is
    ///   `403`);
    /// - a foreign key that comes from client input must name a row that the actor can read
    ///   (`422` otherwise);
    /// - the `#[policy(create)]` rule judges the inserted row, and a refusal rolls back the
    ///   whole action;
    /// - an audited resource writes its audit row, which names the actor of this handle (also
    ///   in a plain `repo.transaction`), and the change notice waits for the commit.
    ///
    /// [`Actor::System`] writes trusted, as everywhere. For a write that must skip these rules
    /// use [`ActionContext::unscoped_tx`](crate::ActionContext::unscoped_tx).
    pub async fn create_with<R: Resource>(&mut self, changeset: Changeset<R>) -> Result<R> {
        let (actor, under) = (self.actor, self.under.clone());
        // Client input (`cast`) of a column that the actor may not read is dropped, as in
        // `ActorRepo::create_with` (`#[rush(read_if = ..)]`, ADR 0042). A `put` stays.
        let changeset = crate::resource::drop_hidden_input::<R>(changeset.into_raw(), &actor);
        let guard = crate::scope::child_guard::<R>(&actor, under.as_ref())?;
        let trusted = crate::scope::trusted::<R>(&actor, guard);
        if trusted && guard.is_some() && !actor.is_system() {
            crate::parent::trusted_gate::<R>("creating")?;
        }
        let txr = self.txr();
        txr.ensure_registered::<R>()?;
        let (changes, checked, refs) =
            crate::repo::prepare_create::<R>(&actor, &actor, trusted, guard, changeset)?;
        crate::references::check_refs(&mut txr.tx, txr.sqlite, &actor, &refs).await?;
        if checked {
            crate::policy::lock_parent_for_create::<R>(txr, &changes).await?;
        }
        // The audit row names the actor of this handle, as the scoped bulk writes do. `System`
        // keeps the writer of the transaction (in an action: the caller of a trusted run).
        let who = txr.pending.who;
        if !actor.is_system() {
            txr.pending.who = AuditWho::of(actor);
        }
        let created = if checked {
            // The create policy judges the inserted row. The insert runs in a savepoint that a
            // refusal rolls back: a caller that catches the error and commits its transaction
            // commits no refused row.
            txr.transaction(async |inner| {
                let (exec, out) = inner.split();
                let created = crate::write::create::<R>(exec, out, &changes, None)
                    .await
                    .map_err(crate::repo::conflict_to_validation::<R>)?;
                crate::policy::check_created(&mut inner.tx, inner.sqlite, &actor, &created).await?;
                Ok(created)
            })
            .await
        } else {
            let (exec, out) = txr.split();
            crate::write::create::<R>(exec, out, &changes, None)
                .await
                .map_err(crate::repo::conflict_to_validation::<R>)
        };
        txr.pending.who = who;
        created
    }

    /// The row `id` if the actor may read it, else `None` (hidden, never `403`).
    pub async fn fetch<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        self.query::<R>()?
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .first()
            .await
    }

    /// [`fetch`](Self::fetch) or `404`.
    pub async fn fetch_or_404<R: Resource>(&mut self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// Lock the row `id` if the actor may read it, then read it. A hidden or missing row is
    /// `None` and **nothing is locked**: a caller cannot probe, or stall, a row it cannot see.
    ///
    /// The lock query carries the read scope (`SELECT … FOR UPDATE` with the scope as its
    /// `WHERE`, on PostgreSQL), so PostgreSQL re-checks the scope after it waits for a
    /// competing writer. Use it for a decision that rests on a row other than the action's own
    /// row. See [`TxRepo::fetch_locked`] for why, and for the SQLite note.
    pub async fn fetch_locked<R: Resource>(&mut self, id: R::Id) -> Result<Option<R>> {
        let matched = self
            .query::<R>()?
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .lock_rows()
            .await?;
        // Never pick up a row that became visible after the lock query.
        if matched == 0 {
            return Ok(None);
        }
        self.fetch::<R>(id).await
    }

    /// Delete one row inside this actor's transaction. Hidden and missing rows
    /// return false. A visible row still needs permission to delete.
    pub async fn destroy<R: Resource>(&mut self, id: R::Id) -> Result<bool> {
        let actor = self.actor;
        let guard = crate::scope::child_guard::<R>(&actor, self.under.as_ref())?;
        let trusted = crate::scope::trusted::<R>(&actor, guard);
        let Some(row) = self.fetch_locked::<R>(id).await? else {
            return Ok(false);
        };
        let tx = self.txr();
        if !trusted {
            let allowed = if R::rush_policies().is_some() {
                crate::policy::decide::<R>(
                    &mut tx.tx,
                    tx.sqlite,
                    &actor,
                    crate::policy::Op::Destroy,
                    id,
                    &row,
                    false,
                )
                .await
            } else {
                R::rush_authorize(&actor, crate::Action::Destroy, Some(&row))
            };
            match allowed {
                Ok(()) => {}
                Err(e) if e.status_code() == 404 => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        let who = tx.pending.who;
        if !actor.is_system() {
            tx.pending.who = AuditWho::of(actor);
        }
        let deleted = tx.destroy::<R>(id).await;
        tx.pending.who = who;
        deleted
    }

    /// One readable record by a unique field, including a column unique
    /// within the selected parent (see [`crate::ActorRepo::find_by`]).
    pub async fn find_by<R: Resource, T: FindKey, W>(
        &mut self,
        field: FieldRef<R, T, W>,
        value: impl Into<T::Key>,
    ) -> Result<Option<R>> {
        self.find_by_column::<R>(field.name(), &T::find_key_text(value.into()))
            .await
    }

    /// [`find_by`](Self::find_by) with a run-time column name and a text value.
    pub async fn find_by_column<R: Resource>(
        &mut self,
        field: &str,
        value: &str,
    ) -> Result<Option<R>> {
        // The refusals of a scoped read come first, before any row is looked at.
        if let Some(filter) = self
            .under
            .as_ref()
            .and_then(|g| g.lookup::<R>(field, value))
        {
            return self.query::<R>()?.filter_dyn(filter).first().await;
        }
        drop(self.query::<R>()?);
        let found = R::rush_find_unique(&mut self.txr().tx, field, value).await?;
        match found.and_then(|rec| rec.rush_key()) {
            Some(id) => self.fetch::<R>(id).await,
            None => Ok(None),
        }
    }

    /// Every record the actor may read.
    pub async fn list<R: Resource>(&mut self) -> Result<Vec<R>> {
        self.query::<R>()?.all().await
    }

    /// How many records the actor may read.
    pub async fn count<R: Resource>(&mut self) -> Result<u64> {
        self.query::<R>()?.count().await
    }

    /// A [`Query`] over the rows the actor may read, on this transaction. The scope is part of
    /// it: every builder method and terminal only ever narrows it, the bulk writes included.
    pub fn query<R: Resource>(&mut self) -> Result<Query<'_, R>> {
        let (actor, under) = (self.actor, self.under.clone());
        crate::scope::query::<R>(Target::Tx(self.txr()), &actor, under.as_ref())
    }
}
