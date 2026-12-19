//! [`Repo`] — the single doorway to the database, wrapping a Toasty [`Db`].
//!
//! Phoenix has `MyApp.Repo`; rush has [`Repo`]. It owns the connection pool and
//! exposes a compact, resource-oriented CRUD surface — `create`, `fetch`, `list`,
//! `find_by`, `update`, `destroy`, `count`, plus the scoped
//! [`query`](Repo::query) builder — where each call grabs a pooled Toasty
//! connection and drives the model's generated builders under the hood.
//!
//! Build one by registering your models, then connecting:
//!
//! ```no_run
//! # use onrush_orm::Repo;
//! # async fn demo() -> onrush_core::Result<()> {
//! # use onrush_orm::{Resource, uuid::Uuid};
//! # #[derive(toasty::Model, Resource)] struct Post { #[key] #[auto] id: Uuid, title: String }
//! let repo = Repo::builder().register::<Post>().connect("sqlite::memory:").await?;
//! repo.sync_schema().await?; // create tables from the registered models + self-check
//! # Ok(())
//! # }
//! ```
//!
//! Or skip the per-model bookkeeping: [`register_all`](RepoBuilder::register_all)
//! registers every `#[derive(Resource)]` model in the binary, so the
//! model declaration is the single source of truth:
//!
//! ```no_run
//! # use onrush_orm::Repo;
//! # async fn demo() -> onrush_core::Result<()> {
//! let repo = Repo::builder().register_all().connect("sqlite::memory:").await?;
//! repo.sync_schema().await?;
//! # Ok(())
//! # }
//! ```

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use toasty::Db;
use toasty::schema::ModelSet;
use toasty::schema::db;

use onrush_core::{Action, Actor, AnyId, Error, Result};

use crate::changes::{ChangeKind, ChangeSink, Outbox};
use crate::changeset::{Changeset, RawChangeset};
use crate::field::FieldRef;
use crate::parent::{ParentGuard, trusted_gate};
use crate::query::{BulkScope, FilterNode, FilterOp, FilterSpec, Query};
use crate::resource::Changes;
use crate::resource::{Registered, Resource};
use crate::value::{FindKey, Value};

/// The public message of a foreign-key violation that [`map_toasty_err`] cannot place.
const FK_VIOLATION_MESSAGE: &str = "the request violates a data-relationship constraint";

/// A foreign-key violation met by a **delete** is a `409`: other rows still name the row.
/// (The same violation on an insert or an update means a dangling key, and stays a `400`.)
/// Every write path of a delete runs its error through this. The message has no table or
/// column name, because the raw driver text never reaches a client.
pub(crate) fn fk_delete_conflict(e: Error) -> Error {
    match e {
        Error::BadRequest(m) if m == FK_VIOLATION_MESSAGE => {
            Error::conflict("these rows are still used by other records")
        }
        other => other,
    }
}

/// Translate a Toasty error into rush's vocabulary, special-casing the ones that
/// carry meaning (unique violations → `409 Conflict`, foreign-key violations → `400`,
/// schema mismatches → `500` with a remediation hint). Every delete path then turns a
/// foreign-key `400` into a `409`: other rows still use the row.
///
/// Toasty collapses database-driver failures — *including* constraint violations — into a
/// single opaque error whose `Display` carries the raw driver string: table names, column
/// names, and sometimes the offending value. That string must never reach a client (every
/// non-`Internal` [`Error`] is public, see [`Error::is_public`]). So we classify on the raw
/// message but return a **generic** public message, keeping the raw detail in the logs (and
/// in the non-public `Internal` variant) for diagnosis.
pub fn map_toasty_err(e: toasty::Error) -> Error {
    let raw = e.to_string();
    let lower = raw.to_ascii_lowercase();

    // Unique / primary-key violation, across backends:
    //   sqlite   → "UNIQUE constraint failed: users.email"
    //   postgres → "duplicate key value violates unique constraint \"...\""
    //   mysql    → "Duplicate entry '...' for key '...'"
    // Matching on "unique"/"duplicate" deliberately *excludes* NOT NULL / FOREIGN KEY /
    // CHECK failures — they also say "constraint" but are not conflicts (the old
    // `contains("constraint")` test turned every one of them into a bogus 409).
    if lower.contains("unique") || lower.contains("duplicate") {
        tracing::debug!(error = %raw, "unique constraint violation");
        return Error::conflict("a record with these values already exists");
    }

    // Foreign-key violation. This covers both directions — inserting/updating a row that
    // points at a missing parent, *and* deleting/updating a parent that's still
    // referenced — so the public message stays generic and doesn't assert which.
    if lower.contains("foreign key") {
        tracing::debug!(error = %raw, "foreign key violation");
        return Error::bad_request(FK_VIOLATION_MESSAGE);
    }

    // Schema drift / missing schema. Backends phrase it differently:
    //   sqlite   → "no such table: posts" / "no such column" / "has no column named"
    //   postgres → "relation \"posts\" does not exist" / "column \"x\" does not exist"
    //   mysql    → "Unknown column 'x'" / "Table 'db.posts' doesn't exist"
    // These are the two classic lifecycle mistakes in a no-migrations framework
    // (forgot `sync_schema`, or the model changed under an existing table), so the
    // internal error carries the remediation alongside the raw detail.
    if lower.contains("no such table")
        || lower.contains("no such column")
        || lower.contains("no column named")
        || lower.contains("does not exist")
        || lower.contains("doesn't exist")
        || lower.contains("unknown column")
    {
        tracing::error!(error = %raw, "schema mismatch");
        return Error::internal(format!(
            "database error: {raw} — hint: if the table is missing, call \
             `repo.sync_schema()` after connecting (it creates tables for registered \
             models); in an app with migrations, add the table with `rush db diff <name>` \
             then `rush db migrate`; if a column is missing, the model changed after the table was \
             created — apply it with a migration (`rush db diff <name>` then \
             `rush db migrate`), or in development delete the dev database and re-run \
             `sync_schema()`"
        ));
    }

    // Pool exhaustion / a lost connection / a timed-out transaction: transient and
    // retryable, never the client's fault, so a 503 rather than a 500.
    if e.is_connection_pool() || e.is_connection_lost() || e.is_transaction_timeout() {
        tracing::warn!(error = %raw, "database connection unavailable");
        return Error::ServiceUnavailable(
            "the database is temporarily unavailable; retry shortly".into(),
        );
    }

    // SQLite lock contention that outlived the driver's busy timeout: transient by
    // nature, so a retryable 503 rather than a 500. The raw text stays in the logs.
    if lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("database is busy")
    {
        tracing::warn!(error = %raw, "database busy");
        return Error::ServiceUnavailable("the database is busy; retry shortly".into());
    }

    // PostgreSQL ended this transaction to break a lock cycle (`deadlock detected`, 40P01) or a
    // serialization conflict (`could not serialize access`, 40001). The transaction rolled
    // back, and the same work can succeed on a retry, so it is a 503 and not a 500. Two
    // transactions that lock the same rows in opposite orders are the usual cause: lock
    // several rows in one `lock_rows` call, which locks in key order.
    if lower.contains("deadlock detected") || lower.contains("could not serialize access") {
        tracing::warn!(error = %raw, "transaction aborted by a lock or serialization conflict");
        return Error::ServiceUnavailable(
            "the database aborted a conflicting transaction; retry shortly".into(),
        );
    }

    // Anything else is an unexpected server-side failure. The raw message stays in the
    // (non-public) `Internal` variant — logged, never shown to clients verbatim.
    tracing::error!(error = %raw, "database error");
    Error::internal(format!("database error: {raw}"))
}

/// Accumulates the set of models to register, then opens the database.
#[derive(Default, Clone)]
pub struct RepoBuilder {
    models: ModelSet,
    /// The models registered on this builder, by [`TypeId`]. Carried into the
    /// [`Repo`] so every generic method can fail with a *named* diagnostic instead of
    /// letting Toasty panic on an unknown model (see [`Repo`] docs).
    registered: HashSet<TypeId>,
    /// How long a SQLite read-write transaction may wait for the write gate; `None`
    /// keeps [`DEFAULT_WRITE_WAIT`].
    write_wait: Option<Duration>,
    pool: PoolOptions,
    /// `true` once [`strict_nullability(false)`](RepoBuilder::strict_nullability) was
    /// called (the field is inverted so the derived `Default` is strict).
    lenient_nullability: bool,
    /// `true` once [`foreign_keys(false)`](RepoBuilder::foreign_keys) was called.
    no_foreign_keys: bool,
    /// `true` once [`change_notices(false)`](RepoBuilder::change_notices) was called (inverted
    /// so the derived `Default` keeps notices on).
    notices_off: bool,
    /// Where the roles of an actor come from; see [`claims_from`](RepoBuilder::claims_from).
    claims: Option<crate::claims::ClaimsSource>,
    /// The model of the users; see [`actor_model`](RepoBuilder::actor_model).
    actor_model: Option<&'static str>,
}

/// How long a request waits for a free pooled connection before failing with a `503`,
/// unless [`PoolOptions::wait_timeout`] says otherwise.
pub const DEFAULT_POOL_WAIT: Duration = Duration::from_secs(5);

/// Connection-pool limits for [`RepoBuilder::pool`]. Every field left `None` keeps
/// the default: Toasty's pool size, a [`DEFAULT_POOL_WAIT`] (5 s) wait for a free
/// connection, and Toasty's connection-creation timeout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolOptions {
    /// Maximum number of pooled connections.
    pub max_size: Option<usize>,
    /// How long a request waits for a free connection before failing with a `503`.
    /// `None` is [`DEFAULT_POOL_WAIT`] (5 s); `Some(Duration::ZERO)` waits without
    /// limit (`DATABASE_POOL_TIMEOUT=0`).
    pub wait_timeout: Option<Duration>,
    /// How long opening a new connection may take before failing with a `503`.
    pub create_timeout: Option<Duration>,
}

impl PoolOptions {
    /// [`from_env_map`](Self::from_env_map) on the process environment.
    ///
    /// The scaffold's `connect_repo` passes the result to [`RepoBuilder::pool`], so the app,
    /// its seed, its console and its `db` commands all use the same pool limits.
    pub fn from_env() -> Result<Self> {
        Self::from_env_map(&std::env::vars().collect())
    }

    /// Parse `DATABASE_POOL_SIZE` (a positive integer) and `DATABASE_POOL_TIMEOUT`
    /// (whole seconds; sets the wait timeout, and `0` means wait without limit) from
    /// `vars`. Absent keys leave
    /// the field `None`; a malformed value is an [`Error::refusal`] that names the variable. Pure, so
    /// it is testable without touching the process environment.
    pub fn from_env_map(vars: &std::collections::HashMap<String, String>) -> Result<Self> {
        fn parse(
            vars: &std::collections::HashMap<String, String>,
            key: &str,
            allow_zero: bool,
        ) -> Result<Option<u64>> {
            match vars.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
                None => Ok(None),
                Some(v) => match v.parse::<u64>() {
                    Ok(n) if n > 0 || allow_zero => Ok(Some(n)),
                    // A refusal: `main` and the `db` commands print the plain advice,
                    // not `BadRequest(..)` (a bad variable is not an HTTP request).
                    _ => Err(Error::refusal(format!(
                        "{key} must be a {}integer, got {v:?}",
                        if allow_zero {
                            "whole number of seconds (0 waits without limit) or an "
                        } else {
                            "positive "
                        }
                    ))),
                },
            }
        }
        Ok(Self {
            max_size: parse(vars, "DATABASE_POOL_SIZE", false)?.map(|n| n as usize),
            wait_timeout: parse(vars, "DATABASE_POOL_TIMEOUT", true)?.map(Duration::from_secs),
            create_timeout: None,
        })
    }
}

/// How long a SQLite write waits for the write gate by default (see
/// [`RepoBuilder::write_wait`]).
pub const DEFAULT_WRITE_WAIT: Duration = Duration::from_secs(15);

impl RepoBuilder {
    /// Register a model with the schema. Call once per resource before
    /// [`connect`](RepoBuilder::connect) — or use
    /// [`register_all`](Self::register_all) and skip the bookkeeping.
    ///
    /// Note: Toasty pulls a model's *relations* into its schema automatically, but the
    /// repo's own registration check is explicit — every model you call repo methods
    /// on needs its own `register::<M>()` (or `register_all`).
    pub fn register<M: toasty::schema::Model + 'static>(mut self) -> Self {
        M::register(&mut self.models);
        self.registered.insert(TypeId::of::<M>());
        self
    }

    /// Register **every** resource declared in the binary — each `#[derive(Resource)]`
    /// model self-registers at link time (via [`inventory`]), and this
    /// replays that list into the schema. One model declaration is then the single
    /// source of truth: no second, distant edit site in `main()` to forget.
    ///
    /// Explicit [`register::<M>()`](Self::register) still works (and composes with
    /// this); reach for it when a binary deliberately wants a *subset* of its declared
    /// models on one repo.
    pub fn register_all(mut self) -> Self {
        for entry in inventory::iter::<Registered> {
            (entry.register)(&mut self.models);
            self.registered.insert((entry.type_id)());
        }
        // The audit table, when any resource is `#[rush(audited)]` (ADR 0033).
        if crate::audit::any_audited() {
            self = self.audit_trail();
        }
        self
    }

    /// Register the audit table (`onrush_audit`) that a `#[rush(audited)]` resource writes to.
    /// [`register_all`](Self::register_all) does it for you. Call it when you register the
    /// models one by one with [`register`](Self::register). It is safe to call twice.
    pub fn audit_trail(mut self) -> Self {
        if self.registered.insert(crate::audit::model_type_id()) {
            crate::audit::register(&mut self.models);
        }
        self
    }

    /// How long a write on SQLite (a read-write transaction, or an autocommit write on a
    /// file, see [`Repo::write_permit`]) waits for the write gate — for every write queued
    /// ahead of it on this repo — before failing with a retryable `503`
    /// ([`Error::ServiceUnavailable`]). Defaults to
    /// [`DEFAULT_WRITE_WAIT`]. The wait
    /// is also what turns a `Repo::transaction` opened inside another transaction's
    /// closure on the same repo (which can never get the lock) into an error instead
    /// of a hang — nest with [`TxRepo::transaction`](crate::TxRepo::transaction).
    /// Ignored on other backends.
    pub fn write_wait(mut self, wait: Duration) -> Self {
        self.write_wait = Some(wait);
        self
    }

    /// Set the connection-pool limits (see [`PoolOptions`]). Unset fields keep the
    /// defaults, so a request waits at most [`DEFAULT_POOL_WAIT`] (5 s) for a free
    /// connection unless `wait_timeout` says otherwise (`Some(Duration::ZERO)` waits
    /// without limit). A timeout surfaces as a `503` ([`Error::ServiceUnavailable`]).
    pub fn pool(mut self, options: PoolOptions) -> Self {
        self.pool = options;
        self
    }

    /// Whether nullability drift fails the boot schema check. **On by default**: a
    /// column whose NOT NULL-ness disagrees with the model (`T` vs `Option<T>`) makes
    /// [`sync_schema`](Repo::sync_schema) and [`check_schema`](Repo::check_schema)
    /// return an error naming every such column, because a NULL under a required field
    /// fails each read of that row and a NULL written to a NOT NULL column fails each
    /// request. `strict_nullability(false)` is the escape hatch for a database you
    /// cannot fix yet: the drift is then only logged as a warning, once per column per
    /// boot. `rush db diff` plans the fix.
    pub fn strict_nullability(mut self, strict: bool) -> Self {
        self.lenient_nullability = !strict;
        self
    }

    /// Whether the schema has a `FOREIGN KEY` for each `belongs_to`. **On by default**:
    /// [`sync_schema`](Repo::sync_schema), `rush db baseline` and `rush db diff` write the
    /// constraints, and the boot warns about a table that lacks one.
    ///
    /// `foreign_keys(false)` writes and checks none. Use it when the app builds a parent with
    /// an `#[auto] Uuid` key and its children in one Toasty call
    /// (`Post::create().comments([..])`): Toasty inserts the children first, and a
    /// constraint refuses that order. (An `i64` parent goes first.) A required `has_one` pair
    /// never gets a constraint, for the same reason.
    pub fn foreign_keys(mut self, on: bool) -> Self {
        self.no_foreign_keys = !on;
        self
    }

    /// Whether the repo records [change notices](crate::changes) for the writes it commits.
    /// **On by default.** A repo with no sink installed pays one atomic load per write. Inside an
    /// app, `AppState::new` installs the pub/sub sink, so each write also builds a small notice and
    /// checks the topics' subscriber counts (a few small allocations; nothing is serialised unless
    /// a subscriber or a cluster forwarder is there to receive it).
    /// `change_notices(false)` is the kill switch for offline tools, migrations and seed
    /// binaries: every write on the resulting repo, and on every clone of it, records and
    /// publishes nothing. There is no per-call opt-out: a quiet write that leaves a live view
    /// stale is a silent bug.
    pub fn change_notices(mut self, enabled: bool) -> Self {
        self.notices_off = !enabled;
        self
    }

    /// Give actors roles and typed claims: the **claims source**. A user actor gets the claims that `read` builds
    /// from its row of model `U` (`Repo::resolve_actor` runs it). A `#[policy]` then asks
    /// `actor.has_role("manager")`. `read` can add typed claims too (`Claims::roles(..).with(KEY, v)`,
    /// read with `actor.claims_of(KEY)`). Register at most one source. A second call replaces the first.
    ///
    /// A user id with no row, or of the other id kind than `U`, has no role. The roles are read
    /// again for every request, so a role change or a deleted user takes effect at once. The
    /// column that holds the role should be `#[rush(readonly)]`, so no client can set it.
    ///
    /// ```
    /// # use onrush::prelude::*;
    /// # #[onrush::resource]
    /// # struct Staff { #[key] #[auto] id: Uuid, #[rush(readonly)] role: String }
    /// let builder = Repo::builder()
    ///     .register::<Staff>()
    ///     .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()));
    /// # let _ = builder;
    /// ```
    pub fn claims_from<U: Resource>(mut self, read: fn(&U) -> onrush_core::Claims) -> Self {
        self.claims = Some(crate::claims::ClaimsSource::from_model::<U>(read));
        self.actor_model.get_or_insert(U::resource_schema().name);
        self
    }

    /// Name the model of the users, so that a page can print who did something (the History
    /// of a derived show page prints the `#[rush(label)]` of the user, not the raw id).
    /// [`claims_from`](Self::claims_from) sets it too, unless you call this first or after it.
    /// The model needs a `#[rush(label)]` column or a `label_with` function. Without one, a page
    /// prints `user <id>`. Every viewer who may read a user row reads its label: do not label a
    /// private column (an email) of a user model that every signed-in user may read. When a registered resource is `audited` or has an `#[rush(actor)]`
    /// column and no call names the model, the boot of the web app logs one `warn`.
    pub fn actor_model<U: Resource>(mut self) -> Self {
        self.actor_model = Some(U::resource_schema().name);
        self
    }

    /// [`claims_from`](Self::claims_from) for roles and claims that do not live on the user row: a join
    /// table, an organization, a remote service. `resolve` gets a repo and the user id.
    pub fn claims_with<F, Fut>(mut self, resolve: F) -> Self
    where
        F: Fn(Repo, AnyId) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<onrush_core::Claims>> + Send + 'static,
    {
        self.claims = Some(crate::claims::ClaimsSource::from_fn(resolve));
        self
    }

    /// Connect to `database_url` (e.g. `sqlite::memory:`, `sqlite:app.db`, or a
    /// `postgres://…` URL when built with the `postgres` feature) with the registered
    /// models. The driver is chosen from the URL scheme. Use the file form
    /// `sqlite:<path>`.
    ///
    /// Errors before any query when the models cannot run on this backend: a foreign
    /// key stored unlike the key it references, a uuid stored as text on PostgreSQL, or a
    /// `#[unique]` `Decimal` column on SQLite (which would compare text).
    pub async fn connect(self, database_url: &str) -> Result<Repo> {
        // Change-notice topics key on the table name: two resources on one table would share
        // them (and Toasty cannot map two models to one table). Refused before the schema is
        // built.
        let mut models = self.models;
        // A resource with `#[rush(sequence)]` needs the counter table that onrush owns.
        if inventory::iter::<Registered>
            .into_iter()
            .any(|entry| (entry.sequenced)() && self.registered.contains(&(entry.type_id)()))
        {
            crate::sequence::register(&mut models);
        }
        crate::changes::check_unique_tables(&models)?;
        let mut builder = Db::builder();
        builder.models(models);
        if is_in_memory_sqlite(database_url) {
            // The driver caps an in-memory pool at one connection (each connection would be
            // its own empty database) and logs a warning whenever the requested size is
            // larger. Asking for the cap up front changes nothing but that warning.
            builder.max_pool_size(1);
        } else if let Some(n) = self.pool.max_size {
            builder.max_pool_size(n);
        }
        builder.pool_wait_timeout(pool_wait(self.pool.wait_timeout));
        if let Some(t) = self.pool.create_timeout {
            builder.pool_create_timeout(Some(t));
        }
        let connected = builder.connect(database_url).await;
        if let Err(e) = &connected
            && e.to_string().contains("feature not enabled")
        {
            return Err(missing_driver(database_url, &e.to_string()));
        }
        // A refusal: a wrong URL or a database that is down is the operator's to fix.
        let db = connected
            .map_err(|e| Error::refusal(format!("could not connect to database: {e:#}")))?;
        // A foreign key stored differently from the key it references cannot be joined.
        crate::fk_storage::check_fk_storage(&db)?;
        if database_url
            .split(':')
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("sqlite"))
        {
            crate::fk_storage::check_sqlite_decimal_unique(&db)?;
        }
        if matches!(
            database_url
                .split(':')
                .next()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("postgres" | "postgresql")
        ) {
            crate::fk_storage::check_pg_uuid_storage(&db)?;
        }
        let repo = Repo {
            db: Arc::new(db),
            registered: Arc::new(self.registered),
            write_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            write_wait: self.write_wait.unwrap_or(DEFAULT_WRITE_WAIT),
            nullability_warned: Arc::default(),
            slow_reads: Arc::default(),
            strict_nullability: !self.lenient_nullability,
            foreign_keys: !self.no_foreign_keys,
            changes: Arc::new(crate::changes::ChangeHub::new(!self.notices_off)),
            claims: self.claims,
            actor_model: self.actor_model,
        };
        repo.enable_wal().await;
        Ok(repo)
    }
}

/// The pool wait handed to Toasty: the default when unset, unbounded for zero.
fn pool_wait(requested: Option<Duration>) -> Option<Duration> {
    match requested {
        None => Some(DEFAULT_POOL_WAIT),
        Some(t) if t.is_zero() => None,
        Some(t) => Some(t),
    }
}

/// Whether `database_url` names an in-memory SQLite database (`sqlite::memory:`), the one
/// case where the driver caps the pool at a single connection.
fn is_in_memory_sqlite(database_url: &str) -> bool {
    database_url.trim() == "sqlite::memory:"
}

/// The hold on the SQLite write gate of a [`Repo`]; see [`Repo::write_permit`]. Dropping it
/// lets the next queued writer run. It is empty on PostgreSQL.
#[must_use = "the gate is held only while the permit lives"]
#[derive(Debug)]
pub struct WritePermit(#[allow(dead_code)] Option<tokio::sync::OwnedSemaphorePermit>);

impl WritePermit {
    /// No hold: for PostgreSQL, a read, or a transaction that holds the gate already.
    pub(crate) fn none() -> Self {
        WritePermit(None)
    }
}

/// A cheaply-cloneable handle to the database. Clone it freely into app state and
/// handlers; clones share one pool.
///
/// Every generic method first checks that the model was registered on this repo's
/// builder, failing with an actionable internal error (`` `Post` is not registered
/// with this Repo — add `.register::<Post>()` … ``) instead of letting Toasty panic
/// with `invalid model ID` deep inside a connection task.
#[derive(Clone)]
pub struct Repo {
    db: Arc<Db>,
    pub(crate) slow_reads: Arc<crate::diagnostics::SlowReads>,
    pub(crate) registered: Arc<HashSet<TypeId>>,
    /// Admits one read-write transaction at a time on SQLite (see
    /// [`Repo::transaction_with`]); unused on other backends.
    pub(crate) write_gate: Arc<tokio::sync::Semaphore>,
    /// How long a transaction waits on `write_gate` before a `503`.
    pub(crate) write_wait: Duration,
    /// `(table, column)` pairs already reported as nullability drift, so the warning
    /// is logged once per boot even though `sync_schema` and a later `check_schema`
    /// both run the probe. A column that stops drifting is forgotten.
    nullability_warned: Arc<std::sync::Mutex<HashSet<(String, String)>>>,
    /// Nullability drift is a boot error (the default) rather than a warning; see
    /// [`RepoBuilder::strict_nullability`].
    strict_nullability: bool,
    /// Create and check a `FOREIGN KEY` for each `belongs_to`; see [`RepoBuilder::foreign_keys`].
    foreign_keys: bool,
    /// The change-notice sinks, shared by every clone (see [`crate::changes`]).
    pub(crate) changes: Arc<crate::changes::ChangeHub>,
    /// Where the roles of an actor come from (see [`crate::claims`]).
    pub(crate) claims: Option<crate::claims::ClaimsSource>,
    /// The model of the users (see [`RepoBuilder::actor_model`]).
    pub(crate) actor_model: Option<&'static str>,
}

impl Repo {
    /// Start building a repo by registering models.
    pub fn builder() -> RepoBuilder {
        RepoBuilder::default()
    }

    /// Switch a file-backed SQLite database to WAL journaling, so readers no longer
    /// block the (single) writer and vice versa. The mode is stored in the database
    /// file, so one connection setting it covers the whole pool and later boots.
    /// In-memory databases (no journal to switch) and other backends are left alone;
    /// failure (e.g. a read-only filesystem) is logged and non-fatal.
    async fn enable_wal(&self) {
        if self.sql_backend() != Ok(SqlBackend::Sqlite)
            || self.db.driver().url() == "sqlite::memory:"
        {
            return;
        }
        let result = match self.connection().await {
            Ok(mut conn) => toasty::sql::query("PRAGMA journal_mode=WAL")
                .column_types([toasty::stmt::Type::String])
                .exec(&mut conn)
                .await
                .map(|_| ())
                .map_err(map_toasty_err),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(error = %e, "could not enable WAL on the SQLite database; continuing");
        }
    }

    /// Borrow the underlying Toasty [`Db`] for advanced use (transactions, raw SQL,
    /// the typed query API).
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Create the tables for the registered models if they don't yet exist, then run
    /// the [schema self-check](Self::check_schema). The schema is derived from the
    /// models themselves — there are no SQL migration files for the common case.
    ///
    /// This is **idempotent** and safe to run on every boot. It creates each declared
    /// table the database lacks (the `CREATE TABLE` with a `FOREIGN KEY` clause for each
    /// `belongs_to`, parents first, and the indexes). A table that exists is not altered.
    /// What table creation cannot fix — a column or index the model gained after its
    /// table was created — is caught by the [`check_schema`](Self::check_schema)
    /// verification that runs after, failing boot with a named, actionable error instead
    /// of a driver panic on the first request. A missing `FOREIGN KEY` on an old table is
    /// only a warning: `rush db diff` plans the constraint.
    ///
    /// It also creates each table of an extension that the app links and the database lacks
    /// (see [`FrameworkTable`](crate::FrameworkTable)): the baseline file holds these tables,
    /// so a database that `sync_schema` made matches the baseline.
    pub async fn sync_schema(&self) -> Result<()> {
        self.sync_schema_with(true).await
    }

    /// [`sync_schema`](Self::sync_schema) without the tables of the extensions.
    pub(crate) async fn sync_model_tables(&self) -> Result<()> {
        self.sync_schema_with(false).await
    }

    async fn sync_schema_with(&self, extension_tables: bool) -> Result<()> {
        crate::migrations::ensure_not_managed(self).await?;
        // A table that cannot be created (an old table of the wrong shape, a key that the
        // database refuses) is first left to the schema verification, which names the column
        // and the fix. Only when that finds nothing does the create error itself surface.
        let failed = self.create_missing_tables().await?;
        if extension_tables {
            self.create_framework_tables().await?;
        }
        self.verify_schema(SchemaCheck::AfterSync).await?;
        failed.map_or(Ok(()), Err)
    }

    /// Create each table of an extension (see [`crate::FrameworkTable`]) that the live database
    /// lacks. The statements are `IF NOT EXISTS`, so a concurrent boot is no error.
    async fn create_framework_tables(&self) -> Result<()> {
        let Ok(backend) = self.sql_backend() else {
            return Ok(());
        };
        let tables = crate::framework_tables();
        if tables.is_empty() {
            return Ok(());
        }
        let catalog = self
            .live_catalog()
            .await
            .map_err(|e| Error::internal(format!("could not sync schema: {e}")))?;
        let missing: Vec<_> = tables
            .into_iter()
            .filter(|table| !catalog.tables.contains(table.name))
            .collect();
        if missing.is_empty() {
            // Nothing to create: no wait on the write gate.
            return Ok(());
        }
        let (mut conn, _permit) = self.write_connection().await?;
        for table in missing {
            for stmt in (table.statements)(backend) {
                match toasty::sql::statement(stmt.clone()).exec(&mut conn).await {
                    Ok(_) => {}
                    // Two boots at once: PostgreSQL can fail a `CREATE … IF NOT EXISTS` that
                    // races another one (a duplicate row in `pg_type` or `pg_class`). The
                    // other boot made the object, so this is no error.
                    Err(e)
                        if e.to_string().contains("already exists")
                            || e.to_string().contains("duplicate key value") => {}
                    Err(e) => {
                        return Err(Error::internal(format!(
                            "could not sync schema: creating `{}` failed at `{stmt}`: {e}",
                            table.name
                        )));
                    }
                }
            }
            tracing::info!(table = table.name, "created missing table of an extension");
        }
        Ok(())
    }

    /// Create each declared table the live database lacks: the `CREATE TABLE` (with its
    /// `FOREIGN KEY` clauses) and its secondary indexes, parents before children. The
    /// statements are the ones [`baseline_plan`](crate::migrations::baseline_plan) writes.
    ///
    /// A table that exists is left alone, whatever its columns: the schema verification
    /// that follows reports drift with the full migration remediation. A table that
    /// another process created a moment ago ("already exists") is not an error.
    async fn create_missing_tables(&self) -> Result<Option<Error>> {
        let backend = match self.sql_backend() {
            Ok(backend) => backend,
            // A backend with no catalog probe keeps Toasty's own push.
            Err(_) => {
                return match self.db.push_schema().await {
                    Ok(()) => Ok(None),
                    Err(e) if e.to_string().contains("already exists") => Ok(None),
                    Err(e) => Err(Error::internal(format!("could not sync schema: {e}"))),
                };
            }
        };
        let catalog = self
            .live_catalog()
            .await
            .map_err(|e| Error::internal(format!("could not sync schema: {e}")))?;
        let missing: Vec<&toasty::schema::db::Table> = self
            .db
            .schema()
            .db
            .tables
            .iter()
            .filter(|t| !catalog.tables.contains(&t.name))
            .collect();
        if missing.is_empty() {
            return Ok(None);
        }
        let groups = crate::migrations::create_groups(self, backend, &missing, &catalog.tables)?;
        let (mut conn, _permit) = self.write_connection().await?;
        let mut failed = None;
        'groups: for (table, statements) in groups {
            for stmt in &statements {
                match toasty::sql::statement(stmt.clone()).exec(&mut conn).await {
                    Ok(_) => {}
                    Err(e) if e.to_string().contains("already exists") => {
                        tracing::debug!(%table, error = %e, "table exists already; skipping it");
                        continue 'groups;
                    }
                    Err(e) => {
                        tracing::warn!(%table, statement = %stmt, error = %e, "creating a missing table failed; the schema self-check reports it");
                        failed.get_or_insert_with(|| {
                            Error::internal(format!(
                                "could not sync schema: creating `{table}` failed: {e}"
                            ))
                        });
                        continue 'groups;
                    }
                }
            }
            tracing::info!(%table, "created missing table");
        }
        Ok(failed)
    }

    /// Probe the live database for every registered model's table and declared
    /// columns, so schema drift fails **at boot** with a named error instead of as a
    /// driver panic on the first request.
    ///
    /// [`sync_schema`](Self::sync_schema) runs this automatically; call it directly
    /// when an app connects to a database it deliberately doesn't sync (e.g. one
    /// managed by external migrations).
    ///
    /// Backend support: on SQLite (the dev default) the probe reads `sqlite_master` /
    /// `pragma_table_info`, which can't trip the driver; on PostgreSQL it reads
    /// `information_schema`. Other backends are skipped (best-effort) with a debug
    /// log — they still benefit from the [`map_toasty_err`] remediation hints.
    pub async fn check_schema(&self) -> Result<()> {
        self.verify_schema(SchemaCheck::Standalone).await
    }

    /// The explicit doctor check treats a missing constraint or failed catalog
    /// read as a failure even when an app allows a warning at startup.
    pub async fn check_schema_strict(&self) -> Result<()> {
        let catalog = self.live_catalog().await?;
        let backend = self
            .sql_backend()
            .map_err(|_| Error::refusal("Unsupported database"))?;
        self.verify_catalog(SchemaCheck::Standalone, backend, &catalog, true)
    }

    async fn verify_schema(&self, context: SchemaCheck) -> Result<()> {
        let mut backend = SqlBackend::Sqlite;
        let catalog = match self.sql_backend() {
            // Catalog probes exist only for the SQL backends rush targets; others are
            // skipped (best-effort) — they still benefit from the [`map_toasty_err`]
            // remediation hints.
            Err(scheme) => {
                tracing::debug!(
                    backend = scheme,
                    "schema self-check is not implemented for this backend; skipping"
                );
                return Ok(());
            }
            // SQLite is the dev default; a probe failure there is a real error.
            Ok(SqlBackend::Sqlite) => self.live_catalog().await?,
            // Best-effort on Postgres: rush's primary dev target is SQLite, so an
            // unexpected `information_schema` failure is logged, not fatal.
            Ok(SqlBackend::Postgres) => match self.live_catalog().await {
                Ok(catalog) => {
                    backend = SqlBackend::Postgres;
                    catalog
                }
                Err(e) => {
                    tracing::warn!(error = %e, "schema self-check could not read information_schema; skipping");
                    return Ok(());
                }
            },
        };

        self.verify_catalog(context, backend, &catalog, false)
    }

    fn verify_catalog(
        &self,
        context: SchemaCheck,
        backend: SqlBackend,
        catalog: &LiveCatalog,
        strict: bool,
    ) -> Result<()> {
        let mut drifts = Vec::new();
        for table in &self.db.schema().db.tables {
            let Some(cols) = catalog.columns.get(&table.name) else {
                return Err(missing_table_error(
                    &table.name,
                    context,
                    catalog.tables.contains("schema_migrations"),
                ));
            };
            for column in &table.columns {
                if !cols.iter().any(|c| c == &column.name) {
                    return Err(missing_column_error(
                        &table.name,
                        &column.name,
                        catalog.tables.contains("schema_migrations"),
                    ));
                }
                // The declared type too: a table created for an `i64` model passes the
                // name check under a `Uuid` model and then panics inside the SQLite
                // driver on the first read (`todo!("ty=Bytes")`).
                let live_ty = catalog
                    .column_types
                    .get(&table.name)
                    .and_then(|types| types.get(&column.name));
                if let Some(live_ty) = live_ty
                    && let Some(err) = column_type_drift(
                        &table.name,
                        column,
                        live_ty,
                        crate::aggregate::is_uuid_model_column(&self.db, &table.name, &column.name),
                        matches!(self.sql_backend(), Ok(SqlBackend::Sqlite)),
                    )
                {
                    return Err(err);
                }
                // Nullability: reads of a NULL under a required field fail per row,
                // writes of a NULL under a NOT NULL column fail per request, so drift is
                // a boot error (collected over every table, reported together) unless
                // `strict_nullability(false)` downgrades it to a warning.
                let live_nullable = catalog
                    .column_nullable
                    .get(&table.name)
                    .and_then(|flags| flags.get(&column.name))
                    .copied();
                if let Some(live_nullable) = live_nullable {
                    let key = (table.name.clone(), column.name.clone());
                    let mut warned = self
                        .nullability_warned
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if nullability_drifts(table, column, live_nullable) {
                        let message = nullability_drift_message(
                            backend,
                            &table.name,
                            &column.name,
                            live_nullable,
                        );
                        if self.strict_nullability || strict {
                            drifts.push(message);
                        } else if warned.insert(key) {
                            tracing::warn!(table = %table.name, column = %column.name, "{message}");
                        }
                    } else {
                        warned.remove(&key);
                    }
                }
            }
            // Declared secondary indexes must really exist too — a `#[unique]`
            // added after the table was created is otherwise silently unenforced
            // (duplicates insert with no error anywhere).
            for index in &table.indices {
                if index.primary_key {
                    continue;
                }
                let declared = index_column_names(table, index);
                if !index_satisfied(catalog.indexes.get(&table.name), &declared, index.unique) {
                    return Err(missing_index_error(
                        &table.name,
                        index,
                        &declared,
                        catalog.tables.contains("schema_migrations"),
                    ));
                }
            }
        }
        if !drifts.is_empty() {
            return Err(nullability_drift_error(&drifts));
        }
        if strict {
            for key in self.declared_foreign_keys() {
                if !catalog
                    .foreign_keys
                    .get(&key.table)
                    .is_some_and(|keys| keys.iter().any(|k| key.matches(k)))
                {
                    return Err(Error::refusal(format!(
                        "Missing foreign key on {}.{} to {}. Review `rush db diff add_foreign_keys`.",
                        key.table,
                        key.columns.join(", "),
                        key.parent
                    )));
                }
            }
        } else {
            self.warn_missing_foreign_keys(catalog, backend);
        }
        Ok(())
    }

    /// The foreign keys this repo creates and checks: one for each `belongs_to`, none when
    /// [`RepoBuilder::foreign_keys`] turned them off.
    pub(crate) fn declared_foreign_keys(&self) -> Vec<crate::foreign_keys::ForeignKey> {
        if self.foreign_keys {
            crate::foreign_keys::declared(&self.db)
        } else {
            Vec::new()
        }
    }

    /// Warn, once for each key, about a `belongs_to` whose table has no `FOREIGN KEY` for it.
    /// A table that `sync_schema` created before the constraints existed keeps none until a
    /// migration adds them. The boot goes on: the app ran like this before.
    fn warn_missing_foreign_keys(&self, catalog: &LiveCatalog, backend: SqlBackend) {
        for key in self.declared_foreign_keys() {
            let Some(live) = catalog.foreign_keys.get(&key.table) else {
                continue;
            };
            if live.iter().any(|l| key.matches(l)) {
                continue;
            }
            let first = self
                .nullability_warned
                .lock()
                .map(|mut seen| {
                    seen.insert((key.table.clone(), format!("fk:{}", key.columns.join(","))))
                })
                .unwrap_or(true);
            if first {
                let how = match backend {
                    SqlBackend::Postgres => "`rush db diff add_foreign_keys` plans the constraint",
                    SqlBackend::Sqlite => {
                        "SQLite cannot add a constraint to a table: `rush db diff add_foreign_keys` writes a migration that rebuilds the table with its keys, and `rush db migrate` applies it"
                    }
                };
                tracing::warn!(
                    table = %key.table,
                    column = %key.columns.join(", "),
                    parent = %key.parent,
                    "the database has no FOREIGN KEY for this belongs_to, so it cannot refuse an orphan row; {how}"
                );
            }
        }
    }

    /// The registered resources that print a user (an `audited` History, an `#[rush(actor)]`
    /// owner column) while the repo does not know the user model: they print the raw user id.
    /// Empty when [`RepoBuilder::actor_model`] or `claims_from` names the model. The boot of the
    /// web app reads it for its warning (once per process, after logging starts). Not public
    /// API.
    #[doc(hidden)]
    pub fn resources_without_actor_model(&self) -> Vec<&'static str> {
        if self.actor_model.is_some() {
            return Vec::new();
        }
        let mut names: Vec<&'static str> = inventory::iter::<Registered>
            .into_iter()
            .filter(|entry| self.registered.contains(&(entry.type_id)()))
            .filter_map(|entry| {
                let schema = (entry.schema)();
                let meta = inventory::iter::<crate::resource::RegisteredMeta>
                    .into_iter()
                    .find(|meta| (meta.schema)().name == schema.name)?;
                (meta.audited || (meta.owner_field)().is_some()).then_some(schema.name)
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// The SQL backend this repo is connected to, sniffed from the driver URL scheme
    /// (the same scheme Toasty picked the driver from). `Err` carries the scheme of
    /// an unsupported backend so callers can name it in diagnostics.
    ///
    /// For an app's own raw SQL: placeholder syntax (`?1` or `$1`) and the uuid
    /// representation depend on it. Prefer [`sql::id_value`](crate::sql::id_value) for
    /// binding an id.
    pub fn sql_backend(&self) -> std::result::Result<SqlBackend, String> {
        let url = self.db.driver().url().to_string();
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        match scheme.as_str() {
            "sqlite" => Ok(SqlBackend::Sqlite),
            "postgres" | "postgresql" => Ok(SqlBackend::Postgres),
            _ => Err(scheme),
        }
    }

    /// Probe the live database catalog: every table that exists, and — for each
    /// **declared** (registered-model) table — its live columns in catalog order.
    ///
    /// This is the shared machinery under the boot-time
    /// [schema self-check](Self::check_schema) and the
    /// [migrations differ](crate::migrations::diff). It reads catalog tables only
    /// (`sqlite_master`/`pragma_table_info` on SQLite, `information_schema` on
    /// PostgreSQL) — valid SQL regardless of schema state, so it can never hit the
    /// driver's panic-on-prepare path the way `SELECT … FROM missing` would.
    pub(crate) async fn live_catalog(&self) -> Result<LiveCatalog> {
        match self.sql_backend() {
            Ok(SqlBackend::Sqlite) => self.live_catalog_sqlite().await,
            Ok(SqlBackend::Postgres) => self.live_catalog_postgres().await,
            Err(scheme) => Err(Error::internal(format!(
                "no catalog probe for the `{scheme}` backend (supported: sqlite, postgres)"
            ))),
        }
    }

    async fn live_catalog_sqlite(&self) -> Result<LiveCatalog> {
        let mut conn = self.connection().await?;
        let rows = toasty::sql::query("SELECT name FROM sqlite_master WHERE type = 'table'")
            .column_types([toasty::stmt::Type::String])
            .exec(&mut conn)
            .await
            .map_err(catalog_err)?;
        let tables: BTreeSet<String> = rows.into_iter().filter_map(first_string).collect();

        let mut columns = BTreeMap::new();
        let mut column_types = BTreeMap::new();
        let mut column_nullable = BTreeMap::new();
        let mut indexes = BTreeMap::new();
        let mut foreign_keys = BTreeMap::new();
        for table in &self.db.schema().db.tables {
            if !tables.contains(&table.name) {
                continue;
            }
            let rows = toasty::sql::query(
                "SELECT name, type, CAST(\"notnull\" AS TEXT) FROM pragma_table_info(?1)",
            )
            .bind(table.name.clone())
            .column_types([
                toasty::stmt::Type::String,
                toasty::stmt::Type::String,
                toasty::stmt::Type::String,
            ])
            .exec(&mut conn)
            .await
            .map_err(catalog_err)?;
            let (cols, types, nullable) = column_rows(rows, |flag| flag == "0");
            columns.insert(table.name.clone(), cols);
            column_types.insert(table.name.clone(), types);
            column_nullable.insert(table.name.clone(), nullable);

            // Secondary indexes: everything but the rowid/`PRIMARY KEY` index —
            // both explicit `CREATE INDEX`es (origin 'c') and autoindexes from
            // inline UNIQUE constraints (origin 'u') enforce, so both count.
            let rows = toasty::sql::query(
                "SELECT name, CAST(\"unique\" AS TEXT) FROM pragma_index_list(?1) \
                 WHERE origin != 'pk'",
            )
            .bind(table.name.clone())
            .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
            .exec(&mut conn)
            .await
            .map_err(catalog_err)?;
            let mut live = Vec::new();
            for row in rows {
                let mut fields = string_columns(row).into_iter();
                let (Some(Some(name)), Some(Some(unique))) = (fields.next(), fields.next()) else {
                    continue;
                };
                let rows =
                    toasty::sql::query("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
                        .bind(name)
                        .column_types([toasty::stmt::Type::String])
                        .exec(&mut conn)
                        .await
                        .map_err(catalog_err)?;
                live.push(LiveIndex {
                    unique: unique != "0",
                    columns: rows.into_iter().filter_map(first_string).collect(),
                });
            }
            indexes.insert(table.name.clone(), live);

            foreign_keys.insert(
                table.name.clone(),
                sqlite_foreign_keys(&mut conn, &table.name).await?,
            );
        }
        Ok(LiveCatalog {
            tables,
            columns,
            column_types,
            column_nullable,
            indexes,
            foreign_keys,
        })
    }

    async fn live_catalog_postgres(&self) -> Result<LiveCatalog> {
        let mut conn = self.connection().await?;
        // `::text` casts throughout: identifier columns are the `name` type (the
        // information_schema ones via the `sql_identifier` domain, PG ≥ 12), which
        // the toasty Postgres driver can't convert — `column_types` declares the
        // *expected* type but doesn't coerce the wire type.
        let rows = toasty::sql::query(
            "SELECT table_name::text FROM information_schema.tables \
             WHERE table_schema = current_schema()",
        )
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .map_err(catalog_err)?;
        let tables: BTreeSet<String> = rows.into_iter().filter_map(first_string).collect();

        let mut columns = BTreeMap::new();
        let mut column_types = BTreeMap::new();
        let mut column_nullable = BTreeMap::new();
        let mut indexes = BTreeMap::new();
        let mut foreign_keys = BTreeMap::new();
        for table in &self.db.schema().db.tables {
            if !tables.contains(&table.name) {
                continue;
            }
            let rows = toasty::sql::query(
                "SELECT column_name::text, data_type::text, is_nullable::text \
                 FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = $1 \
                 ORDER BY ordinal_position",
            )
            .bind(table.name.clone())
            .column_types([
                toasty::stmt::Type::String,
                toasty::stmt::Type::String,
                toasty::stmt::Type::String,
            ])
            .exec(&mut conn)
            .await
            .map_err(catalog_err)?;
            let (cols, types, nullable) = column_rows(rows, |flag| flag == "YES");
            columns.insert(table.name.clone(), cols);
            column_types.insert(table.name.clone(), types);
            column_nullable.insert(table.name.clone(), nullable);

            // Secondary indexes (unique constraints included — they're backed by
            // an entry in pg_index too), one row per indexed column, ordered so
            // consecutive rows of one index group back together below. Only the
            // *key* columns (the first `indnkeyatts` indkey entries) count:
            // `INCLUDE`d payload columns don't participate in uniqueness, and
            // folding them in would make a covering index look like a different
            // (wider) index than the one the model declares. Expression-index
            // entries (indkey 0) match no attnum and drop out naturally.
            let rows = toasty::sql::query(
                "SELECT i.relname::text, CASE WHEN ix.indisunique THEN '1' ELSE '0' END, a.attname::text \
                 FROM pg_index ix \
                 JOIN pg_class t ON t.oid = ix.indrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                     AND n.nspname = current_schema() \
                 JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN pg_attribute a ON a.attrelid = t.oid \
                     AND a.attnum = ANY((ix.indkey::int2[])[0:ix.indnkeyatts - 1]) \
                 WHERE t.relname = $1 AND NOT ix.indisprimary \
                 ORDER BY i.relname, array_position(ix.indkey::int2[], a.attnum)",
            )
            .bind(table.name.clone())
            .column_types([
                toasty::stmt::Type::String,
                toasty::stmt::Type::String,
                toasty::stmt::Type::String,
            ])
            .exec(&mut conn)
            .await
            .map_err(catalog_err)?;
            let mut live: Vec<(String, LiveIndex)> = Vec::new();
            for row in rows {
                let mut fields = string_columns(row).into_iter();
                let (Some(Some(name)), Some(Some(unique)), Some(Some(column))) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    continue;
                };
                match live.last_mut() {
                    Some((last, index)) if *last == name => index.columns.push(column),
                    _ => live.push((
                        name,
                        LiveIndex {
                            unique: unique != "0",
                            columns: vec![column],
                        },
                    )),
                }
            }
            indexes.insert(
                table.name.clone(),
                live.into_iter().map(|(_, index)| index).collect(),
            );

            foreign_keys.insert(
                table.name.clone(),
                postgres_foreign_keys(&mut conn, &table.name).await?,
            );
        }
        Ok(LiveCatalog {
            tables,
            columns,
            column_types,
            column_nullable,
            indexes,
            foreign_keys,
        })
    }

    /// Run `f` in a new transaction with the `#[invariant]` rules switched off. It is
    /// [`TxRepo::without_invariants`](crate::TxRepo::without_invariants) on a transaction of its own: the way for a repair job or a
    /// seed to write a state that an invariant forbids. See ADR 0053.
    pub async fn without_invariants<T, F>(&self, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut crate::TxRepo<'_>) -> Result<T>,
    {
        self.transaction(async |tx| tx.without_invariants(f).await)
            .await
    }

    /// Create a resource from raw params, running its [`Resource::changeset`].
    ///
    /// This is the *trusted* path: it does not stamp an owner. For an actor-owned resource
    /// (`#[rush(actor)]`), create through [`as_actor`](Self::as_actor) (which stamps the owner)
    /// — calling this without the owner set is a clear error rather than an opaque NOT NULL
    /// failure.
    pub async fn create<R: Resource>(&self, params: &BTreeMap<String, String>) -> Result<R> {
        self.ensure_registered::<R>()?;
        let changes = R::changeset(params)
            .into_raw()
            .finish_create::<R>()
            .apply()?;
        require_owner_present::<R>(&changes)?;
        autocommit_create::<R>(self, &changes).await
    }

    /// Create a resource from a pre-built changeset. Any `#[rush(private)]` field that was
    /// mass-assigned (cast from params) is dropped first — set private fields with
    /// [`Changeset::put`] instead. For an actor-owned resource, set the owner column here with
    /// [`Changeset::put`] (or use [`as_actor`](Self::as_actor) to stamp it from the actor).
    pub async fn create_with<R: Resource>(&self, changeset: Changeset<R>) -> Result<R> {
        self.ensure_registered::<R>()?;
        let changes = changeset.into_raw().finish_create::<R>().apply()?;
        require_owner_present::<R>(&changes)?;
        autocommit_create::<R>(self, &changes).await
    }

    /// Fetch a resource by primary key, or `None`.
    pub async fn fetch<R: Resource>(&self, id: R::Id) -> Result<Option<R>> {
        self.ensure_registered::<R>()?;
        let mut conn = self.connection().await?;
        crate::diagnostics::record::<R>("fetch", &[]);
        R::rush_get(&mut conn, id).await
    }

    /// Fetch a resource by primary key or fail with [`Error::NotFound`]. The error
    /// names the resource (from its schema), which makes a stray 404 far easier to diagnose.
    pub async fn fetch_or_404<R: Resource>(&self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// List every resource of this type. For filters/ordering/pagination, use
    /// [`query`](Self::query).
    pub async fn list<R: Resource>(&self) -> Result<Vec<R>> {
        self.ensure_registered::<R>()?;
        let mut conn = self.connection().await?;
        R::rush_list(&mut conn).await
    }

    /// Start a scoped [`Query`] over this resource — the middle
    /// ground between [`list`](Self::list) (everything) and [`find_by`](Self::find_by)
    /// (one unique column):
    ///
    /// ```no_run
    /// # use onrush_orm::prelude::*;
    /// # use onrush_orm::SortDir;
    /// # #[derive(toasty::Model, onrush_orm::Resource)]
    /// # struct Post { #[key] #[auto] id: Uuid, #[rush(required)] title: String, published: bool }
    /// # async fn demo(repo: &Repo) -> onrush_core::Result<()> {
    /// let page: Vec<Post> = repo
    ///     .query::<Post>()
    ///     .filter(Post::PUBLISHED.eq(true))
    ///     .order_by(Post::ID, SortDir::Desc)
    ///     .limit(20)
    ///     .all()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Filters use the typed field handles the derive generates, so a typo'd column or
    /// a type-mismatched op is a **compile** error. See the
    /// [`query` module](crate::query) for exactly which operations are supported (and
    /// the few that aren't).
    pub fn query<R: Resource>(&self) -> Query<'_, R> {
        Query::new(self)
    }

    /// Find one record by a **unique** field: `repo.find_by(User::EMAIL, &email)`. The handle
    /// names the model and the column, and the value must convert into the column type
    /// (`impl Into<T>`; the inner type for an `Option` column). So a handle of another model, or an
    /// integer for a text column, is a compile error. A nullable column never matches `NULL`.
    ///
    /// The lookup is restricted to `#[unique]` columns, so it returns at most one row. A column
    /// that is not unique is an internal error (a programmer mistake, not client input): it
    /// compiles, then fails when it runs. The text names the unique columns and the `query` that
    /// works. For general filtering use [`query`](Self::query). For a column name known only at run time,
    /// use [`find_by_column`](Self::find_by_column).
    pub async fn find_by<R: Resource, T: FindKey, W>(
        &self,
        field: FieldRef<R, T, W>,
        value: impl Into<T::Key>,
    ) -> Result<Option<R>> {
        self.find_by_column::<R>(field.name(), &T::find_key_text(value.into()))
            .await
    }

    /// [`find_by`](Self::find_by) with a column name known only at run time
    /// (`U::IDENTITY_FIELD` in generic code), and the value as text. The text is parsed as the
    /// column type: text that cannot be that type (`"x"` for an integer or a uuid column) matches
    /// nothing. Prefer the typed `find_by` in app code.
    pub async fn find_by_column<R: Resource>(&self, field: &str, value: &str) -> Result<Option<R>> {
        self.ensure_registered::<R>()?;
        let mut conn = self.connection().await?;
        R::rush_find_unique(&mut conn, field, value).await
    }

    /// Update only if the stored `#[rush(lock_version)]` still equals `version`.
    /// A stale edit returns a 409 and leaves the row unchanged. Use
    /// [`update_with`](Self::update_with) for an unconditional server-side write.
    pub async fn update_with_version<R: Resource>(
        &self,
        id: R::Id,
        version: i64,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.transaction(async |tx| tx.update_with_version(id, version, changeset).await)
            .await
    }

    /// Update a resource by primary key from raw params.
    ///
    /// **Partial updates are first-class** (Ecto-like update semantics): the write
    /// touches only the fields present in `params`, and a `required` field that is
    /// entirely absent keeps its current database value instead of failing "can't be
    /// blank" — so a PATCH-style body sending just `{title}` succeeds on a model
    /// whose `body` is also required. A field *explicitly submitted blank* still
    /// fails validation (an update can't blank out a required column), and every
    /// other declared validation applies to the fields that did arrive.
    /// A resource with `#[rush(lock_version)]` requires the original version in
    /// `params`. An absent or invalid version returns 422 and a stale one returns 409.
    ///
    /// The relaxation applies only to requiredness declared through
    /// `#[rush(required)]`/[`validate_required`](crate::Changeset::validate_required).
    /// A presence rule hand-written in a changeset that you build yourself via
    /// [`add_error`](crate::Changeset::add_error)/[`validate_with`](crate::Changeset::validate_with)
    /// is a custom message the framework can't interpret, so it stays strict on
    /// updates too.
    pub async fn update<R: Resource>(
        &self,
        id: R::Id,
        params: &BTreeMap<String, String>,
    ) -> Result<R> {
        if let Some(version) = crate::repo::submitted_version::<R>(params)? {
            return self
                .update_with_version(id, version, R::changeset(params))
                .await;
        }
        self.ensure_registered::<R>()?;
        if R::RUSH_VALIDATE.is_some() || R::RUSH_AUDITED || crate::invariant::guarded::<R>() {
            // The hook reads the stored row, so the read and the write are one
            // transaction (the row locked on PostgreSQL, the write lock held on SQLite).
            // An audited resource reads it for the before values, and its audit row joins
            // the transaction.
            return self
                .transaction(async |tx| tx.update::<R>(id, params).await)
                .await;
        }
        let (mut conn, _permit) = self.write_connection().await?;
        let changes = R::changeset(params)
            .into_raw()
            .finish_update::<R>(None)
            .apply()?;
        crate::write::update::<R>(
            &mut conn,
            Outbox::now(&self.changes),
            id,
            &changes,
            None,
            false,
        )
        .await
        .map_err(conflict_to_validation::<R>)
    }

    /// Update a resource by primary key from a pre-built changeset. Mass-assigned
    /// `#[rush(private)]` fields are dropped first — set private fields with
    /// [`Changeset::put`]. Applies the same partial-update semantics as
    /// [`update`](Self::update): a `required` error on a field with no incoming
    /// change is dropped (the current value is kept).
    pub async fn update_with<R: Resource>(&self, id: R::Id, changeset: Changeset<R>) -> Result<R> {
        self.ensure_registered::<R>()?;
        if R::RUSH_VALIDATE.is_some() || R::RUSH_AUDITED || crate::invariant::guarded::<R>() {
            // See `update`: read + write in one transaction.
            return self
                .transaction(async |tx| tx.update_with::<R>(id, changeset).await)
                .await;
        }
        let (mut conn, _permit) = self.write_connection().await?;
        let changes = changeset.into_raw().finish_update::<R>(None).apply()?;
        crate::write::update::<R>(
            &mut conn,
            Outbox::now(&self.changes),
            id,
            &changes,
            None,
            false,
        )
        .await
        .map_err(conflict_to_validation::<R>)
    }

    /// Destroy a resource by primary key; `true` if a row was removed.
    pub async fn destroy<R: Resource>(&self, id: R::Id) -> Result<bool> {
        self.ensure_registered::<R>()?;
        if R::RUSH_AUDITED || crate::audit::any_audited() || crate::invariant::guarded::<R>() {
            // The audit rows (this row's, and those of audited children that a delete takes
            // with it) commit with the write (ADR 0033).
            return self.transaction(async |tx| tx.destroy::<R>(id).await).await;
        }
        let (mut conn, _permit) = self.write_connection().await?;
        crate::write::delete::<R>(&mut conn, Outbox::now(&self.changes), id).await
    }

    /// **Hard**-delete a resource by primary key — a real `DELETE` even for a
    /// `#[rush(soft_delete)]` resource (where [`destroy`](Self::destroy) only hides the
    /// row). `true` if a row was removed. For a resource without a soft-delete column
    /// this is identical to `destroy`.
    pub async fn purge<R: Resource>(&self, id: R::Id) -> Result<bool> {
        self.ensure_registered::<R>()?;
        if R::RUSH_AUDITED || crate::audit::any_audited() || crate::invariant::guarded::<R>() {
            // The audit rows (this row's, and those of audited children that a delete takes
            // with it) commit with the write (ADR 0033).
            return self.transaction(async |tx| tx.purge::<R>(id).await).await;
        }
        let (mut conn, _permit) = self.write_connection().await?;
        crate::write::purge::<R>(&mut conn, Outbox::now(&self.changes), id).await
    }

    /// Restore a soft-deleted resource by primary key — clears its `#[rush(soft_delete)]`
    /// marker so it is visible again. `true` if a hidden row was restored (a missing or
    /// already-live row is `Ok(false)`). Errors for a resource without a soft-delete column.
    pub async fn restore<R: Resource>(&self, id: R::Id) -> Result<bool> {
        self.ensure_registered::<R>()?;
        if R::RUSH_AUDITED || crate::invariant::guarded::<R>() {
            return self.transaction(async |tx| tx.restore::<R>(id).await).await;
        }
        let (mut conn, _permit) = self.write_connection().await?;
        crate::write::restore::<R>(&mut conn, Outbox::now(&self.changes), id).await
    }

    /// [`destroy`](Self::destroy) for a write that `actor` makes (see [`restore_as`](Self::restore_as)).
    pub(crate) async fn destroy_as<R: Resource>(&self, actor: Actor, id: R::Id) -> Result<bool> {
        if R::RUSH_AUDITED || crate::audit::any_audited() || crate::invariant::guarded::<R>() {
            self.ensure_registered::<R>()?;
            return self
                .transaction_as(actor, async |tx| tx.destroy::<R>(id).await)
                .await;
        }
        self.destroy::<R>(id).await
    }

    /// [`restore`](Self::restore) for a write that `actor` makes: an audited resource names it.
    pub(crate) async fn restore_as<R: Resource>(&self, actor: Actor, id: R::Id) -> Result<bool> {
        if R::RUSH_AUDITED {
            self.ensure_registered::<R>()?;
            return self
                .transaction_as(actor, async |tx| tx.restore::<R>(id).await)
                .await;
        }
        self.restore::<R>(id).await
    }

    /// [`purge`](Self::purge) for a write that `actor` makes (see [`restore_as`](Self::restore_as)).
    pub(crate) async fn purge_as<R: Resource>(&self, actor: Actor, id: R::Id) -> Result<bool> {
        if R::RUSH_AUDITED || crate::audit::any_audited() || crate::invariant::guarded::<R>() {
            self.ensure_registered::<R>()?;
            return self
                .transaction_as(actor, async |tx| tx.purge::<R>(id).await)
                .await;
        }
        self.purge::<R>(id).await
    }

    /// Count every resource of this type. To count a filtered subset, use
    /// [`query`](Self::query) + [`count`](crate::query::Query::count).
    pub async fn count<R: Resource>(&self) -> Result<u64> {
        self.ensure_registered::<R>()?;
        let mut conn = self.connection().await?;
        R::rush_count(&mut conn).await
    }

    /// Scope this repo to an [`Actor`], returning a handle whose operations enforce each
    /// resource's authorization in the **data layer** — so the rule holds for every caller
    /// (controllers, live views, jobs), not just the HTTP edge.
    ///
    /// Authorization is opt-in and **fail-closed**: the plain `Repo` runs unchecked (the
    /// trusted path), while `as_actor` denies any resource that hasn't declared an
    /// `#[rush(actor)]` owner (or a `#[policy]`). The one exception is
    /// [`Actor::System`], the trusted internal caller, which bypasses every policy and owner
    /// check and behaves exactly like the plain repo. Like the plain repo, it still meets every
    /// `#[invariant]` (ADR 0053).
    ///
    /// For an actor-aware resource it also (a) stamps the owner column from the actor on
    /// `create`, and (b) filters `list`/`fetch` to the actor's own rows.
    pub fn as_actor(&self, actor: Actor) -> ActorRepo<'_> {
        ActorRepo {
            repo: self,
            actor,
            under: None,
        }
    }

    /// Rebuild a signed-in workspace scope from a user id and workspace id at job execution.
    /// Loads current claims and applies the workspace read policy before returning a handle.
    /// Pass ids from trusted job data and call this again on every retry.
    pub async fn workspace_for<W: Resource>(
        &self,
        user: impl Into<AnyId>,
        id: W::Id,
    ) -> Result<ActorRepo<'_>> {
        if !W::RUSH_WORKSPACE {
            return Err(Error::internal(
                "workspace_for requires a #[rush(workspace)] resource",
            ));
        }
        let actor = self.resolve_actor(Actor::user(user.into())).await?;
        self.as_actor(actor).under::<W>(id).await
    }

    /// [`as_actor`](Self::as_actor), already narrowed to `under` (the guard of a handle from
    /// [`ActorRepo::under`]), for engine code that holds the guard but not the handle.
    pub(crate) fn as_actor_under(&self, actor: Actor, under: Option<ParentGuard>) -> ActorRepo<'_> {
        ActorRepo {
            repo: self,
            actor,
            under,
        }
    }

    /// Fail with a named, actionable error when `R` wasn't registered on this repo's
    /// builder — the alternative is Toasty panicking with `invalid model ID` inside a
    /// connection task, which surfaces as a bare 500 with no mention of `register`.
    pub(crate) fn ensure_registered<R: Resource>(&self) -> Result<()> {
        ensure_registered_in::<R>(&self.registered)
    }

    /// Install a [`ChangeSink`]: from now on this repo (and every clone of it, including ones
    /// made earlier) hands each committed [change notice](crate::changes) to `sink`. The app
    /// installs its pub/sub sink at boot (`Onrush::new`); `onrush-test`'s `ChangeLog` installs
    /// a recorder. Does nothing visible when notices are switched off with
    /// [`RepoBuilder::change_notices`].
    pub fn add_change_sink(&self, sink: Arc<dyn ChangeSink>) {
        self.changes.add(sink);
    }

    /// [`add_change_sink`](Self::add_change_sink), but a no-op when a sink with the same
    /// `key` is already installed on this repo (or a clone): how the web edge installs one
    /// pub/sub sink per hub, however many `AppState`s are built over the same repo and hub.
    #[doc(hidden)]
    pub fn add_change_sink_keyed(&self, key: usize, sink: Arc<dyn ChangeSink>) {
        self.changes.add_keyed(Some(key), sink);
    }

    /// The clock that every write through this repo (and its clones) stamps by: the managed
    /// timestamp columns, the soft delete marker and the audit rows. The system clock, unless
    /// the app booted with a test clock. See [`onrush_core::clock`].
    pub fn clock(&self) -> onrush_core::Clock {
        self.changes.clock()
    }

    /// Now, as Unix seconds, by the [clock](Self::clock) of this repo.
    pub fn now(&self) -> i64 {
        self.clock().now_secs()
    }

    /// Make `clock` the clock of this repo and all its clones. `Onrush::new` calls it with the
    /// clock of the `Config`, so an app seldom needs it. A repo that tests use with no app can
    /// call it with `Clock::for_test()`.
    pub fn use_clock(&self, clock: onrush_core::Clock) {
        self.changes.set_clock(clock);
    }

    /// The time zone of the app, for code that has a repo and no app state, such as a job.
    /// UTC until the app boots: `AppState::new` sets it from `Config::time_zone`.
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.changes.time_zone()
    }

    /// Make `zone` the time zone of this repo and all its clones. `AppState::new` calls it
    /// with the zone of the `Config`.
    pub fn use_time_zone(&self, zone: onrush_core::time::TimeZone) {
        self.changes.set_time_zone(zone);
    }

    /// Publish a change notice **now**, for a write the ORM did not make itself (raw Toasty,
    /// raw SQL, another process's table). The timing is the point of the name: nothing is
    /// buffered or deferred, so call it only after the write has committed. Inside a
    /// transaction use [`TxRepo::notify_changed`](crate::TxRepo::notify_changed) instead, which
    /// holds the notice until the outermost commit succeeds. `ids` may be empty for
    /// [`ChangeKind::Bulk`]; the notice lists no columns.
    pub fn notify_changed_now<R: Resource>(
        &self,
        kind: ChangeKind,
        ids: impl IntoIterator<Item = R::Id>,
    ) -> Result<()> {
        self.ensure_registered::<R>()?;
        crate::write::manual::<R>(Outbox::now(&self.changes), kind, ids);
        Ok(())
    }

    /// Wait for the SQLite write gate, and hold it until the returned permit drops.
    ///
    /// SQLite has one writer, and the driver waits for a held lock by blocking its thread.
    /// With the lock holder needing a runtime thread to finish, enough queued writers would
    /// stall every worker until the busy timeout. So every write that does not run inside
    /// [`transaction`](Self::transaction) queues here first, without blocking a thread: the
    /// autocommit verbs of the repo, the bulk writes of the query builder and the job
    /// queue. Hold the permit for the statement. Take it before you check out a connection.
    ///
    /// The permit is empty on PostgreSQL (nothing to wait for) and on `sqlite::memory:` (one
    /// connection, so a second writer waits for the pool, not for a lock). The wait is
    /// bounded by [`RepoBuilder::write_wait`]: past it the call fails with a `503`. Do not
    /// ask for a permit while you hold one on the same repo (an open `transaction` holds it).
    ///
    /// Call it before your own raw write (`toasty::sql::statement(..)`) on a SQLite file.
    pub async fn write_permit(&self) -> Result<WritePermit> {
        if self.db.driver().url() == "sqlite::memory:" {
            return Ok(WritePermit(None));
        }
        self.gate_permit().await
    }

    /// The write gate, for any SQLite database (a transaction queues on it in memory too).
    pub(crate) async fn gate_permit(&self) -> Result<WritePermit> {
        if self.sql_backend() != Ok(SqlBackend::Sqlite) {
            return Ok(WritePermit(None));
        }
        match tokio::time::timeout(
            self.write_wait,
            Arc::clone(&self.write_gate).acquire_owned(),
        )
        .await
        {
            Ok(permit) => {
                Ok(WritePermit(Some(permit.map_err(|_| {
                    Error::internal("transaction gate closed")
                })?)))
            }
            Err(_) => {
                tracing::warn!(
                    waited = ?self.write_wait,
                    "SQLite write timed out waiting for the write lock \
                     (a write nested inside a Repo::transaction? use the TxRepo)"
                );
                Err(Error::ServiceUnavailable(
                    "the database is busy; retry shortly".into(),
                ))
            }
        }
    }

    /// A pooled connection for an autocommit write: the write gate first (see
    /// [`write_permit`](Self::write_permit)), then the connection. Keep both for the statement.
    pub(crate) async fn write_connection(&self) -> Result<(toasty::db::Connection, WritePermit)> {
        let permit = self.write_permit().await?;
        Ok((self.connection().await?, permit))
    }

    pub(crate) async fn connection(&self) -> Result<toasty::db::Connection> {
        self.db.connection().await.map_err(|e| {
            // Only a one-connection in-memory pool turns the "outer repo inside
            // `repo.transaction`" mistake into a pool timeout; with a larger pool the extra
            // connection is a separate, empty in-memory database instead.
            let single_in_memory = self.db.driver().url() == "sqlite::memory:"
                && self.db.pool().status().max_size == 1;
            let err = map_toasty_err(e);
            match err {
                Error::ServiceUnavailable(msg) if single_in_memory => {
                    Error::ServiceUnavailable(format!(
                        "{msg} (this in-memory SQLite pool has `max_size` 1: a likely \
                     cause is using the outer repo inside `repo.transaction`; use the \
                     `TxRepo` instead)"
                    ))
                }
                Error::Internal(inner) => {
                    Error::Internal(inner.context("could not acquire connection"))
                }
                other => other,
            }
        })
    }
}

/// The SQL backends rush knows how to probe and migrate. Sniffed from the database
/// URL scheme (see [`Repo::sql_backend`]) — the same way Toasty picks its driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub enum SqlBackend {
    /// `sqlite:` URLs — the dev default.
    Sqlite,
    /// `postgres:` / `postgresql:` URLs (requires the `postgres` feature to connect).
    Postgres,
}

/// A snapshot of the live database catalog, produced by [`Repo::live_catalog`].
pub(crate) struct LiveCatalog {
    /// Every table that exists in the live database (including ones no model
    /// declares, e.g. `schema_migrations` or `sqlite_sequence`).
    pub(crate) tables: BTreeSet<String>,
    /// Live columns, in catalog order, for each **declared** table that exists.
    /// A declared table that's missing from the database has no entry here.
    pub(crate) columns: BTreeMap<String, Vec<String>>,
    /// The declared type of each live column of each declared table, lowercased and
    /// keyed by column name (`pragma_table_info.type` on SQLite,
    /// `information_schema.columns.data_type` on PostgreSQL).
    pub(crate) column_types: BTreeMap<String, BTreeMap<String, String>>,
    /// Whether each live column of each declared table allows NULL
    /// (`pragma_table_info.notnull` on SQLite, `information_schema.columns.is_nullable`
    /// on PostgreSQL), keyed by column name.
    pub(crate) column_nullable: BTreeMap<String, BTreeMap<String, bool>>,
    /// Live secondary indexes for each **declared** table that exists (primary-key
    /// indexes are excluded — the column checks already cover the key columns).
    pub(crate) indexes: BTreeMap<String, Vec<LiveIndex>>,
    /// Live foreign keys for each **declared** table that exists
    /// (`pragma_foreign_key_list` on SQLite, `pg_constraint` on PostgreSQL).
    pub(crate) foreign_keys: BTreeMap<String, Vec<crate::foreign_keys::LiveForeignKey>>,
}

/// One live secondary index, as probed from the database catalog.
pub(crate) struct LiveIndex {
    /// When `true`, the index enforces uniqueness.
    pub(crate) unique: bool,
    /// The indexed columns, in index order.
    pub(crate) columns: Vec<String>,
}

/// Whether one of the `live` indexes covers a declared one: the same column *set*
/// and at least as strict — a live unique index satisfies a declared non-unique
/// one, never the reverse. Compared by columns rather than name, so a hand-named
/// live index still counts; compared as a set rather than a sequence because
/// uniqueness over a column set is order-independent, and a same-set index in a
/// different column order was almost certainly created deliberately — this check
/// exists to catch schema drift, not to tune query plans, and flagging such an
/// index would abort a healthy deployment at boot.
pub(crate) fn index_satisfied(
    live: Option<&Vec<LiveIndex>>,
    declared_columns: &[String],
    declared_unique: bool,
) -> bool {
    let same_columns = |l: &LiveIndex| {
        l.columns.len() == declared_columns.len()
            && declared_columns.iter().all(|c| l.columns.contains(c))
    };
    live.is_some_and(|live| {
        live.iter()
            .any(|l| same_columns(l) && (l.unique || !declared_unique))
    })
}

/// The column names `index` covers, in index order, resolved against its table.
pub(crate) fn index_column_names(table: &db::Table, index: &db::Index) -> Vec<String> {
    index
        .columns
        .iter()
        .map(|ic| table.columns[ic.column.index].name.clone())
        .collect()
}

/// The error for a `DATABASE_URL` whose driver this build lacks: Toasty's bare "feature not
/// enabled" does not say which feature, or where to switch it on.
fn missing_driver(database_url: &str, toasty_message: &str) -> Error {
    let scheme = database_url
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(scheme.as_str(), "postgres" | "postgresql") {
        Error::refusal(format!(
            "DATABASE_URL is a `{scheme}://` URL, but this build has no PostgreSQL driver \
             (Toasty says: {toasty_message}). In an app, enable the `postgres` feature of onrush: \
             `onrush = {{ git = \"https://github.com/onrush-rs/onrush\", features = [\"postgres\"] }}`. \
             A scaffolded app has a `postgres` feature of its own: `cargo run --features postgres`, \
             or `rush db diff --features postgres`. Or use a `sqlite:` URL."
        ))
    } else {
        Error::refusal(format!(
            "could not connect to database: {toasty_message}. The driver for this \
             DATABASE_URL is not built into this binary."
        ))
    }
}

fn catalog_err(e: toasty::Error) -> Error {
    Error::internal(format!("could not read the database catalog: {e}"))
}

/// Where a schema verification was triggered from — the missing-table remediation
/// differs (telling someone whose `sync_schema` just ran to "call sync_schema" would
/// be circular).
#[derive(Clone, Copy)]
enum SchemaCheck {
    /// `check_schema()` called directly (no sync attempted by this code path).
    Standalone,
    /// Verification ran as the back half of `sync_schema()`.
    AfterSync,
}

fn missing_table_error(table: &str, context: SchemaCheck, has_ledger: bool) -> Error {
    match context {
        // The database has a migrations ledger: the app uses migrations, so the table comes
        // from a migration file. Name the commands, not the library call.
        SchemaCheck::Standalone if has_ledger => Error::refusal(format!(
            "table `{table}` is missing, and this database is managed by migrations. Write \
             the migration with `rush db diff add_{table}`, review the file, then apply it \
             with `rush db migrate`. (`rush db diff` refuses while migrations are pending: \
             run `rush db migrate` first.) A test database applies the migration files on \
             its own."
        )),
        SchemaCheck::Standalone => Error::refusal(format!(
            "table `{table}` is missing — call `repo.sync_schema()` after connecting (it \
             creates the tables for registered models), or, if the app uses migrations, \
             run `onrush::orm::migrations::migrate` in `build_app` (a new app adopts them \
             with `rush db baseline`)"
        )),
        SchemaCheck::AfterSync => Error::refusal(format!(
            "table `{table}` is missing even after `sync_schema()` — `sync_schema` \
             creates tables that don't exist yet, but creating `{table}` didn't succeed \
             (the log above names the statement that failed). To add `{table}` while \
             keeping your data, generate and run a migration: `rush db diff add_{table}` \
             then `rush db migrate`. In development you can instead delete the dev \
             database file and restart to rebuild the whole schema from the models."
        )),
    }
}

/// The foreign keys of one SQLite table, one row per column pair: `id` groups the pairs of one
/// key, `seq` orders them. The referenced column is NULL when the key names none (it then
/// points at the primary key of the parent). Needs no registered model.
pub(crate) async fn sqlite_foreign_keys(
    conn: &mut toasty::db::Connection,
    table: &str,
) -> Result<Vec<crate::foreign_keys::LiveForeignKey>> {
    let rows = toasty::sql::query(
        "SELECT CAST(id AS TEXT), \"table\", \"from\", \"to\", on_delete \
         FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
    )
    .bind(table.to_string())
    .column_types([
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
    ])
    .exec(conn)
    .await
    .map_err(catalog_err)?;
    let mut live: Vec<(String, crate::foreign_keys::LiveForeignKey)> = Vec::new();
    for row in rows {
        let mut fields = string_columns(row).into_iter();
        let (Some(Some(id)), Some(Some(parent)), Some(Some(from))) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let to = fields.next().flatten();
        let on_delete = fields.next().flatten().map(|a| a.to_ascii_uppercase());
        match live.last_mut() {
            Some((last, key)) if *last == id => {
                key.columns.push(from);
                key.parent_columns.extend(to);
            }
            _ => live.push((
                id,
                crate::foreign_keys::LiveForeignKey {
                    name: None,
                    columns: vec![from],
                    parent,
                    parent_columns: to.into_iter().collect(),
                    on_delete,
                },
            )),
        }
    }
    Ok(live.into_iter().map(|(_, key)| key).collect())
}

/// The foreign keys of one PostgreSQL table, one row per column pair in key order. `NOT VALID`
/// keys count: they already guard every new write. Needs no registered model.
pub(crate) async fn postgres_foreign_keys(
    conn: &mut toasty::db::Connection,
    table: &str,
) -> Result<Vec<crate::foreign_keys::LiveForeignKey>> {
    let rows = toasty::sql::query(
        "SELECT c.oid::text, p.relname::text, a.attname::text, pa.attname::text, \
                c.conname::text, c.confdeltype::text \
         FROM pg_constraint c \
         JOIN pg_class t ON t.oid = c.conrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace AND n.nspname = current_schema() \
         JOIN pg_class p ON p.oid = c.confrelid \
         CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(src, dst, ord) \
         JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.src \
         JOIN pg_attribute pa ON pa.attrelid = c.confrelid AND pa.attnum = k.dst \
         WHERE c.contype = 'f' AND t.relname = $1 \
         ORDER BY c.oid, k.ord",
    )
    .bind(table.to_string())
    .column_types([
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
        toasty::stmt::Type::String,
    ])
    .exec(conn)
    .await
    .map_err(catalog_err)?;
    let mut live: Vec<(String, crate::foreign_keys::LiveForeignKey)> = Vec::new();
    for row in rows {
        let mut fields = string_columns(row).into_iter();
        let (Some(Some(id)), Some(Some(parent)), Some(Some(from)), Some(Some(to))) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let name = fields.next().flatten();
        let on_delete = fields
            .next()
            .flatten()
            .and_then(|code| match code.as_str() {
                "a" => Some("NO ACTION"),
                "r" => Some("RESTRICT"),
                "c" => Some("CASCADE"),
                "n" => Some("SET NULL"),
                "d" => Some("SET DEFAULT"),
                _ => None,
            });
        match live.last_mut() {
            Some((last, key)) if *last == id => {
                key.columns.push(from);
                key.parent_columns.push(to);
            }
            _ => live.push((
                id,
                crate::foreign_keys::LiveForeignKey {
                    name,
                    columns: vec![from],
                    parent,
                    parent_columns: vec![to],
                    on_delete: on_delete.map(str::to_string),
                },
            )),
        }
    }
    Ok(live.into_iter().map(|(_, key)| key).collect())
}

/// Whether each column of `table` allows NULL, by column name, for the connected backend.
/// Empty when the table does not exist. Needs no registered model.
pub(crate) async fn live_nullability(repo: &Repo, table: &str) -> Result<BTreeMap<String, bool>> {
    let mut conn = repo.connection().await?;
    let (sql, allows_null): (&str, fn(&str) -> bool) = match repo.sql_backend() {
        Ok(SqlBackend::Postgres) => (
            "SELECT column_name::text, is_nullable::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1",
            |flag| flag == "YES",
        ),
        _ => (
            "SELECT name, CAST(\"notnull\" AS TEXT) FROM pragma_table_info(?1)",
            |flag| flag == "0",
        ),
    };
    let rows = toasty::sql::query(sql)
        .bind(table.to_string())
        .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .map_err(catalog_err)?;
    let mut out = BTreeMap::new();
    for row in rows {
        let mut fields = string_columns(row).into_iter();
        if let (Some(Some(name)), Some(Some(flag))) = (fields.next(), fields.next()) {
            out.insert(name, allows_null(&flag));
        }
    }
    Ok(out)
}

/// The foreign keys of `table` in the connected database. Needs no registered model.
pub(crate) async fn live_foreign_keys(
    repo: &Repo,
    table: &str,
) -> Result<Vec<crate::foreign_keys::LiveForeignKey>> {
    let mut conn = repo.connection().await?;
    match repo.sql_backend() {
        Ok(SqlBackend::Postgres) => postgres_foreign_keys(&mut conn, table).await,
        _ => sqlite_foreign_keys(&mut conn, table).await,
    }
}

/// Split `(name, type, nullability flag)` catalog rows into the ordered column names, a name →
/// lowercased declared type map, and a name → "allows NULL" map (`is_null` decodes the
/// backend's flag text).
fn column_rows(
    rows: Vec<toasty::stmt::Value>,
    is_null: impl Fn(&str) -> bool,
) -> (
    Vec<String>,
    BTreeMap<String, String>,
    BTreeMap<String, bool>,
) {
    let mut names = Vec::new();
    let mut types = BTreeMap::new();
    let mut nullable = BTreeMap::new();
    for row in rows {
        let mut fields = string_columns(row).into_iter();
        let Some(Some(name)) = fields.next() else {
            continue;
        };
        if let Some(Some(ty)) = fields.next() {
            types.insert(name.clone(), ty.to_ascii_lowercase());
        }
        if let Some(Some(flag)) = fields.next() {
            nullable.insert(name.clone(), is_null(&flag));
        }
        names.push(name);
    }
    (names, types, nullable)
}

/// The storage classes the boot check tells apart: an integer, bytes (`BLOB`/`bytea`), a
/// native `uuid`, and (for a `Uuid` model column only) text. Anything else is not compared.
/// Native `uuid` and `bytea` are different classes: a driver panics reading one as the
/// other, and a raw bind of one against the other is a database error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeClass {
    Integer,
    Blob,
    Uuid,
    Text,
}

impl TypeClass {
    fn of_declared(ty: &db::Type, uuid_field: bool) -> Option<Self> {
        match ty {
            db::Type::Integer(_) | db::Type::UnsignedInteger(_) => Some(Self::Integer),
            db::Type::Blob | db::Type::Binary(_) => Some(Self::Blob),
            db::Type::Uuid => Some(Self::Uuid),
            // Text is only compared for a `Uuid` model field (`#[column(type = text)]`);
            // a plain `String` column is not this check's business.
            db::Type::Text | db::Type::VarChar(_) if uuid_field => Some(Self::Text),
            _ => None,
        }
    }

    /// Classify a live (lowercased) catalog type; the lists are exact names, so
    /// `interval` and friends never read as integers.
    fn of_live(ty: &str) -> Option<Self> {
        match ty {
            "integer" | "int" | "bigint" | "smallint" | "tinyint" | "mediumint" | "int2"
            | "int4" | "int8" | "unsigned big int" => Some(Self::Integer),
            "blob" | "bytea" => Some(Self::Blob),
            "uuid" => Some(Self::Uuid),
            "text" | "character varying" | "character" | "varchar" | "char" | "bpchar" => {
                Some(Self::Text)
            }
            _ if ty.starts_with("varchar(") || ty.starts_with("char(") => Some(Self::Text),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Integer => "an integer",
            Self::Blob => "a BLOB/bytea",
            Self::Uuid => "a native uuid",
            Self::Text => "text",
        }
    }
}

/// A named error when the model's column is a `Blob`/`Uuid` and the live one an integer
/// (or the reverse), which no read can survive: toasty-driver-sqlite `todo!()`s decoding an
/// integer as bytes. `None` when the types agree or are not in the compared classes.
fn column_type_drift(
    table: &str,
    column: &db::Column,
    live_ty: &str,
    uuid_field: bool,
    sqlite: bool,
) -> Option<Error> {
    let declared = TypeClass::of_declared(&column.storage_ty, uuid_field)?;
    let live = TypeClass::of_live(live_ty)?;
    // Live text is only a finding under a `Uuid` model column (a Blob uuid over text
    // matches nothing); a `Vec<u8>` or integer column over text is not this check's.
    if live == TypeClass::Text && !uuid_field {
        return None;
    }
    if declared == live {
        return None;
    }
    // An integer key or foreign key under a uuid model column is the one case with a tool:
    // the file predates the move to uuid ids, and the offline migrator (SQLite only) converts it
    // (U3). The hint goes before the generic advice, which would drop the table's rows.
    let migrate_hint = if sqlite && uuid_field && live == TypeClass::Integer {
        " If this column is a key or foreign key, the database predates the move to uuid ids: \
         migrate it with `onrush::orm::migrate_ids::to_uuid` (guide: \"Moving an existing SQLite \
         app to uuid\", docs/src/migrations.md) rather than recreating the table, which drops its \
         rows. An app that reads rows before `startup()` should call `repo.check_schema()` right \
         after `connect` to get this error instead of a driver panic. Otherwise:"
    } else {
        ""
    };
    Some(Error::refusal(format!(
        "column `{table}.{name}` is declared as {declared_name} ({storage:?}) by the model but \
         is {live_name} (`{live_ty}`) in the database — the model's type or storage changed (typically \
         `id: i64` to `id: Uuid`, or the reverse, or a foreign key to such a key) after the \
         table was created, and `sync_schema` never alters an existing table. Reading it would \
         fail inside the database driver.{migrate_hint} Recreate the table (in development, delete \
         the dev database and restart), or write a migration that rebuilds `{table}` with the new \
         type and converts its data.",
        name = column.name,
        declared_name = declared.name(),
        storage = column.storage_ty,
        live_name = live.name(),
    )))
}

/// Whether `column` is part of the table's primary key. Toasty 0.12 leaves
/// `db::Column.primary_key` false for model-built schemas; key membership lives only in
/// `table.primary_key.columns`.
pub(crate) fn is_key_column(table: &db::Table, column: &db::Column) -> bool {
    column.primary_key || table.primary_key.columns.contains(&column.id)
}

/// Whether the live column's NULL-ability disagrees with the model's (`T` vs `Option<T>`).
/// The one predicate behind both the boot warning and the differ's plan, so they cannot
/// disagree. A **primary key** column never counts: the model's key cannot be `Option<_>`,
/// toasty declares NOT NULL on every key it creates, and a hand-written SQLite `PRIMARY KEY`
/// without NOT NULL reports `notnull = 0`. An `INTEGER PRIMARY KEY` (rowid alias) cannot hold
/// NULL; any other type can (a SQLite quirk), but onrush never writes a NULL key.
pub(crate) fn nullability_drifts(
    table: &db::Table,
    column: &db::Column,
    live_nullable: bool,
) -> bool {
    column.nullable != live_nullable && !(live_nullable && is_key_column(table, column))
}

/// The boot warning for a column [`nullability_drifts`] flagged. `backend` picks the fix
/// hint: PostgreSQL's `db diff` plans an `ALTER COLUMN`, SQLite's plans a table rebuild.
fn nullability_drift_message(
    backend: SqlBackend,
    table: &str,
    name: &str,
    live_nullable: bool,
) -> String {
    let fix = match backend {
        SqlBackend::Postgres => "`rush db diff` plans it",
        SqlBackend::Sqlite => {
            "SQLite cannot alter a column, so the table needs rebuilding (`rush db diff` \
             plans the rebuild)"
        }
    };
    if live_nullable {
        format!(
            "{table}.{name} is nullable in the database but not Option<_> in the model — a \
             NULL row fails to load. Backfill the NULLs and tighten the column: {fix}."
        )
    } else {
        format!(
            "{table}.{name} is NOT NULL in the database but Option<_> in the model — saving \
             None fails with a constraint error. Relax the column: {fix}."
        )
    }
}

/// The boot error for the nullability drift [`nullability_drifts`] found: every
/// column, one per line, and the escape hatch.
fn nullability_drift_error(messages: &[String]) -> Error {
    let list = messages
        .iter()
        .map(|m| format!("  - {m}"))
        .collect::<Vec<_>>()
        .join("\n");
    Error::refusal(format!(
        "the database disagrees with the models on NULL-ability for {n} column{s}:\n{list}\n\
         Fix the database (`rush db diff` plans it) or the model. To boot anyway with a \
         warning, build the repo with `Repo::builder().strict_nullability(false)`.",
        n = messages.len(),
        s = if messages.len() == 1 { "" } else { "s" },
    ))
}

fn missing_column_error(table: &str, column: &str, has_ledger: bool) -> Error {
    // A database with a migrations ledger: the app uses migrations. Name the commands first;
    // `sync_schema` is not the tool there.
    if has_ledger {
        return Error::refusal(format!(
            "table `{table}` lacks column `{column}` — the model gained a field after the \
             table was created, and this database is managed by migrations. Write the \
             migration with `rush db diff add_{column}`, review the file, then apply it with \
             `rush db migrate`. (`rush db diff` refuses while migrations are pending: run \
             `rush db migrate` first.) In development you can instead delete the dev \
             database file and restart to rebuild the schema from the models."
        ));
    }
    Error::refusal(format!(
        "table `{table}` lacks column `{column}` — the model gained a field after the \
         table was created, and `sync_schema` only creates tables, it never alters an \
         existing one. To apply the change while keeping your data: if the app uses \
         migrations, run `rush db diff add_{column}` then `rush db migrate`; if it does \
         not yet, run `rush db baseline --catch-up` (it adds the column and adopts \
         migrations). In development you can instead delete the dev database file and \
         restart to rebuild the schema from the models."
    ))
}

fn missing_index_error(
    table: &str,
    index: &db::Index,
    columns: &[String],
    has_ledger: bool,
) -> Error {
    let kind = if index.unique {
        "unique index"
    } else {
        "index"
    };
    let consequence = if index.unique {
        ", so its uniqueness is not enforced — duplicate rows would insert silently"
    } else {
        ""
    };
    if has_ledger {
        return Error::refusal(format!(
            "table `{table}` lacks the {kind} `{name}` on (`{cols}`) — the model gained the \
             index (e.g. `#[unique]`) after the table was created, and this database is \
             managed by migrations{consequence}. Write the migration with `rush db diff \
             add_{name}`, review the file, then apply it with `rush db migrate`. In \
             development you can instead delete the dev database file and restart to \
             rebuild the schema from the models.",
            name = index.name,
            cols = columns.join("`, `"),
        ));
    }
    Error::refusal(format!(
        "table `{table}` lacks the {kind} `{name}` on (`{cols}`) — the model gained the \
         index (e.g. `#[unique]`) after the table was created, and `sync_schema` only \
         creates tables, it never alters an existing one{consequence}. To add it while \
         keeping your data: if the app uses migrations, run `rush db diff add_{name}` then \
         `rush db migrate`; if it does not yet, run `rush db baseline --catch-up`. In \
         development you can instead delete the dev database file and restart to \
         rebuild the schema from the models.",
        name = index.name,
        cols = columns.join("`, `"),
    ))
}

/// Pull the first column of a raw-SQL result row as a `String`.
pub(crate) fn first_string(row: toasty::stmt::Value) -> Option<String> {
    match row {
        toasty::stmt::Value::Record(record) => match record.into_iter().next() {
            Some(toasty::stmt::Value::String(s)) => Some(s),
            _ => None,
        },
        toasty::stmt::Value::String(s) => Some(s),
        _ => None,
    }
}

/// Pull every column of a raw-SQL result row as optional `String`s, in
/// selected-column order (a non-string column is `None`).
fn string_columns(row: toasty::stmt::Value) -> Vec<Option<String>> {
    match row {
        toasty::stmt::Value::Record(record) => record
            .into_iter()
            .map(|value| match value {
                toasty::stmt::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        toasty::stmt::Value::String(s) => vec![Some(s)],
        _ => Vec::new(),
    }
}

/// A [`Repo`] scoped to an [`Actor`], created by [`Repo::as_actor`]. Mirrors the repo's CRUD
/// surface, but every call is authorized against the resource's owner rule or `#[policy]`
/// and reads are filtered to the actor's own rows.
///
/// Cheap to create and hold (it borrows the repo). Two cross-cutting rules:
/// - [`Actor::System`] bypasses all policy and owner checks (the trusted internal caller). It
///   still meets every `#[invariant]`, as the plain repo does (ADR 0053).
/// - For any other actor, a resource that isn't [`actor-aware`](Resource::rush_actor_aware) is
///   denied with `403` — secure by default.
///
/// A foreign key that comes from client input (a `cast` value, an action argument, a
/// `#[rush(references = T)]` input) must name a row of its target that the actor can read. The
/// write checks it in its own transaction and answers a field error `is not a valid choice`
/// otherwise. A `put` is trusted code and is not checked. See ADR 0015 and
/// `docs/src/authorization-actors.md`.
pub struct ActorRepo<'a> {
    repo: &'a Repo,
    actor: Actor,
    /// Set by [`under`](Self::under): the parent this handle is narrowed to.
    under: Option<ParentGuard>,
}

impl std::fmt::Debug for ActorRepo<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActorRepo")
            .field("actor", &self.actor)
            .field("under", &self.under.as_ref().map(|g| g.parent))
            .finish_non_exhaustive()
    }
}

impl<'a> ActorRepo<'a> {
    /// The actor these operations run as.
    pub fn actor(&self) -> Actor {
        self.actor
    }

    /// The underlying (unscoped) repo, for dropping back to trusted access deliberately.
    pub fn repo(&self) -> &'a Repo {
        self.repo
    }

    /// Run a transaction as this actor, keeping the parent selected by [`under`](Self::under).
    /// The transaction checks the actor's access to the parent and its ancestors again
    /// before calling `f`. A missing or hidden parent returns 404 without calling `f`.
    /// As with [`Repo::transaction`], an error rolls back all writes.
    pub async fn transaction<T, F>(&self, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut crate::ScopedTx<'_, '_, '_>) -> Result<T>,
    {
        self.transaction_with(crate::TxOptions::default(), f).await
    }

    /// [`transaction`](Self::transaction) with explicit [`TxOptions`](crate::TxOptions).
    pub async fn transaction_with<T, F>(&self, options: crate::TxOptions, f: F) -> Result<T>
    where
        F: AsyncFnOnce(&mut crate::ScopedTx<'_, '_, '_>) -> Result<T>,
    {
        let actor = self.actor;
        let under = self.under.clone();
        self.repo
            .transaction_for(
                crate::audit::AuditWho::of(actor),
                options,
                async move |tx| {
                    let mut scoped = tx.as_actor(actor);
                    if let Some(guard) = under {
                        scoped.recheck_parent(guard).await?;
                    }
                    f(&mut scoped).await
                },
            )
            .await
    }

    /// This handle **narrowed to one parent**: `repo.as_actor(a).under::<Post>(post_id).await?`
    /// reads the post through the actor's own scope (a hidden, missing or ungettable post is a
    /// `404`, up a `#[rush(parent)]` chain too) and returns a handle on which the post's
    /// children (`Comment`, with `#[rush(parent)] post_id`) are reachable, and only they:
    ///
    /// - reads (`fetch`, `list`, `count`, `find_by`, `query` and its aggregates and bulk
    ///   writes) carry `post_id = <post>` as a mandatory filter, in the same SQL as the
    ///   child's own read scope; another post's child is absent (`404`);
    /// - a write by key (`update`, `update_with`, `destroy`, `restore`, `purge`, `run`) loads
    ///   the **locked** row in its own transaction with the key match in the SELECT, so a
    ///   child that is not this post's (or was moved since the handle was made) is a `404`
    ///   and nothing is written;
    /// - `create`/`create_with` stamp `post_id` (a changeset that `put`s another one is a
    ///   `403`), and no write may change it (`403`);
    /// - `may` is `false` for a child of another post.
    ///
    /// Everything else (the child's owner rule, `#[policy]`, validation) applies unchanged. A
    /// child that is **not actor-aware** is as open as its parent: whoever can read the post
    /// reads and writes its children, as the derived pages do. The JSON and MCP edges are
    /// deny-by-default: they read such a child without an edge `Policy` under an actor-aware
    /// parent, and need one for its writes (ADR 0020).
    ///
    /// A parent-scoped resource is **refused** (`Error::internal` naming this method) on any
    /// other non-`System` handle, so no actor-scoped path reaches it without its parent:
    /// `as_actor(a).fetch::<Comment>(id)` is a loud error, not an unscoped read. `Actor::System`
    /// stays trusted: unrestricted on a plain handle, narrowed (filters and stamp) on this one.
    /// A trusted [`Repo`] call (no actor) is unchanged.
    ///
    /// The handle keeps the actor's [`Actor`] and can be narrowed again; a model that is not a
    /// child of `P` (or has no parent) behaves as it does on any handle.
    pub async fn under<P: Resource>(&self, id: P::Id) -> Result<ActorRepo<'a>> {
        let fk = crate::parent::load_parent_id::<P>(self.repo, &self.actor, id, 0).await?;
        Ok(self.under_guard(ParentGuard {
            parent: P::resource_schema().name,
            parent_type: std::any::TypeId::of::<P>(),
            load_in_tx: crate::parent::load_parent_in_tx_at::<P>,
            fk,
        }))
    }

    /// The key of the parent this handle is narrowed to (see [`under`](Self::under)), as an
    /// id: the value of every child's `#[rush(parent)]` column. `None` on a handle that is not
    /// narrowed. The `live;` stream of a nested mount uses it to pick the parent topic.
    #[doc(hidden)]
    pub fn parent_any_id(&self) -> Option<AnyId> {
        match &self.under.as_ref()?.fk {
            Value::Int(n) => Some(AnyId::Int(*n)),
            Value::Uuid(u) => Some(AnyId::Uuid(*u)),
            _ => None,
        }
    }

    /// [`under`](Self::under) for the parent of `R`'s `#[rush(parent)]` column, from the
    /// parent's id as text (a URL segment or tool argument): the edges' spelling, which does not
    /// know the parent's type. A malformed id is the same `404` as a hidden parent.
    #[doc(hidden)]
    pub async fn under_parent_of<R: Resource>(&self, raw: &str) -> Result<ActorRepo<'a>> {
        let link = R::RUSH_PARENT.ok_or_else(|| {
            Error::internal(format!(
                "`{}` has no #[rush(parent)] column, so it cannot be reached under a parent",
                R::resource_schema().name
            ))
        })?;
        let fk = (link.load)(self.repo, &self.actor, raw).await?;
        Ok(self.under_guard(ParentGuard {
            parent: link.parent,
            parent_type: (link.parent_type)(),
            load_in_tx: link.load_in_tx,
            fk,
        }))
    }

    pub(crate) fn under_guard(&self, guard: ParentGuard) -> ActorRepo<'a> {
        ActorRepo {
            repo: self.repo,
            actor: self.actor,
            under: Some(guard),
        }
    }

    /// How a parent-scoped `R` is reached through this handle: `None` for a resource without
    /// `#[rush(parent)]` (and for `System` on a plain handle), the guard when this handle is
    /// narrowed to `R`'s parent, otherwise a loud refusal: no actor-scoped path reaches a child
    /// without the parent check.
    pub(crate) fn child_guard<R: Resource>(&self) -> Result<Option<&ParentGuard>> {
        crate::scope::child_guard::<R>(&self.actor, self.under.as_ref())
    }

    /// Whether `R` is read and written trusted on this handle: `System`, or a child that is
    /// not actor-aware under its (already read) parent.
    pub(crate) fn trusted<R: Resource>(&self, guard: Option<&ParentGuard>) -> bool {
        crate::scope::trusted::<R>(&self.actor, guard)
    }

    /// Secure-by-default gate: a non-System actor may only touch actor-aware resources.
    fn admit<R: Resource>(&self) -> Result<()> {
        sign_in_gate::<R>(&self.actor)?;
        admit::<R>()
    }

    /// [`admit`](Self::admit) plus the eager-relation gate, for every path that **returns
    /// rows of `R`** (see [`admit_read`], the free function it delegates to).
    pub(crate) fn admit_read<R: Resource>(&self) -> Result<()> {
        sign_in_gate::<R>(&self.actor)?;
        admit_read::<R>()
    }

    /// The actor's user id, or `401` — an anonymous caller isn't authenticated. Used by the
    /// paths with no record to hide (create's owner stamp, `list`/`count` scoping), so a `401`
    /// here is safe; member actions instead hide a denial behind their "absent" signal
    /// ([`fetch`](Self::fetch) → `None`, [`update`](Self::update) → 404, [`destroy`](Self::destroy)
    /// → `Ok(false)`).
    fn require_user(&self) -> Result<AnyId> {
        self.actor
            .user_any_id()
            .ok_or_else(|| Error::unauthorized("authentication required"))
    }

    /// The value a create stamps into `R`'s owner column: the actor's id in the column's own
    /// kind. A missing user is a 401, and so is a kind mismatch (a uuid actor on an `i64`
    /// owner column or the reverse). `create`, `create_with` and `may_create` all ask this.
    fn owner_stamp<R: Resource>(&self) -> Result<Value> {
        R::rush_owner_value(self.require_user()?)
    }

    /// The owner id to scope a collection (`list`/`count`) by. An actor-aware resource with no
    /// owner column has nothing to scope by, so this fails closed rather than leak every row.
    fn scoped_owner<R: Resource>(&self) -> Result<AnyId> {
        if R::owner_field().is_none() {
            return Err(Error::forbidden(
                "this resource does not support actor-scoped listing (no owner column)",
            ));
        }
        self.require_user()
    }

    /// Create a resource, stamping the owner column from the actor (clients can't set it).
    /// Like the reads, refused for a model with an eager relation to an actor-aware model:
    /// the created record is returned with its eager relations, so it is gated the same way.
    pub async fn create<R: Resource>(&self, params: &BTreeMap<String, String>) -> Result<R> {
        let params = &*crate::resource::writable_params::<R>(params, &self.actor);
        if R::RUSH_PARENT.is_some() {
            // A child is created through its parent's handle, which stamps the parent key.
            return self.create_with::<R>(R::changeset(params)).await;
        }
        if self.actor.is_system() {
            return self.repo.create::<R>(params).await;
        }
        self.admit_read::<R>()?;
        crate::policy::precheck_create::<R>(&self.actor)?;
        let finished = R::changeset(params).into_raw().finish_create::<R>();
        let refs = crate::references::client_refs::<R>(&finished);
        let mut changes = finished.apply()?;
        if let Some(field) = R::owner_field() {
            changes.insert(field.to_string(), self.owner_stamp::<R>()?);
        }
        self.insert_checked::<R>(&changes, &refs, true).await
    }

    /// Insert `changes`. With a declared `#[policy(create)]` (when `policy` is set) or a client
    /// reference to check, the references are checked, the insert runs, and the rule judges the
    /// new row in one transaction. A refused row is rolled back.
    async fn insert_checked<R: Resource>(
        &self,
        changes: &Changes,
        refs: &[crate::references::RefCheck],
        policy: bool,
    ) -> Result<R> {
        self.repo.ensure_registered::<R>()?;
        let ruled = policy && R::rush_policies().is_some_and(|set| set.create.is_some());
        if ruled || !refs.is_empty() || R::RUSH_AUDITED {
            let actor = self.actor;
            return self
                .repo
                .transaction_as(self.actor, async |tx| {
                    crate::references::check_refs(&mut tx.tx, tx.sqlite, &actor, refs).await?;
                    if ruled {
                        crate::policy::lock_parent_for_create::<R>(tx, changes).await?;
                    }
                    let (exec, out) = tx.split();
                    let created = crate::write::create::<R>(exec, out, changes, None)
                        .await
                        .map_err(conflict_to_validation::<R>)?;
                    if ruled {
                        crate::policy::check_created(&mut tx.tx, tx.sqlite, &actor, &created)
                            .await?;
                    }
                    Ok(created)
                })
                .await;
        }
        autocommit_create::<R>(self.repo, changes).await
    }

    /// List the actor's own records, owner-filtered at the SQL level.
    ///
    /// An actor-aware resource with **no** owner column and no `#[policy(read)]` has nothing
    /// to scope a collection by, so this **refuses** rather than return every row (fail
    /// closed). Declare a `#[policy(read)]` to support listing.
    pub async fn list<R: Resource>(&self) -> Result<Vec<R>> {
        if self.child_guard::<R>()?.is_some() {
            return self.query::<R>()?.all().await;
        }
        if self.actor.is_system() {
            return self.repo.list::<R>().await;
        }
        if R::rush_policies().is_some() {
            return self.query::<R>()?.all().await;
        }
        self.admit_read::<R>()?;
        R::rush_authorize(&self.actor, Action::List, None)?;
        let owner = self.scoped_owner::<R>()?;
        self.repo.ensure_registered::<R>()?;
        let mut conn = self.repo.connection().await?;
        R::rush_list_scoped(&mut conn, owner).await
    }

    /// The owner-scoping filter [`list`](Self::list) applies internally, as a raw
    /// [`FilterNode`] — the low-level building block behind [`query`](Self::query). **Prefer
    /// [`query`](Self::query)**: it returns a [`Query`] that already carries this filter, so
    /// pagination, extra filters and sorting cannot drop it, and it refuses eager relations
    /// that would bypass the scope. Composing this node by hand with
    /// [`Repo::query`](crate::Repo::query) and [`Query::filter_dyn`](crate::Query::filter_dyn)
    /// gives none of those guarantees (a model with an eager relation to an actor-aware model
    /// still loads another owner's rows). Runs
    /// the same checks `list` does — `R` must be actor-aware with an owner
    /// column, the actor must be an authenticated user, and a
    /// `#[policy(list)]`-style rule may still deny [`Action::List`] — before handing
    /// back the `owner = <actor's user id>` filter node.
    ///
    /// Meaningless (and refused) for the `System` actor: system access bypasses
    /// owner-scoping entirely (see [`list`](Self::list)'s own `is_system` branch),
    /// so a caller querying on behalf of `System` should use
    /// [`Repo::query`](crate::Repo::query) directly, with no owner filter at all.
    pub fn owner_filter_node<R: Resource>(&self) -> Result<FilterNode> {
        if self.actor.is_system() {
            return Err(Error::internal(
                "owner_filter_node is not meaningful for the System actor — System \
                 bypasses owner-scoping entirely; query the resource directly with \
                 `Repo::query` instead of scoping it to an owner",
            ));
        }
        let guard = self.child_guard::<R>()?;
        self.admit::<R>()?;
        if R::rush_policies().is_some_and(|set| set.read.is_some()) {
            return Err(Error::internal(
                "this resource declares a `#[policy(read)]`, which replaces the owner rule: use \
                 `read_filter_node` (or `query`) for its scope",
            ));
        }
        R::rush_authorize(&self.actor, Action::List, None)?;
        let owner = self.scoped_owner::<R>()?;
        let field = R::owner_field().expect("scoped_owner already checked owner_field is Some");
        let owner = FilterNode::Cmp(FilterSpec {
            field,
            op: FilterOp::Eq,
            value: R::rush_owner_value(owner)?,
        });
        match guard {
            Some(g) => Ok(FilterNode::All(vec![owner, g.node::<R>()?])),
            None => Ok(owner),
        }
    }

    /// The scope every actor-scoped read of `R` carries, as a raw [`FilterNode`]: the declared
    /// `#[policy(read)]` filter, else the owner rule. [`query`](Self::query) already carries
    /// it; this is the building block for code that composes a query by hand. Meaningless
    /// (refused) for [`Actor::System`], which is unscoped.
    pub fn read_filter_node<R: Resource>(&self) -> Result<FilterNode> {
        crate::scope::read_filter_node::<R>(&self.actor, self.under.as_ref())
    }

    /// Start a [`Query`] scoped to the actor: seeded with [`owner_filter_node`]
    /// (`owner = <actor's user id>`) after the same checks `list` runs (actor-aware resource,
    /// authenticated user, `authorize(List)`). Every builder method and terminal of the
    /// returned query keeps the seed — `filter`, `order_by`, `limit`/`offset`, `paginate`,
    /// `first`/`all`/`count`, the aggregates, `with_trashed`, `delete_unless_last` (its
    /// survivor count included) and the bulk writes (`update_all`, `destroy_all`,
    /// `purge_all`) only ever see the actor's own rows.
    ///
    /// **The guarantee covers the queried model's own rows only. Related rows are not
    /// owner-scoped, so anything that would load or join an actor-aware related model is
    /// refused rather than scoped:**
    /// - an *eager* (non-`toasty::Deferred`) relation to an actor-aware model, directly or
    ///   through other eagerly loaded models, makes `query` itself fail (every query would
    ///   load the foreign children) — see [`Resource::eager_actor_exposure`]; make the field a
    ///   `Deferred<…>` relation. An eager relation to a plain `toasty::Model` (no `Resource`
    ///   impl) is refused too: onrush cannot see what it eagerly loads, so it fails closed;
    /// - `preload` of a relation whose target is actor-aware, eagerly loads an actor-aware
    ///   model, or is a non-`Resource` model, and a relation predicate (`any`/`none`) over an actor-aware child are refused
    ///   at the terminal (an internal error).
    ///
    /// Relations to `Resource` models that are not actor-aware (and do not eagerly load one) work as
    /// usual. For [`Actor::System`] it is the plain, unscoped query.
    ///
    /// [`owner_filter_node`]: Self::owner_filter_node
    pub fn query<R: Resource>(&self) -> Result<Query<'a, R>> {
        crate::scope::query::<R>(self.repo.into(), &self.actor, self.under.as_ref())
    }

    /// Create from a pre-built [`Changeset`], stamping the owner column from the actor.
    /// A changeset that [`put`](Changeset::put)s the owner column to anything other than the
    /// actor's own id is refused with `403` (the owner can't be forged); putting the actor's
    /// own id is accepted. [`Actor::System`] behaves like [`Repo::create_with`] and may set any
    /// owner.
    pub async fn create_with<R: Resource>(&self, changeset: Changeset<R>) -> Result<R> {
        let changeset = crate::resource::drop_hidden_input::<R>(changeset.into_raw(), &self.actor);
        let guard = self.child_guard::<R>()?;
        let trusted = self.trusted::<R>(guard);
        if trusted && guard.is_some() && !self.actor.is_system() {
            trusted_gate::<R>("creating")?;
        }
        self.repo.ensure_registered::<R>()?;
        let (changes, checked, refs) =
            prepare_create::<R>(&self.actor, &self.actor, trusted, guard, changeset)?;
        if checked || !refs.is_empty() || R::RUSH_AUDITED {
            return self.insert_checked::<R>(&changes, &refs, checked).await;
        }
        autocommit_create::<R>(self.repo, &changes).await
    }

    /// Find one record by a **unique** field (see [`Repo::find_by`]). A record the actor may
    /// not see is reported as `None` (hidden, like [`fetch`](Self::fetch)).
    /// Under a parent, a public column that forms a two-column unique key with
    /// the parent column also qualifies.
    pub async fn find_by<R: Resource, T: FindKey, W>(
        &self,
        field: FieldRef<R, T, W>,
        value: impl Into<T::Key>,
    ) -> Result<Option<R>> {
        self.find_by_column::<R>(field.name(), &T::find_key_text(value.into()))
            .await
    }

    /// [`find_by`](Self::find_by) with a run-time column name (see [`Repo::find_by_column`]).
    pub async fn find_by_column<R: Resource>(&self, field: &str, value: &str) -> Result<Option<R>> {
        let guard = self.child_guard::<R>()?;
        if let Some(filter) = guard.and_then(|g| g.lookup::<R>(field, value)) {
            return self.query::<R>()?.filter_dyn(filter).first().await;
        }
        if self.trusted::<R>(guard) {
            let found = match guard {
                None => return self.repo.find_by_column::<R>(field, value).await,
                Some(_) => {
                    if !self.actor.is_system() {
                        trusted_gate::<R>("reading")?;
                    }
                    self.repo.find_by_column::<R>(field, value).await?
                }
            };
            return Ok(found.filter(|rec| guard.is_some_and(|g| g.matches(rec))));
        }
        self.admit_read::<R>()?;
        self.repo.ensure_registered::<R>()?;
        let mut conn = self.repo.connection().await?;
        let found = R::rush_find_unique(&mut conn, field, value).await?;
        if R::rush_policies().is_some() {
            // A SQL read scope cannot be evaluated on a loaded row: hand the row's key to the
            // scoped read, which hides what the policy hides.
            drop(conn);
            return match found.and_then(|rec| rec.rush_key()) {
                Some(id) => self.fetch::<R>(id).await,
                None => Ok(None),
            };
        }
        match found {
            Some(rec)
                if guard.is_none_or(|g| g.matches(&rec))
                    && R::rush_authorize(&self.actor, Action::Show, Some(&rec)).is_ok() =>
            {
                Ok(Some(rec))
            }
            _ => Ok(None),
        }
    }

    /// Update the actor's own record from a pre-built [`Changeset`]. Behaves like
    /// [`update`](Self::update) (a foreign or missing record is a `404`, partial-update
    /// semantics apply) and additionally refuses, with `403`, a changeset that
    /// [`put`](Changeset::put)s the owner column: ownership can't be reassigned.
    pub async fn update_with<R: Resource>(&self, id: R::Id, changeset: Changeset<R>) -> Result<R> {
        let changeset = crate::resource::drop_hidden_input::<R>(changeset.into_raw(), &self.actor);
        let guard = self.child_guard::<R>()?;
        if let Some(g) = guard {
            g.refuse_put::<R>(&changeset)?;
            if self.trusted::<R>(guard) {
                let actor = self.actor;
                return self
                    .trusted_member_write::<R, R>(g, id, false, async |tx| {
                        crate::trusted_as::update_in_tx::<R>(tx, &actor, id, changeset, false, None)
                            .await
                            .map(Some)
                    })
                    .await?
                    .ok_or_else(not_found::<R>);
            }
        } else if self.actor.is_system() {
            return self
                .repo
                .update_with::<R>(id, Changeset::from_raw(changeset))
                .await;
        }
        self.admit_read::<R>()?;
        self.repo.ensure_registered::<R>()?;
        self.update_checked::<R>(id, ActorUpdate::Changeset(changeset))
            .await
    }

    /// Load the row `id` — **trashed rows included** — only if the actor may take `action`
    /// on it. A missing row and a foreign one are indistinguishable (`None`); only an
    /// ownership denial (403) is concealed, other `authorize` errors propagate.
    async fn member_with_trashed<R: Resource>(
        &self,
        id: R::Id,
        action: Action,
    ) -> Result<Option<R>> {
        self.admit::<R>()?;
        let Some(key) = R::primary_key_fields().first().copied() else {
            return Err(Error::internal(
                "restore/purge need a resource with a query bridge (#[derive(Resource)])",
            ));
        };
        let mut query = self
            .repo
            .query::<R>()
            .with_trashed()
            .filter_dyn(FilterNode::Cmp(FilterSpec {
                field: key,
                op: FilterOp::Eq,
                value: id.into(),
            }));
        if let Some(g) = self.child_guard::<R>()? {
            query = query.filter_dyn(g.node::<R>()?);
        }
        let rec = query.first().await?;
        match rec {
            None => Ok(None),
            Some(rec) => match R::rush_authorize(&self.actor, action, Some(&rec)) {
                Ok(()) => Ok(Some(rec)),
                Err(e) if e.status_code() == 403 => Ok(None),
                Err(e) => Err(e),
            },
        }
    }

    /// Restore the actor's own soft-deleted record; `true` if a hidden row was restored. A
    /// missing record **or** one that isn't the actor's yields `Ok(false)` (hidden, like
    /// [`destroy`](Self::destroy)); so does the actor's own row that is already live —
    /// exactly [`Repo::restore`]'s contract for an owned row. A resource without a
    /// soft-delete column is an internal error for **every** id (checked before any lookup).
    pub async fn restore<R: Resource>(&self, id: R::Id) -> Result<bool> {
        let guard = self.child_guard::<R>()?;
        if let Some(g) = guard
            && R::soft_delete_field().is_some()
        {
            return self.trashed_write_under::<R>(g, id, true).await;
        }
        if self.actor.is_system() {
            return self.repo.restore::<R>(id).await;
        }
        self.admit::<R>()?;
        if R::soft_delete_field().is_none() {
            // Refuse before any lookup so own, foreign and missing ids all fail alike (a
            // lookup first would answer `Ok(false)` for a foreign id and an error for an
            // owned one). Without a soft-delete column `Repo::restore` errors without
            // touching a row, so delegating yields its exact error.
            return self.repo.restore::<R>(id).await;
        }
        if R::rush_policies().is_some() {
            return self
                .policy_trashed_write::<R>(id, crate::policy::Op::Restore)
                .await;
        }
        if self
            .member_with_trashed::<R>(id, Action::Update)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.repo.restore_as::<R>(self.actor, id).await
    }

    /// `restore`/`purge` of a child under its parent: one transaction, the row locked, its
    /// parent key matched (trashed rows included) and, unless trusted, the operation's rule
    /// checked on it before the write. Not this parent's, hidden or missing is `Ok(false)`.
    async fn trashed_write_under<R: Resource>(
        &self,
        guard: &ParentGuard,
        id: R::Id,
        restore: bool,
    ) -> Result<bool> {
        let trusted = self.trusted::<R>(Some(guard));
        if !trusted {
            self.admit::<R>()?;
        } else if !self.actor.is_system() {
            trusted_gate::<R>("writing")?;
        }
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        let op = if restore {
            crate::policy::Op::Restore
        } else {
            crate::policy::Op::Purge
        };
        self.repo
            .transaction_as(self.actor, async |tx| {
                tx.lock_for_action::<R>(id).await?;
                match guard.verify::<R>(&mut tx.tx, tx.sqlite, id, true).await {
                    Ok(()) => {}
                    Err(e) if e.status_code() == 404 => return Ok(false),
                    Err(e) => return Err(e),
                }
                if !trusted {
                    if R::rush_policies().is_some() {
                        match crate::policy::check_member::<R>(
                            &mut tx.tx, tx.sqlite, &actor, op, id, true,
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(e) if e.status_code() == 404 => return Ok(false),
                            Err(e) => return Err(e),
                        }
                    } else {
                        let action = if restore {
                            Action::Update
                        } else {
                            Action::Destroy
                        };
                        let spec = crate::query::QuerySpec {
                            filters: vec![crate::policy::key_node::<R>(id)?],
                            include_trashed: true,
                            limit: Some(1),
                            ..Default::default()
                        };
                        let Some(rec) = crate::query::select_on::<R>(&mut tx.tx, tx.sqlite, spec)
                            .await?
                            .into_iter()
                            .next()
                        else {
                            return Ok(false);
                        };
                        match R::rush_authorize(&actor, action, Some(&rec)) {
                            Ok(()) => {}
                            Err(e) if e.status_code() == 403 => return Ok(false),
                            Err(e) => return Err(e),
                        }
                    }
                }
                let (exec, out) = tx.split();
                if restore {
                    crate::write::restore::<R>(exec, out, id).await
                } else {
                    crate::write::purge::<R>(exec, out, id).await
                }
            })
            .await
    }

    /// `restore`/`purge` of a policy resource: one transaction, row locked, read scope (trashed
    /// rows included) and the operation's rule checked on it before the write. A row the actor
    /// cannot see is `Ok(false)`, one it can see but may not write is a `403`.
    async fn policy_trashed_write<R: Resource>(
        &self,
        id: R::Id,
        op: crate::policy::Op,
    ) -> Result<bool> {
        self.admit::<R>()?;
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        self.repo
            .transaction_as(self.actor, async |tx| {
                tx.lock_for_action::<R>(id).await?;
                match crate::policy::check_member::<R>(&mut tx.tx, tx.sqlite, &actor, op, id, true)
                    .await
                {
                    Ok(_) => {}
                    Err(e) if e.status_code() == 404 => return Ok(false),
                    Err(e) => return Err(e),
                }
                let (exec, out) = tx.split();
                match op {
                    crate::policy::Op::Restore => crate::write::restore::<R>(exec, out, id).await,
                    _ => crate::write::purge::<R>(exec, out, id).await,
                }
            })
            .await
    }

    /// Hard-delete the actor's own record (trashed or live); `true` if a row was removed. A
    /// missing record **or** one that isn't the actor's yields `Ok(false)`.
    pub async fn purge<R: Resource>(&self, id: R::Id) -> Result<bool> {
        if let Some(g) = self.child_guard::<R>()? {
            return self.trashed_write_under::<R>(g, id, false).await;
        }
        if self.actor.is_system() {
            return self.repo.purge::<R>(id).await;
        }
        if R::rush_policies().is_some() {
            return self
                .policy_trashed_write::<R>(id, crate::policy::Op::Purge)
                .await;
        }
        if self
            .member_with_trashed::<R>(id, Action::Destroy)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.repo.purge_as::<R>(self.actor, id).await
    }

    /// Fetch one record by id. A record the actor may not see is reported as `None` (hidden,
    /// not `403`) so its existence doesn't leak.
    pub async fn fetch<R: Resource>(&self, id: R::Id) -> Result<Option<R>> {
        let guard = self.child_guard::<R>()?;
        if let Some(g) = guard
            && self.trusted::<R>(guard)
        {
            if !self.actor.is_system() {
                trusted_gate::<R>("reading")?;
            }
            return Query::seeded(
                crate::query::Target::from(self.repo),
                g.node::<R>()?,
                (BulkScope::Plain, BulkScope::Plain),
            )?
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .first()
            .await;
        }
        if self.actor.is_system() {
            return self.repo.fetch::<R>(id).await;
        }
        self.admit_read::<R>()?;
        self.repo.ensure_registered::<R>()?;
        if R::rush_policies().is_some() {
            // The read scope is SQL: one scoped query by key, hidden rows are just absent.
            let scope = self.read_filter_node::<R>()?;
            return Query::seeded(self.repo, scope, (BulkScope::Plain, BulkScope::Plain))?
                .filter_dyn(crate::policy::key_node::<R>(id)?)
                .first()
                .await;
        }
        let mut conn = self.repo.connection().await?;
        crate::diagnostics::record::<R>("fetch", &[]);
        match R::rush_get(&mut conn, id).await? {
            Some(rec)
                if guard.is_none_or(|g| g.matches(&rec))
                    && R::rush_authorize(&self.actor, Action::Show, Some(&rec)).is_ok() =>
            {
                Ok(Some(rec))
            }
            _ => Ok(None),
        }
    }

    /// Fetch by id or fail with [`Error::not_found`] — including when the record exists but
    /// isn't the actor's (hidden as a 404, see [`fetch`](Self::fetch)).
    pub async fn fetch_or_404<R: Resource>(&self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// Update only if the stored `#[rush(lock_version)]` still equals `version`.
    /// A stale edit returns a 409 and leaves the row unchanged. Use
    /// [`update_with`](Self::update_with) for an unconditional server-side write.
    pub async fn update_with_version<R: Resource>(
        &self,
        id: R::Id,
        version: i64,
        changeset: Changeset<R>,
    ) -> Result<R> {
        self.transaction(async |tx| tx.update_with_version(id, version, changeset).await)
            .await
    }

    /// Update the actor's own record from params. A record that doesn't exist **or** isn't the
    /// actor's is reported identically as [`Error::not_found`] (404) — non-owned records are
    /// hidden, never surfaced as a 403 that would reveal they exist (matching [`fetch`]).
    ///
    /// Partial updates work exactly as on the plain [`Repo::update`](Repo::update): a
    /// `required` field absent from `params` keeps its current value; an explicitly
    /// blank one still fails validation.
    ///
    /// [`fetch`]: Self::fetch
    pub async fn update<R: Resource>(
        &self,
        id: R::Id,
        params: &BTreeMap<String, String>,
    ) -> Result<R> {
        let params = &*crate::resource::writable_params::<R>(params, &self.actor);
        if let Some(version) = crate::repo::submitted_version::<R>(params)? {
            return self
                .update_with_version(id, version, R::changeset(params))
                .await;
        }
        let guard = self.child_guard::<R>()?;
        if let Some(g) = guard {
            if self.trusted::<R>(guard) {
                let actor = self.actor;
                return self
                    .trusted_member_write::<R, R>(g, id, false, async |tx| {
                        crate::trusted_as::update_in_tx::<R>(
                            tx,
                            &actor,
                            id,
                            R::changeset(params).into_raw(),
                            false,
                            None,
                        )
                        .await
                        .map(Some)
                    })
                    .await?
                    .ok_or_else(not_found::<R>);
            }
        } else if self.actor.is_system() {
            return self.repo.update::<R>(id, params).await;
        }
        self.admit_read::<R>()?;
        self.repo.ensure_registered::<R>()?;
        self.update_checked::<R>(id, ActorUpdate::Params(params))
            .await
    }

    /// A trusted write by key on a child under its parent (`System`, or a child that is not
    /// actor-aware): one transaction, the row locked and checked to belong to the parent
    /// (`include_trashed` for `restore`/`purge`), then `write`. `Ok(None)`: the row is not this
    /// parent's (or not there), nothing was written; the caller names the answer.
    async fn trusted_member_write<R: Resource, T>(
        &self,
        guard: &ParentGuard,
        id: R::Id,
        include_trashed: bool,
        write: impl AsyncFnOnce(&mut crate::tx::TxRepo<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        if !self.actor.is_system() {
            trusted_gate::<R>("writing")?;
        }
        self.repo.ensure_registered::<R>()?;
        self.repo
            .transaction_as(self.actor, async |tx| {
                tx.lock_for_action::<R>(id).await?;
                match guard
                    .verify::<R>(&mut tx.tx, tx.sqlite, id, include_trashed)
                    .await
                {
                    Ok(()) => write(tx).await,
                    Err(e) if e.status_code() == 404 => Ok(None),
                    Err(e) => Err(e),
                }
            })
            .await
    }

    /// The actor update, shared by `update`/`update_with`: read the record, authorize,
    /// validate, write. For a resource with a validation hook the read and the write are
    /// one transaction with the row locked, so the hook's view of the stored record
    /// cannot go stale before the write.
    async fn update_checked<R: Resource>(&self, id: R::Id, src: ActorUpdate<'_>) -> Result<R> {
        let guard = self.child_guard::<R>()?;
        // A client key that names a row to check needs the check and the write in one
        // transaction (ADR 0015).
        let needs_refs = !self.actor.is_system()
            && match &src {
                ActorUpdate::Params(p) => crate::references::may_touch_refs::<R>(p.keys()),
                ActorUpdate::Changeset(cs) => !crate::references::client_refs::<R>(cs).is_empty(),
            };
        if R::rush_policies().is_some() {
            // Declared policies: the read scope and the update rule are decided inside the
            // write's transaction, on the row already locked (no gap for a concurrent change).
            let actor = self.actor;
            return self
                .repo
                .transaction_as(self.actor, async |tx| {
                    tx.lock_for_action::<R>(id).await?;
                    if let Some(g) = guard {
                        g.verify::<R>(&mut tx.tx, tx.sqlite, id, false).await?;
                    }
                    let current = crate::policy::check_member::<R>(
                        &mut tx.tx,
                        tx.sqlite,
                        &actor,
                        crate::policy::Op::Update,
                        id,
                        false,
                    )
                    .await?;
                    let sqlite = tx.sqlite;
                    let (exec, out) = tx.split();
                    self.apply_update::<R>(exec, sqlite, out, id, src, &current)
                        .await
                })
                .await;
        }
        if R::RUSH_VALIDATE.is_some()
            || R::RUSH_AUDITED
            || crate::invariant::guarded::<R>()
            || guard.is_some()
            || needs_refs
        {
            // A hook needs a stable stored row; a child needs its parent key matched on the row
            // that is then written: both are one locked transaction.
            return self
                .repo
                .transaction_as(self.actor, async |tx| {
                    // A key judged against the stored row (an unchanged key is not checked)
                    // needs that row locked until the write, as a child's parent match does.
                    if guard.is_some() || needs_refs {
                        tx.lock_for_action::<R>(id).await?;
                    } else {
                        tx.lock_for_hook::<R>(id).await?;
                    }
                    let sqlite = tx.sqlite;
                    let (exec, out) = tx.split();
                    self.update_on::<R>(exec, sqlite, out, id, src).await
                })
                .await;
        }
        let (mut conn, _permit) = self.repo.write_connection().await?;
        // No client reference reaches this branch (`needs_refs` sent it to the transaction).
        self.update_on::<R>(&mut conn, false, Outbox::now(&self.repo.changes), id, src)
            .await
    }

    async fn update_on<R: Resource>(
        &self,
        exec: &mut dyn toasty::Executor,
        sqlite: bool,
        out: Outbox<'_>,
        id: R::Id,
        src: ActorUpdate<'_>,
    ) -> Result<R> {
        let current = R::rush_get(exec, id).await?.ok_or_else(not_found::<R>)?;
        if let Some(g) = self.child_guard::<R>()?
            && !g.matches(&current)
        {
            return Err(not_found::<R>());
        }
        // A non-owned record is hidden as a 404 (never a 403 that would reveal it exists).
        // Only an ownership *denial* (403) is concealed this way — any other `authorize`
        // error propagates.
        match R::rush_authorize(&self.actor, Action::Update, Some(&current)) {
            Ok(()) => {}
            Err(e) if e.status_code() == 403 => return Err(not_found::<R>()),
            Err(e) => return Err(e),
        }
        self.apply_update::<R>(exec, sqlite, out, id, src, &current)
            .await
    }

    /// Validate `src` over the authorized `current` row and write it. A client key that
    /// names a row is checked first, on `exec` (the transaction of the write): see ADR 0015.
    async fn apply_update<R: Resource>(
        &self,
        exec: &mut dyn toasty::Executor,
        sqlite: bool,
        out: Outbox<'_>,
        id: R::Id,
        src: ActorUpdate<'_>,
        current: &R,
    ) -> Result<R> {
        let changeset = match src {
            // The owner column isn't in the permitted set, so params can't reassign it.
            ActorUpdate::Params(params) => R::changeset(params).into_raw(),
            ActorUpdate::Changeset(cs) => cs,
        };
        apply_update_to::<R>(
            exec,
            sqlite,
            out,
            &self.actor,
            self.child_guard::<R>()?,
            id,
            changeset,
            current,
            false,
        )
        .await
    }

    /// Destroy the actor's own record; `true` if a row was removed. A record that doesn't
    /// exist **or** isn't the actor's is reported identically as `Ok(false)` — a non-owned
    /// record is hidden (no 403), so its existence doesn't leak.
    pub async fn destroy<R: Resource>(&self, id: R::Id) -> Result<bool> {
        let guard = self.child_guard::<R>()?;
        if let Some(g) = guard
            && self.trusted::<R>(guard)
        {
            return Ok(self
                .trusted_member_write::<R, bool>(g, id, false, async |tx| {
                    tx.destroy::<R>(id).await.map(Some)
                })
                .await?
                .unwrap_or(false));
        }
        if self.actor.is_system() {
            return self.repo.destroy::<R>(id).await;
        }
        self.admit::<R>()?;
        self.repo.ensure_registered::<R>()?;
        if R::rush_policies().is_some() {
            let actor = self.actor;
            return self
                .repo
                .transaction_as(self.actor, async |tx| {
                    tx.lock_for_action::<R>(id).await?;
                    if let Some(g) = guard {
                        match g.verify::<R>(&mut tx.tx, tx.sqlite, id, false).await {
                            Ok(()) => {}
                            Err(e) if e.status_code() == 404 => return Ok(false),
                            Err(e) => return Err(e),
                        }
                    }
                    match crate::policy::check_member::<R>(
                        &mut tx.tx,
                        tx.sqlite,
                        &actor,
                        crate::policy::Op::Destroy,
                        id,
                        false,
                    )
                    .await
                    {
                        Ok(_) => {
                            let (exec, out) = tx.split();
                            crate::write::delete::<R>(exec, out, id).await
                        }
                        // Hidden and missing look alike; a readable row the rule refuses is a 403.
                        Err(e) if e.status_code() == 404 => Ok(false),
                        Err(e) => Err(e),
                    }
                })
                .await;
        }
        if guard.is_some()
            || R::RUSH_AUDITED
            || crate::invariant::guarded::<R>()
            || crate::audit::any_audited()
        {
            // A child: the parent key is matched on the locked row the delete then removes. An
            // audited row (or one whose children are audited) writes its audit rows in the
            // transaction of the delete.
            return self
                .repo
                .transaction_as(self.actor, async |tx| {
                    tx.lock_for_action::<R>(id).await?;
                    let (exec, out) = tx.split();
                    self.destroy_on::<R>(exec, out, id).await
                })
                .await;
        }
        let (mut conn, _permit) = self.repo.write_connection().await?;
        self.destroy_on::<R>(&mut conn, Outbox::now(&self.repo.changes), id)
            .await
    }

    async fn destroy_on<R: Resource>(
        &self,
        exec: &mut dyn toasty::Executor,
        out: Outbox<'_>,
        id: R::Id,
    ) -> Result<bool> {
        let guard = self.child_guard::<R>()?;
        match R::rush_get(exec, id).await? {
            None => Ok(false),
            Some(rec) if guard.is_some_and(|g| !g.matches(&rec)) => Ok(false),
            // Missing OR not-owned are indistinguishable: both yield `Ok(false)`. As in
            // `update`, only an ownership denial (403) is concealed; other `authorize` errors
            // propagate rather than being misreported as "nothing removed".
            Some(rec) => match R::rush_authorize(&self.actor, Action::Destroy, Some(&rec)) {
                Ok(()) => crate::write::delete::<R>(exec, out, id).await,
                Err(e) if e.status_code() == 403 => Ok(false),
                Err(e) => Err(e),
            },
        }
    }

    /// Count the actor's own records, owner-filtered at the SQL level. Like
    /// [`list`](Self::list), refuses an actor-aware resource with no owner column (fail closed).
    pub async fn count<R: Resource>(&self) -> Result<u64> {
        if self.child_guard::<R>()?.is_some() {
            return self.query::<R>()?.count().await;
        }
        if self.actor.is_system() {
            return self.repo.count::<R>().await;
        }
        if R::rush_policies().is_some() {
            return self.query::<R>()?.count().await;
        }
        self.admit::<R>()?;
        R::rush_authorize(&self.actor, Action::List, None)?;
        let owner = self.scoped_owner::<R>()?;
        self.repo.ensure_registered::<R>()?;
        let mut conn = self.repo.connection().await?;
        R::rush_count_scoped(&mut conn, owner).await
    }

    /// The row `id` when this actor may [`update`](Self::update) it, decided without writing
    /// anything: the check an edit page runs up front so it does not render a form the save
    /// would refuse. A row the read scope hides (or a missing one, or an owner-only resource's
    /// foreign row) is a `404`; a row the actor can read but the update rule refuses is a
    /// `403`. For a resource without declared `#[policy]`s the row is read as
    /// [`fetch`](Self::fetch) reads it (`authorize(Show)`, a refusal is a `404`), then the rule
    /// is `authorize(Update)`, whose refusal is concealed as `404` exactly as `update` does.
    ///
    /// It is a read on a plain connection: no transaction and no row lock (it is not a
    /// `SELECT … FOR UPDATE`), so the answer can be stale by the time the form is submitted.
    /// That is why it is UX only: the real guard is the `update` the form posts to, which
    /// decides again inside its own locked transaction.
    pub async fn fetch_updatable<R: Resource>(&self, id: R::Id) -> Result<R> {
        let guard = self.child_guard::<R>()?;
        if self.trusted::<R>(guard) {
            return self.fetch_or_404::<R>(id).await;
        }
        if R::rush_policies().is_some() {
            self.admit_read::<R>()?;
            self.repo.ensure_registered::<R>()?;
            let mut conn = self.repo.connection().await?;
            if let Some(g) = guard {
                g.verify::<R>(
                    &mut conn,
                    self.repo.sql_backend() == Ok(SqlBackend::Sqlite),
                    id,
                    false,
                )
                .await?;
            }
            return crate::policy::check_member::<R>(
                &mut conn,
                self.repo.sql_backend() == Ok(SqlBackend::Sqlite),
                &self.actor,
                crate::policy::Op::Update,
                id,
                false,
            )
            .await;
        }
        let record = self.fetch_or_404::<R>(id).await?;
        match R::rush_authorize(&self.actor, Action::Update, Some(&record)) {
            Ok(()) => Ok(record),
            Err(e) if e.status_code() == 403 => Err(not_found::<R>()),
            Err(e) => Err(e),
        }
    }

    /// Whether this actor may take `action` (`Update`, `Destroy` or a typed action's
    /// `Custom(name)`) on `record`, decided without writing anything and without erroring on a
    /// refusal: `Ok(false)` where [`update`](Self::update) / [`destroy`](Self::destroy) / `run`
    /// would answer `403` or `404`. The question a page asks to hide a button the actor cannot
    /// use.
    ///
    /// `record` must be a row this actor already read through its scope (`fetch`, `query`): the
    /// read scope is not re-applied, only the operation's rule. The rule is the one the write
    /// itself applies: a declared `#[policy]` (filter shape, run as a keyed query; or `Access`
    /// shape, run on `record`), else the derived owner rule (the generated `Resource::rush_authorize`; a typed
    /// action takes the `update` rule, as the action engine does). [`Actor::System`] is always
    /// allowed.
    ///
    /// UX only, like [`fetch_updatable`](Self::fetch_updatable): a plain read with no lock, so
    /// the answer can be stale, and the write decides again. `Err` is for a failure to decide
    /// (a database error, a resource that is not actor-aware), never for "no".
    pub async fn may<R: Resource>(&self, action: Action, record: &R) -> Result<bool> {
        // An anonymous actor on a `#[rush(sign_in_required)]` resource may do nothing: a
        // `false`, like every other refusal.
        if sign_in_gate::<R>(&self.actor).is_err() {
            return Ok(false);
        }
        let guard = self.child_guard::<R>()?;
        // A child of another parent is out of this handle's reach, as for `update`/`destroy`.
        if guard.is_some_and(|g| !g.matches(record)) {
            return Ok(false);
        }
        if self.trusted::<R>(guard) {
            return Ok(true);
        }
        self.admit::<R>()?;
        let op = match action {
            Action::Update => crate::policy::Op::Update,
            Action::Destroy => crate::policy::Op::Destroy,
            Action::Custom(name) => crate::policy::Op::Action(name),
            other => {
                return Err(Error::internal(format!(
                    "ActorRepo::may decides a member write, not `{other:?}`"
                )));
            }
        };
        let refused = |e: &Error| matches!(e.status_code(), 403 | 404);
        if R::rush_policies().is_some() {
            let id = record.rush_key().ok_or_else(|| {
                Error::internal("ActorRepo::may needs a derived resource (a readable key)")
            })?;
            self.repo.ensure_registered::<R>()?;
            let mut conn = self.repo.connection().await?;
            return match crate::policy::decide::<R>(
                &mut conn,
                self.repo.sql_backend() == Ok(SqlBackend::Sqlite),
                &self.actor,
                op,
                id,
                record,
                false,
            )
            .await
            {
                Ok(()) => Ok(true),
                Err(e) if refused(&e) => Ok(false),
                Err(e) => Err(e),
            };
        }
        // No declared policies: the derived owner rule. A typed action is an update of the row.
        let rule = match action {
            Action::Custom(_) => Action::Update,
            other => other,
        };
        match R::rush_authorize(&self.actor, rule, Some(record)) {
            Ok(()) => Ok(true),
            Err(e) if refused(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether a create by this actor can possibly succeed, decided up front. `false` only when
    /// the create is certainly refused before any row exists (an anonymous actor on an
    /// owner-only resource, a resource whose rule denies create). A declared `#[policy(create)]`
    /// runs on the inserted row and cannot be pre-checked, so it reads as `true`. The write
    /// decides again. An actor whose id kind does not match the owner column's (a uuid user on
    /// an `i64` owner column, or the reverse) is refused (401) by the create, so it reads `false`.
    pub fn may_create<R: Resource>(&self) -> bool {
        // A child is created through its parent's handle only.
        let Ok(guard) = self.child_guard::<R>() else {
            return false;
        };
        self.actor.is_system()
            || (guard.is_some() && !R::rush_actor_aware())
            || (admit::<R>().is_ok()
                && crate::policy::precheck_create::<R>(&self.actor).is_ok()
                && (R::owner_field().is_none() || self.owner_stamp::<R>().is_ok()))
    }

    /// Point the `#[rush(attachment)]` column `field` of row `id` at `value` (any other column
    /// is refused), for a resource that
    /// declares `#[policy]`s: the read scope and the update rule (a filter **or** a per-record
    /// `Access` fn) are decided inside the write's own transaction, on the row already locked,
    /// and the column is then written by key in that same transaction. Returns the pre-image
    /// (so the caller reads the replaced attachment key from the row it actually overwrote).
    /// A hidden or missing row is a `404`, a readable one the rule refuses a `403`, and nothing
    /// is written for either. Like a typed action, it skips the `#[rush(validate)]` hook (a
    /// server-side write). Not public API (`onrush-web`'s attachments call it).
    #[doc(hidden)]
    pub async fn set_column_authorized<R: Resource>(
        &self,
        id: R::Id,
        field: &str,
        value: String,
    ) -> Result<R> {
        if R::rush_policies().is_none() {
            return Err(Error::internal(
                "set_column_authorized is for a resource that declares #[policy] fns",
            ));
        }
        // It writes by key with no allowlist and no owner check, so it is fenced to what it
        // exists for: an `#[rush(attachment)]` column (never a plain one, never the owner
        // column that `update_with` and `update_all` refuse to reassign).
        if !R::attachment_fields().contains(&field) {
            return Err(Error::internal(format!(
                "set_column_authorized writes attachment columns only, not `{field}`"
            )));
        }
        let guard = self.child_guard::<R>()?;
        self.admit::<R>()?;
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        self.repo
            .transaction_as(self.actor, async |tx| {
                tx.lock_for_action::<R>(id).await?;
                if let Some(g) = guard {
                    g.verify::<R>(&mut tx.tx, tx.sqlite, id, false).await?;
                }
                let current = crate::policy::check_member::<R>(
                    &mut tx.tx,
                    tx.sqlite,
                    &actor,
                    crate::policy::Op::Update,
                    id,
                    false,
                )
                .await?;
                // The update bridge stamps `updated_at` itself. A stamp in `changes` would be a
                // managed column that the bridge's guard refuses.
                let changes = RawChangeset::new()
                    .put(field.to_string(), value)
                    .finish_bulk::<R>()
                    .apply()?;
                let (exec, out) = tx.split();
                crate::write::update::<R>(exec, out, id, &changes, None, false).await?;
                Ok(current)
            })
            .await
    }

    /// Decide, for a side effect the repo does not perform itself (an attachment blob), whether
    /// the actor may take `action` (`Update`, `Destroy` or a typed action's `Custom`) on row
    /// `id` of a resource that declares `#[policy]`s, and return the row. The decision is the
    /// one [`update`](Self::update) / [`destroy`](Self::destroy) / `run` make: the read scope
    /// hides a row (`404`, alike for a missing one), the operation's rule refuses a readable one
    /// (`403`). It is a check, not a lock held for the caller: the row can change once it
    /// returns. Not public API (`onrush-web`'s attachments call it).
    #[doc(hidden)]
    pub async fn authorize_write<R: Resource>(&self, id: R::Id, action: Action) -> Result<R> {
        let guard = self.child_guard::<R>()?;
        if self.trusted::<R>(guard) {
            return self.fetch_or_404::<R>(id).await;
        }
        if R::rush_policies().is_none() {
            return Err(Error::internal(
                "authorize_write is for a resource that declares #[policy] fns",
            ));
        }
        let op = match action {
            Action::Update => crate::policy::Op::Update,
            Action::Destroy => crate::policy::Op::Destroy,
            Action::Custom(name) => crate::policy::Op::Action(name),
            other => {
                return Err(Error::internal(format!(
                    "authorize_write decides a write, not `{other:?}`"
                )));
            }
        };
        self.admit::<R>()?;
        self.repo.ensure_registered::<R>()?;
        let actor = self.actor;
        self.repo
            .transaction_as(self.actor, async |tx| {
                tx.lock_for_action::<R>(id).await?;
                if let Some(g) = guard {
                    g.verify::<R>(&mut tx.tx, tx.sqlite, id, false).await?;
                }
                crate::policy::check_member::<R>(&mut tx.tx, tx.sqlite, &actor, op, id, false).await
            })
            .await
    }
}

/// `#[rush(sign_in_required)]`: an anonymous actor is `401` on every actor-scoped path of `R`,
/// before any read policy can answer with an empty set. `System` and users pass.
pub(crate) fn sign_in_gate<R: Resource>(actor: &Actor) -> Result<()> {
    if R::rush_sign_in_required() && matches!(actor, Actor::Anonymous) {
        Err(Error::unauthorized("authentication required"))
    } else {
        Ok(())
    }
}

/// Secure-by-default gate: a non-System actor may only touch actor-aware resources.
pub(crate) fn admit<R: Resource>() -> Result<()> {
    if R::rush_actor_aware() {
        Ok(())
    } else {
        Err(Error::forbidden(
            "this resource is not available for actor-scoped access",
        ))
    }
}

/// [`admit`] plus the eager-relation gate, for every path that **returns rows of `R`**. A
/// relation field that is not `toasty::Deferred<…>` is loaded by every query, and the related
/// rows are not owner-scoped, so an eager relation (transitively) to an actor-aware model would
/// hand the actor another owner's rows. Refused up front, per call (the models are only known
/// to the repo at registration of each resource, and a per-call check costs one cheap trait
/// call), naming the field and the fix.
pub(crate) fn admit_read<R: Resource>() -> Result<()> {
    admit::<R>()?;
    if let Some(path) = R::eager_actor_exposure() {
        let model = std::any::type_name::<R>()
            .rsplit("::")
            .next()
            .unwrap_or("the resource");
        if path.ends_with(crate::rel_probe::CYCLE_MARK) {
            let first = path.split('.').next().unwrap_or(&path);
            return Err(Error::internal(format!(
                "`{model}.{first}` starts an eager relation cycle: toasty rejects such a \
                 schema when the repo connects, and `ActorRepo` refuses it. Make one side of \
                 the cycle a `toasty::Deferred<…>` relation",
            )));
        }
        if let Some(shown) = path.strip_suffix(crate::rel_probe::OPAQUE_MARK) {
            let field = shown.split('.').next_back().unwrap_or(shown);
            return Err(Error::internal(format!(
                "`{shown}` is an eager relation to a model that is not a `Resource`: onrush \
                 cannot inspect what it eagerly loads, so it could bypass owner scoping on \
                 actor-scoped reads of `{model}`. Make `{field}` a `toasty::Deferred<…>` \
                 relation (or derive `Resource` on the target); an eager relation to a \
                 non-`Resource` model is refused by `ActorRepo` reads",
            )));
        }
        let field = path.split('.').next_back().unwrap_or(&path);
        return Err(Error::internal(format!(
            "`{path}` is an eager relation that loads an actor-aware model: it would bypass \
             owner scoping on actor-scoped reads of `{model}`. Make `{field}` a \
             `toasty::Deferred<…>` relation (and fetch the related rows through `ActorRepo`); \
             an eager relation to an actor-aware model is refused by `ActorRepo` reads",
        )));
    }
    Ok(())
}

/// The shared body of [`Repo::ensure_registered`] — also used by the transaction
/// handle ([`TxRepo`](crate::tx::TxRepo)), which carries the same registration set.
pub(crate) fn ensure_registered_in<R: Resource>(registered: &HashSet<TypeId>) -> Result<()> {
    if registered.contains(&TypeId::of::<R>()) {
        if R::RUSH_AUDITED && !registered.contains(&crate::audit::model_type_id()) {
            return Err(Error::internal(format!(
                "`{}` is `#[rush(audited)]`, but this Repo has no audit table: use \
                 `.register_all()`, or add `.audit_trail()` to `Repo::builder()`",
                R::resource_schema().name
            )));
        }
        return Ok(());
    }
    let name = R::resource_schema().name;
    Err(Error::internal(format!(
        "`{name}` is not registered with this Repo — add `.register::<{name}>()` to \
         `Repo::builder()` (or use `.register_all()` to register every declared model)"
    )))
}

/// Validate `changeset` over the authorized `current` row and write it as `actor`: the
/// part of an actor update that follows the read and the rule check. `trashed` writes a
/// soft-deleted row (ADR 0052).
#[allow(clippy::too_many_arguments)]
async fn apply_update_to<R: Resource>(
    exec: &mut dyn toasty::Executor,
    sqlite: bool,
    out: Outbox<'_>,
    actor: &Actor,
    guard: Option<&ParentGuard>,
    id: R::Id,
    changeset: RawChangeset,
    current: &R,
    trashed: bool,
) -> Result<R> {
    if let Some(g) = guard {
        g.refuse_put::<R>(&changeset)?;
    }
    let finished = changeset.finish_update::<R>(hook_view(current));
    let refs = crate::references::unchanged_removed(write_refs::<R>(actor, &finished), current);
    let changes = finished.apply()?;
    if let Some(field) = R::owner_field()
        && changes.contains_key(field)
    {
        return Err(Error::forbidden(
            "the owner of a record cannot be reassigned",
        ));
    }
    crate::references::check_refs(exec, sqlite, actor, &refs).await?;
    crate::write::update::<R>(exec, out, id, &changes, None, trashed)
        .await
        .map_err(conflict_to_validation::<R>)
}

/// The client supplies the previous version as a precondition, never as a value to cast.
pub(crate) fn submitted_version<R: Resource>(
    params: &BTreeMap<String, String>,
) -> Result<Option<i64>> {
    let Some(name) = R::RUSH_LOCK_VERSION else {
        return Ok(None);
    };
    let version = params
        .get(name)
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| {
            Error::invalid(format!(
                "A positive integer is required for {name}. Reload the record and try again."
            ))
        })?;
    Ok(Some(version))
}

/// Compare only after locking and authorizing the row, before hooks or side effects.
pub(crate) fn check_version<R: Resource>(row: &R, expected: Option<i64>) -> Result<()> {
    if let Some(expected) = expected {
        let current = row.rush_lock_version().ok_or_else(|| {
            Error::internal("update_with_version requires a #[rush(lock_version)] column")
        })?;
        if expected != current {
            return Err(Error::conflict(
                "This record has changed. Reload it before saving your edits.",
            ));
        }
    }
    Ok(())
}

/// A write by key of a row that may be **soft-deleted**, as `actor`, on an open transaction:
/// shared by live and trashed scoped writes (ADR 0052). The row is locked first.
///
/// * the read scope hides it (`404`, the plain text: a hidden row stays hidden, a trashed
///   one is not told apart from a missing one);
/// * the update rule refuses it (`403`), the `#[policy(update)]` or the owner rule;
/// * a child must belong to the parent of the handle;
/// * the field rules, the hook, the references, the audit row and the change notice run.
///
/// `System`, and a child that is not actor-aware under its parent, write trusted.
pub(crate) async fn scoped_update<R: Resource>(
    tx: &mut crate::tx::TxRepo<'_>,
    actor: &Actor,
    under: Option<&ParentGuard>,
    id: R::Id,
    changeset: RawChangeset,
    trashed: bool,
    expected: Option<i64>,
) -> Result<R> {
    let changeset = crate::resource::drop_hidden_input::<R>(changeset, actor);
    let guard = crate::scope::child_guard::<R>(actor, under)?;
    if let Some(g) = guard {
        g.refuse_put::<R>(&changeset)?;
    }
    tx.ensure_registered::<R>()?;
    if crate::scope::trusted::<R>(actor, guard) {
        if guard.is_some() && !actor.is_system() {
            trusted_gate::<R>("writing")?;
        }
        if let Some(g) = guard {
            tx.lock_for_action::<R>(id).await?;
            g.verify::<R>(&mut tx.tx, tx.sqlite, id, trashed).await?;
        }
        return crate::trusted_as::update_in_tx::<R>(tx, actor, id, changeset, trashed, expected)
            .await;
    }
    admit_read::<R>()?;
    tx.lock_for_action::<R>(id).await?;
    if let Some(g) = guard {
        g.verify::<R>(&mut tx.tx, tx.sqlite, id, trashed).await?;
    }
    let current = if R::rush_policies().is_some() {
        crate::policy::check_member::<R>(
            &mut tx.tx,
            tx.sqlite,
            actor,
            crate::policy::Op::Update,
            id,
            trashed,
        )
        .await?
    } else {
        let current = if trashed {
            R::rush_get_trashed(&mut tx.tx, id).await?
        } else {
            R::rush_get(&mut tx.tx, id).await?
        }
        .ok_or_else(not_found::<R>)?;
        if let Some(g) = guard
            && !g.matches(&current)
        {
            return Err(not_found::<R>());
        }
        match R::rush_authorize(actor, Action::Update, Some(&current)) {
            Ok(()) => {}
            Err(e) if e.status_code() == 403 => return Err(not_found::<R>()),
            Err(e) => return Err(e),
        }
        current
    };
    check_version(&current, expected)?;
    let sqlite = tx.sqlite;
    let (exec, out) = tx.split();
    apply_update_to::<R>(
        exec, sqlite, out, actor, guard, id, changeset, &current, trashed,
    )
    .await
}

/// [`Repo::with_trashed`]: reads and writes by key that reach a **soft-deleted** row on
/// purpose (ADR 0052). The trusted form: no actor scope applies. A write runs in its own
/// transaction, with the hook, the field rules, the audit row and the change notice of any
/// write. To decide on the stored row, lock it in a transaction:
/// [`TxRepo::with_trashed`](crate::TxRepo::with_trashed).
#[derive(Clone, Copy)]
pub struct TrashedRepo<'a> {
    repo: &'a Repo,
}

impl TrashedRepo<'_> {
    /// [`Repo::fetch`], a soft-deleted row included.
    pub async fn fetch<R: Resource>(&self, id: R::Id) -> Result<Option<R>> {
        self.repo.ensure_registered::<R>()?;
        let mut conn = self.repo.connection().await?;
        R::rush_get_trashed(&mut conn, id).await
    }

    /// [`fetch`](Self::fetch) or `404`.
    pub async fn fetch_or_404<R: Resource>(&self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// [`Repo::update_with`] of a row that may be soft-deleted. The row stays soft-deleted:
    /// call [`Repo::restore`] to bring it back. One transaction; the row is locked first
    /// when `R` has a hook or is audited, as for a live row.
    pub async fn update_with<R: Resource>(&self, id: R::Id, changeset: Changeset<R>) -> Result<R> {
        self.repo.ensure_registered::<R>()?;
        self.repo
            .transaction(async |tx| tx.with_trashed().update_with::<R>(id, changeset).await)
            .await
    }
}

impl Repo {
    /// Reads and writes by key that reach a **soft-deleted** row on purpose: see
    /// [`TrashedRepo`]. Every other verb of the repo still hides a soft-deleted row.
    pub fn with_trashed(&self) -> TrashedRepo<'_> {
        TrashedRepo { repo: self }
    }
}

/// [`ActorRepo::with_trashed`]: a read and a write by key of a **soft-deleted** row, as the
/// actor (ADR 0052). The same rules judge the row as for a live one: the read scope
/// (`#[policy(read)]`, else the owner rule) hides it, the update rule (`#[policy(update)]`,
/// else the owner rule) refuses it, a child must belong to the parent of the handle. A row
/// the actor cannot read is the plain `404`.
pub struct TrashedActorRepo<'a, 'r> {
    actor_repo: &'r ActorRepo<'a>,
}

impl TrashedActorRepo<'_, '_> {
    /// The row `id`, soft-deleted or not, if the actor may read it. Else `None`.
    pub async fn fetch<R: Resource>(&self, id: R::Id) -> Result<Option<R>> {
        self.actor_repo
            .query::<R>()?
            .with_trashed()
            .filter_dyn(crate::policy::key_node::<R>(id)?)
            .first()
            .await
    }

    /// [`fetch`](Self::fetch) or `404`.
    pub async fn fetch_or_404<R: Resource>(&self, id: R::Id) -> Result<R> {
        self.fetch::<R>(id).await?.ok_or_else(not_found::<R>)
    }

    /// [`ActorRepo::update_with`] of a row that may be soft-deleted, in one transaction with
    /// the row locked. The row stays soft-deleted. A `put` of the owner column is `403`, as
    /// for a live row.
    pub async fn update_with<R: Resource>(&self, id: R::Id, changeset: Changeset<R>) -> Result<R> {
        let repo = self.actor_repo;
        repo.repo.ensure_registered::<R>()?;
        let actor = repo.actor;
        let under = repo.under.clone();
        repo.repo
            .transaction_as(actor, async |tx| {
                scoped_update::<R>(
                    tx,
                    &actor,
                    under.as_ref(),
                    id,
                    changeset.into_raw(),
                    true,
                    None,
                )
                .await
            })
            .await
    }
}

impl<'a> ActorRepo<'a> {
    /// A read and a write by key of a **soft-deleted** row, as this actor: see
    /// [`TrashedActorRepo`].
    pub fn with_trashed(&self) -> TrashedActorRepo<'a, '_> {
        TrashedActorRepo { actor_repo: self }
    }
}

/// The stored row's values for the validation hook's merged view on an update (see
/// [`Changeset::get`]); `None`, without a query, for a resource with no hook. A
/// missing row is the update's own `404`.
pub(crate) async fn stored_view<R: Resource>(
    exec: &mut dyn toasty::Executor,
    id: R::Id,
    trashed: bool,
) -> Result<Option<crate::Changes>> {
    if R::RUSH_VALIDATE.is_none() {
        return Ok(None);
    }
    let row = if trashed {
        R::rush_get_trashed(exec, id).await?
    } else {
        R::rush_get(exec, id).await?
    };
    match row {
        Some(row) => Ok(Some(row.rush_current_values())),
        None => Err(missing_row::<R>(exec, id).await),
    }
}

/// The `404` of a trusted write that finds no live row `id`. The text is always the plain
/// "Product not found": an action body can pass this error to a client that chose the id,
/// so the text must not tell that a hidden row exists. When the row exists but is
/// soft-deleted, a `warn` log line says so and names the way to write it on purpose
/// (`with_trashed()`), for the developer only.
pub(crate) async fn missing_row<R: Resource>(exec: &mut dyn toasty::Executor, id: R::Id) -> Error {
    if R::soft_delete_field().is_some()
        && matches!(R::rush_get_trashed(exec, id).await, Ok(Some(_)))
    {
        tracing::warn!(
            target: "onrush::orm",
            resource = R::resource_schema().name,
            "a write found no live row: the row is soft-deleted; write it with `with_trashed()`"
        );
    }
    not_found::<R>()
}

/// What an actor update applies: raw params or a pre-built changeset.
enum ActorUpdate<'a> {
    Params(&'a BTreeMap<String, String>),
    Changeset(RawChangeset),
}

/// [`stored_view`] for a row the caller already loaded.
pub(crate) fn hook_view<R: Resource>(row: &R) -> Option<crate::Changes> {
    R::RUSH_VALIDATE
        .is_some()
        .then(|| row.rush_current_values())
}

/// A 404 naming the resource from its [`ResourceSchema`](crate::ResourceSchema) (not
/// the fragile, unspecified `std::any::type_name`, which can emit generic
/// angle-brackets or a mangled path).
pub(crate) fn not_found<R: Resource>() -> Error {
    Error::not_found(format!("{} not found", R::resource_schema().name))
}

/// Rewrite a unique-violation conflict (`409`) into a **field-keyed validation
/// error** when the resource's uniqueness shape makes the field unambiguous —
/// exactly one declared identity covering exactly one column (e.g. a single
/// `#[unique] email`). The duplicate then renders like any other validation
/// failure ("has already been taken" on the field, key `taken`) instead of a bare
/// conflict page, and the generated controllers' `Err(Error::Validation)` arm
/// re-renders the form. Ambiguous shapes — several identities, or a composite
/// one — keep the `409` (we can't know which field to blame without parsing
/// backend-specific driver strings).
pub(crate) fn conflict_to_validation<R: Resource>(e: Error) -> Error {
    if e.status_code() != 409 {
        return e;
    }
    let identities = R::resource_schema().identities;
    if let [identity] = identities
        && let [field] = identity.fields
    {
        let mut errors = onrush_core::error::ValidationErrors::new();
        errors.add_keyed(*field, "taken", vec![], "has already been taken");
        return Error::Validation(errors);
    }
    e
}

/// Whether an owner value a changeset put is the same id as the actor's `stamp`. A `Uuid`
/// stamp also accepts the uuid as text (any form `Uuid::from_str` takes), because a
/// changeset built from request data carries text; an integer stamp keeps accepting only
/// the same `Value::Int`, as before.
/// The value a create stamps into `R`'s owner column: the actor's id in the column's own kind.
/// A missing user is a `401`, and so is a kind mismatch.
pub(crate) fn owner_stamp_for<R: Resource>(actor: &Actor) -> Result<Value> {
    R::rush_owner_value(
        actor
            .user_any_id()
            .ok_or_else(|| Error::unauthorized("authentication required"))?,
    )
}

/// The one create preparation every actor-scoped create shares (`ActorRepo::create_with` and a
/// collection action's insert): the parent stamp, then (unless `trusted`) the read-gate and the
/// create pre-check, the create finisher (mass-assignment guard, per-field rules, hook), and the
/// owner stamp (a `put` of another owner is `403`). Returns the changes to insert and whether
/// the inserted row must still pass the create policy (`false` for a trusted write).
pub(crate) fn prepare_create<R: Resource>(
    actor: &Actor,
    refs_by: &Actor,
    trusted: bool,
    guard: Option<&ParentGuard>,
    changeset: RawChangeset,
) -> Result<(Changes, bool, Vec<crate::references::RefCheck>)> {
    let changeset = match guard {
        Some(g) => g.stamp::<R>(changeset)?,
        None => changeset,
    };
    if trusted {
        let finished = changeset.finish_create::<R>();
        let refs = write_refs::<R>(refs_by, &finished);
        let changes = finished.apply()?;
        require_owner_present::<R>(&changes)?;
        return Ok((changes, false, refs));
    }
    admit_read::<R>()?;
    crate::policy::precheck_create::<R>(actor)?;
    let finished = changeset.finish_create::<R>();
    let refs = write_refs::<R>(refs_by, &finished);
    let mut changes = finished.apply()?;
    if let Some(field) = R::owner_field() {
        // The stamp is the actor's id in the owner column's own kind (a kind mismatch is a
        // 401 here, before anything is compared).
        let stamp = owner_stamp_for::<R>(actor)?;
        match changes.get(field) {
            None => {}
            Some(put) if owner_put_matches(put, &stamp) => {}
            Some(_) => {
                return Err(Error::forbidden(
                    "the owner column is set from the actor and cannot be assigned",
                ));
            }
        }
        changes.insert(field.to_string(), stamp);
    }
    Ok((changes, true, refs))
}

/// The client references of a finished changeset that `actor` writes, for the reference check
/// (ADR 0015). `System` has none: its writes are trusted.
pub(crate) fn write_refs<R: Resource>(
    actor: &Actor,
    changeset: &RawChangeset,
) -> Vec<crate::references::RefCheck> {
    if actor.is_system() {
        return Vec::new();
    }
    crate::references::client_refs::<R>(changeset)
}

/// Insert `changes` outside any caller transaction. A plain insert is one autocommit statement.
/// A resource with `#[rush(sequence)]` or `#[rush(audited)]` runs in a transaction of its own:
/// the counter (or the audit row) and the insert commit together, so a failed insert hands no
/// number out.
pub(crate) async fn autocommit_create<R: Resource>(repo: &Repo, changes: &Changes) -> Result<R> {
    if R::rush_sequence().is_none() && !R::RUSH_AUDITED && !crate::invariant::guarded::<R>() {
        let (mut conn, _permit) = repo.write_connection().await?;
        return crate::write::create::<R>(&mut conn, Outbox::now(&repo.changes), changes, None)
            .await
            .map_err(conflict_to_validation::<R>);
    }
    repo.transaction(async |tx| {
        let (exec, out) = tx.split();
        crate::write::create::<R>(exec, out, changes, None)
            .await
            .map_err(conflict_to_validation::<R>)
    })
    .await
}

/// Create `changeset` as `actor` inside an open transaction: [`prepare_create`], the insert, and
/// (for a non-trusted write) the create policy against the inserted row, which the caller's
/// rollback undoes on a miss. `actor` is the effective actor (`System` for a trusted write).
/// `refs_by` is the actor whose client keys are checked (ADR 0015).
pub(crate) async fn create_in_tx_as<R: Resource>(
    tx: &mut crate::tx::TxRepo<'_>,
    actor: &Actor,
    refs_by: &Actor,
    guard: Option<&ParentGuard>,
    changeset: RawChangeset,
    action: Option<&'static str>,
) -> Result<R> {
    let (changes, checked, refs) =
        prepare_create::<R>(actor, refs_by, actor.is_system(), guard, changeset)?;
    crate::references::check_refs(&mut tx.tx, tx.sqlite, refs_by, &refs).await?;
    if checked {
        crate::policy::lock_parent_for_create::<R>(tx, &changes).await?;
    }
    let (exec, out) = tx.split();
    let created = crate::write::create::<R>(exec, out, &changes, action)
        .await
        .map_err(conflict_to_validation::<R>)?;
    if checked {
        crate::policy::check_created(&mut tx.tx, tx.sqlite, actor, &created).await?;
    }
    Ok(created)
}

fn owner_put_matches(put: &Value, stamp: &Value) -> bool {
    match (put, stamp) {
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Uuid(a), Value::Uuid(b)) => a == b,
        (Value::Text(t), Value::Uuid(b)) => {
            t.parse::<onrush_core::uuid::Uuid>().is_ok_and(|a| a == *b)
        }
        _ => false,
    }
}

/// Guard the *trusted* (non-actor) create paths: an actor-owned resource whose owner column
/// wasn't set would otherwise fail with an opaque NOT NULL violation (an internal 500). Turn
/// that into a clear, actionable client error. The owner is normally stamped by
/// [`ActorRepo::create`]; on the plain repo, supply it via `create_with` or use `as_actor`.
pub(crate) fn require_owner_present<R: Resource>(changes: &crate::resource::Changes) -> Result<()> {
    if let Some(field) = R::owner_field()
        && !changes.contains_key(field)
    {
        return Err(Error::bad_request(format!(
            "`{}` is actor-owned: create it via `repo.as_actor(actor)`, or set `{field}` \
                 explicitly with `create_with`",
            R::resource_schema().name
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A foreign-key violation the pre-check missed (a row that appeared since) still reads as
    /// a conflict on a delete, and never carries driver text. On an insert it stays a 400.
    #[test]
    fn a_foreign_key_violation_is_a_conflict_only_in_delete_context() {
        let raw = toasty::Error::from_args(format_args!(
            "FOREIGN KEY constraint failed: fk_loose.author_id"
        ));
        let insert = map_toasty_err(raw);
        assert_eq!(insert.status_code(), 400);
        let delete = fk_delete_conflict(insert);
        assert_eq!(delete.status_code(), 409);
        assert_eq!(
            delete.public_detail().unwrap(),
            "these rows are still used by other records"
        );
        assert_eq!(
            fk_delete_conflict(Error::bad_request("x")).status_code(),
            400
        );
    }

    #[test]
    fn a_deadlock_or_serialization_failure_is_a_retryable_503() {
        for raw in [
            "deadlock detected",
            "could not serialize access due to concurrent update",
        ] {
            let err = map_toasty_err(toasty::Error::from_args(format_args!("db error: {raw}")));
            assert!(
                matches!(err, Error::ServiceUnavailable(_)),
                "{raw}: {err:?}"
            );
        }
    }

    #[test]
    fn pool_wait_is_five_seconds_by_default_and_zero_means_unbounded() {
        assert_eq!(pool_wait(None), Some(DEFAULT_POOL_WAIT));
        assert_eq!(pool_wait(Some(Duration::ZERO)), None);
        assert_eq!(
            pool_wait(Some(Duration::from_secs(2))),
            Some(Duration::from_secs(2))
        );
    }

    /// A synthetic Toasty driver error carrying `msg` — the shape `map_toasty_err`
    /// classifies on (real constraint violations arrive as driver errors).
    fn driver_err(msg: &str) -> toasty::Error {
        toasty::Error::driver_operation_failed(std::io::Error::other(msg.to_string()))
    }

    #[test]
    fn unique_violation_maps_to_generic_409() {
        let e = map_toasty_err(driver_err("UNIQUE constraint failed: users.email"));
        assert_eq!(e.status_code(), 409);
        assert!(e.is_public());
        let msg = e.to_string();
        // Neither the column/table nor the raw driver text leaks.
        assert!(!msg.contains("users") && !msg.contains("email") && !msg.contains("UNIQUE"));
    }

    #[test]
    fn duplicate_entry_maps_to_409() {
        // MySQL/Postgres phrasings.
        assert_eq!(
            map_toasty_err(driver_err("Duplicate entry 'x' for key 'idx'")).status_code(),
            409
        );
        assert_eq!(
            map_toasty_err(driver_err(
                "duplicate key value violates unique constraint \"u\""
            ))
            .status_code(),
            409
        );
    }

    #[test]
    fn foreign_key_violation_maps_to_400_not_409() {
        let e = map_toasty_err(driver_err("FOREIGN KEY constraint failed"));
        assert_eq!(e.status_code(), 400); // a relationship error, not a conflict
        assert!(e.is_public());
    }

    #[test]
    fn not_null_and_check_are_not_conflicts() {
        // These also say "constraint" but must not be classified as 409.
        assert_eq!(
            map_toasty_err(driver_err("NOT NULL constraint failed: posts.title")).status_code(),
            500
        );
        assert_eq!(
            map_toasty_err(driver_err("CHECK constraint failed: age_positive")).status_code(),
            500
        );
    }

    #[test]
    fn schema_mismatch_errors_carry_remediation_hints() {
        // The classic lifecycle failures, across backend phrasings, all get the hint.
        for msg in [
            "no such table: posts",                      // sqlite, missing table
            "table posts has no column named subtitle",  // sqlite, drifted insert
            "no such column: subtitle",                  // sqlite, drifted select
            "relation \"posts\" does not exist",         // postgres, missing table
            "column \"subtitle\" does not exist",        // postgres, drifted
            "Unknown column 'subtitle' in 'field list'", // mysql, drifted
            "Table 'app.posts' doesn't exist",           // mysql, missing table
        ] {
            let e = map_toasty_err(driver_err(msg));
            assert_eq!(e.status_code(), 500, "{msg}");
            assert!(!e.is_public(), "{msg}"); // raw detail stays server-side
            let text = e.to_string();
            assert!(
                text.contains("sync_schema"),
                "missing hint for: {msg} → {text}"
            );
        }
    }

    #[test]
    fn unknown_error_is_non_public_500() {
        let e = map_toasty_err(driver_err("the disk caught fire"));
        assert_eq!(e.status_code(), 500);
        assert!(!e.is_public()); // raw detail stays server-side
        // …and gets no schema hint (it isn't a schema problem).
        assert!(!e.to_string().contains("sync_schema"));
    }

    #[test]
    fn schema_drift_errors_point_at_the_migration_workflow() {
        // A drifted column: the boot self-check names the column AND the data-preserving
        // fix (`rush db diff`/`migrate`), not just a raw ALTER TABLE.
        let col = missing_column_error("posts", "subtitle", false);
        let msg = col.to_string();
        assert!(msg.contains("posts") && msg.contains("subtitle"), "{msg}");
        assert!(
            msg.contains("rush db diff") && msg.contains("rush db migrate"),
            "{msg}"
        );
        assert!(!col.is_public()); // a server-side boot diagnostic, never shown to clients

        // A ledger app opens with the migration commands, not with `sync_schema`.
        let managed = missing_column_error("posts", "subtitle", true).to_string();
        assert!(
            managed.contains("managed by migrations")
                && managed.contains("rush db diff add_subtitle"),
            "{managed}"
        );
        assert!(!managed.contains("sync_schema"), "{managed}");

        // A newly-added table that sync_schema couldn't create points at the same fix.
        // R9-11: with a migrations ledger, a missing table names the CLI, not the library call.
        let managed = missing_table_error("scratches", SchemaCheck::Standalone, true).to_string();
        assert!(
            managed.contains("rush db diff add_scratches") && managed.contains("rush db migrate"),
            "{managed}"
        );
        assert!(
            !managed.contains("onrush::orm::migrations::migrate"),
            "{managed}"
        );
        let plain = missing_table_error("scratches", SchemaCheck::Standalone, false).to_string();
        assert!(plain.contains("sync_schema"), "{plain}");

        let tbl = missing_table_error("comments", SchemaCheck::AfterSync, false);
        let m = tbl.to_string();
        assert!(m.contains("comments"), "{m}");
        assert!(
            m.contains("rush db diff") && m.contains("rush db migrate"),
            "{m}"
        );

        // The runtime fallback (map_toasty_err) keeps its `sync_schema` hint and now also
        // names the migration commands.
        let runtime = map_toasty_err(driver_err("no such column: subtitle"));
        let r = runtime.to_string();
        assert!(
            r.contains("sync_schema") && r.contains("rush db migrate"),
            "{r}"
        );
    }

    #[test]
    fn missing_index_error_names_the_index_and_the_migration_workflow() {
        let index = db::Index {
            id: db::IndexId {
                table: db::TableId(0),
                index: 1,
            },
            name: "index_posts_by_slug".to_string(),
            on: db::TableId(0),
            columns: Vec::new(),
            unique: true,
            primary_key: false,
        };
        let e = missing_index_error("posts", &index, &["slug".to_string()], false);
        assert_eq!(e.status_code(), 500);
        assert!(!e.is_public()); // a server-side boot diagnostic, never shown to clients
        let msg = e.to_string();
        assert!(
            msg.contains("posts") && msg.contains("index_posts_by_slug") && msg.contains("`slug`"),
            "{msg}"
        );
        // A missing unique index is a data-integrity hole — say so.
        assert!(
            msg.contains("unique index") && msg.contains("duplicate"),
            "{msg}"
        );
        assert!(
            msg.contains("rush db diff") && msg.contains("rush db migrate"),
            "{msg}"
        );

        // The non-unique variant drops the duplicate warning but keeps the fix.
        let plain = db::Index {
            unique: false,
            ..index
        };
        let msg = missing_index_error("posts", &plain, &["slug".to_string()], false).to_string();
        let managed = missing_index_error("posts", &plain, &["slug".to_string()], true).to_string();
        assert!(
            managed.contains("managed by migrations") && !managed.contains("sync_schema"),
            "{managed}"
        );
        assert!(!msg.contains("duplicate"), "{msg}");
        assert!(msg.contains("rush db diff"), "{msg}");
    }

    #[test]
    fn index_satisfied_compares_columns_and_uniqueness() {
        let cols = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let live = vec![
            LiveIndex {
                unique: true,
                columns: cols(&["slug"]),
            },
            LiveIndex {
                unique: false,
                columns: cols(&["a", "b"]),
            },
        ];
        // Same columns, at-least-as-strict uniqueness.
        assert!(index_satisfied(Some(&live), &cols(&["slug"]), true));
        // A live unique index satisfies a declared non-unique one…
        assert!(index_satisfied(Some(&live), &cols(&["slug"]), false));
        // …but a live non-unique index never satisfies a declared unique one.
        assert!(!index_satisfied(Some(&live), &cols(&["a", "b"]), true));
        assert!(index_satisfied(Some(&live), &cols(&["a", "b"]), false));
        // Column order is irrelevant — a same-set index (e.g. one a DBA created as
        // UNIQUE(b, a)) satisfies the declaration; drift detection must not abort
        // a healthy deployment over index column order.
        assert!(index_satisfied(Some(&live), &cols(&["b", "a"]), false));
        // A same-length but different column set does not satisfy.
        assert!(!index_satisfied(Some(&live), &cols(&["a", "c"]), false));
        // No live indexes at all.
        assert!(!index_satisfied(None, &cols(&["slug"]), true));
    }

    #[test]
    fn a_missing_postgres_driver_is_a_named_error() {
        let e = missing_driver(
            "postgres://u@h/db",
            "unsupported feature: `postgresql` feature not enabled",
        )
        .to_string();
        assert!(e.contains("`postgres` feature of onrush"), "{e}");
        assert!(e.contains("cargo run --features postgres"), "{e}");
        // The tests that skip on a build without the driver look for this text.
        assert!(e.contains("feature not enabled"), "{e}");
        let other = missing_driver("mysql://h/db", "`mysql` feature not enabled").to_string();
        assert!(!other.contains("`postgres` feature of onrush"), "{other}");
    }
}
