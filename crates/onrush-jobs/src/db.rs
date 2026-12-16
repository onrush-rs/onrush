//! Raw SQL plumbing for the jobs table: shielded execution + busy retry.
//!
//! Two realities shape this module:
//!
//! 1. **The one wrong-setup case a user can actually hit** is calling a jobs
//!    tool before `onrush_jobs::sync_schema` ever ran, so the `onrush_jobs`
//!    table doesn't exist yet. Every statement here still runs inside a
//!    `tokio::spawn` shield — the same pattern `onrush-orm::migrations` uses —
//!    as a defense against a genuine driver panic surfacing as a bare
//!    `rx.await.unwrap()` panic; but as of Toasty 0.8 (`toasty-driver-sqlite`
//!    now propagates a missing-table failure as an ordinary `Err` instead of
//!    panicking the connection task, see its changelog), the missing-table
//!    case itself arrives as a normal error. [`unshield`] pattern-matches that
//!    error text (`no such table` / Postgres's `relation … does not exist`)
//!    and turns it into an actionable [`Error`] naming `onrush_jobs::sync_schema`
//!    either way — whichever path an error actually takes in.
//!
//! 2. **SQLite has one writer.** Two runners (or a runner plus the serving app)
//!    on a file-backed database will sporadically hit `database is locked`; that
//!    is business as usual for a polling job queue, so transient lock errors are
//!    retried with a short jittered backoff before being reported.
//!
//! 3. **The write gate.** On SQLite the driver waits for a held lock by blocking its thread.
//!    `Repo::transaction` therefore queues its writers on an async gate, and the job
//!    transaction of a worker needs a runtime thread to finish. A statement here that took
//!    the lock without the gate would block the runtime threads in the busy handler while the
//!    gated transaction waits for a thread: a stall of the whole busy timeout. So every write
//!    ([`execute`], [`query_write`]) takes `Repo::write_permit` first. Reads skip the gate.

use std::time::Duration;

use onrush_core::{Context, Error, Result};
use onrush_orm::Repo;
use onrush_orm::toasty;
use toasty::stmt::{Type, Value};

// The jobs table is in the migrations of an app that adopts them (`rush db baseline` and
// `rush db diff` read this entry), and `Repo::sync_schema` creates it. The linker keeps the
// entry in every app that links this crate (the `jobs` feature).
onrush_orm::inventory::submit! {
    onrush_orm::FrameworkTable {
        name: crate::schema::TABLE,
        statements: |backend| match backend {
            onrush_orm::SqlBackend::Sqlite => {
                crate::schema::schema_statements(crate::schema::Backend::Sqlite)
            }
            onrush_orm::SqlBackend::Postgres => {
                crate::schema::schema_statements(crate::schema::Backend::Postgres)
            }
            _ => Vec::new(),
        },
    }
}

/// How many times a statement is retried when SQLite reports the database
/// locked, and the jittered pause between tries. Worst case ≈ 25 × 30ms < 1s.
const BUSY_RETRIES: u32 = 25;
const BUSY_PAUSE_MS: (u64, u64) = (5, 30);

/// A bind parameter. The enum (rather than `toasty::stmt::Value` directly)
/// exists so a statement can be **rebuilt** for each busy retry — Toasty's
/// builders are consumed by `exec`.
#[derive(Debug, Clone)]
pub(crate) enum Bind {
    Text(String),
    I64(i64),
    /// A SQL `NULL` typed as TEXT (Toasty can't infer a type for a bare null).
    NullText,
}

impl Bind {
    fn apply_to_statement(self, stmt: toasty::sql::Statement) -> toasty::sql::Statement {
        match self {
            Bind::Text(s) => stmt.bind(s),
            Bind::I64(n) => stmt.bind(n),
            Bind::NullText => stmt.bind_typed(Value::Null, toasty::schema::db::Type::Text),
        }
    }

    fn apply_to_query(self, query: toasty::sql::Query) -> toasty::sql::Query {
        match self {
            Bind::Text(s) => query.bind(s),
            Bind::I64(n) => query.bind(n),
            Bind::NullText => query.bind_typed(Value::Null, toasty::schema::db::Type::Text),
        }
    }
}

/// The current instant, by the clock of the repo, as the fixed-width RFC 3339 UTC string stored in every
/// timestamp column ("2026-06-10T12:34:56.123456Z"). Fixed width + UTC means
/// lexicographic order is chronological order, so SQL can compare timestamps as
/// plain TEXT on both backends.
pub(crate) fn now_ts(repo: &onrush_orm::Repo) -> String {
    ts(repo.clock().timestamp())
}

/// Format any instant the way [`now_ts`] does.
pub(crate) fn ts(at: jiff::Timestamp) -> String {
    // `%6f` is exactly six fractional digits, truncated (never rounded).
    at.strftime("%Y-%m-%dT%H:%M:%S.%6fZ").to_string()
}

/// Execute a statement (no result rows), returning the affected-row count.
/// Shielded + busy-retried as described in the module docs. It runs behind the SQLite write
/// gate of the repo (module docs, point 3).
pub(crate) async fn execute(repo: &Repo, sql: &str, binds: &[Bind]) -> Result<u64> {
    retry_busy(|| async {
        let permit = repo.write_permit().await?;
        let conn = connection(repo).await?;
        let sql = sql.to_string();
        let binds = binds.to_vec();
        let task = tokio::spawn(async move {
            let mut conn = conn;
            let mut stmt = toasty::sql::statement(sql);
            for bind in binds {
                stmt = bind.apply_to_statement(stmt);
            }
            stmt.exec(&mut conn).await
        });
        let done = task.await;
        drop(permit);
        unshield(done)
    })
    .await
}

/// How many times the outcome of a job that ran (complete, retry, discard) waits for the
/// write gate again after a timed-out wait. A lost outcome leaves the row `running` until the
/// reaper runs the job again, so it waits longer than a plain write: about two minutes at
/// the default `write_wait` of 15 s, the budget that the busy retries had before the gate.
const OUTCOME_GATE_RETRIES: u32 = 8;

/// [`execute`] for the outcome of a job that ran: a timed-out wait on the write gate (a
/// `503`) is tried again, up to [`OUTCOME_GATE_RETRIES`] times. A long transaction of the app
/// therefore does not make the runner run a finished job a second time.
pub(crate) async fn execute_outcome(repo: &Repo, sql: &str, binds: &[Bind]) -> Result<u64> {
    let mut tries = 0;
    loop {
        match execute(repo, sql, binds).await {
            Err(Error::ServiceUnavailable(reason)) if tries < OUTCOME_GATE_RETRIES => {
                tries += 1;
                tracing::warn!(%reason, tries, "job outcome waits for the SQLite write gate again");
            }
            other => return other,
        }
    }
}

/// Execute a read query (rows back, decoded with `types`). Shielded + busy-retried.
pub(crate) async fn query(
    repo: &Repo,
    sql: &str,
    binds: &[Bind],
    types: Vec<Type>,
) -> Result<Vec<Value>> {
    query_inner(repo, sql, binds, types, false).await
}

/// Execute a statement that writes and returns rows (`INSERT … RETURNING`, the claim):
/// [`query`] behind the SQLite write gate of the repo (module docs, point 3).
pub(crate) async fn query_write(
    repo: &Repo,
    sql: &str,
    binds: &[Bind],
    types: Vec<Type>,
) -> Result<Vec<Value>> {
    query_inner(repo, sql, binds, types, true).await
}

async fn query_inner(
    repo: &Repo,
    sql: &str,
    binds: &[Bind],
    types: Vec<Type>,
    write: bool,
) -> Result<Vec<Value>> {
    retry_busy(|| async {
        let permit = if write {
            Some(repo.write_permit().await?)
        } else {
            None
        };
        let conn = connection(repo).await?;
        let sql = sql.to_string();
        let binds = binds.to_vec();
        let types = types.clone();
        let task = tokio::spawn(async move {
            let mut conn = conn;
            let mut query = toasty::sql::query(sql).column_types(types);
            for bind in binds {
                query = bind.apply_to_query(query);
            }
            query.exec(&mut conn).await
        });
        let done = task.await;
        drop(permit);
        unshield(done)
    })
    .await
}

async fn connection(repo: &Repo) -> Result<toasty::db::Connection> {
    repo.db()
        .connection()
        .await
        .context("could not acquire a database connection")
}

/// Collapse the spawn shield: a clean result passes through; a missing-table
/// error (however it arrives — an ordinary `Err`, or a driver panic caught by
/// the shield) becomes an error that names the actual fix, not an opaque
/// database error.
fn unshield<T>(
    joined: std::result::Result<toasty::Result<T>, tokio::task::JoinError>,
) -> Result<T> {
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(map_db_error(&e)),
        Err(join_err) => {
            let detail = if join_err.is_panic() {
                let panic = join_err.into_panic();
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "the database connection panicked".to_string())
            } else {
                join_err.to_string()
            };
            // Unlike the branch above, a bare task panic was never pattern-matched
            // to confirm a missing table — it's the most likely cause historically
            // (see the module docs), but stay hedged rather than assert it.
            Err(Error::internal(format!(
                "the database connection failed while running jobs SQL — this usually \
                 means the `onrush_jobs` table is missing; call \
                 `onrush_jobs::sync_schema(&repo)` once at boot, after connecting \
                 (detail: {detail})"
            )))
        }
    }
}

/// Turn a driver error into an [`Error`]; a missing table names the fix.
fn map_db_error(e: &toasty::Error) -> Error {
    // The error text was actually pattern-matched, so this diagnosis is
    // confirmed, not a guess — state it plainly.
    let text = e.to_string();
    if is_missing_table(&text) {
        Error::internal(format!(
            "the `onrush_jobs` table is missing; call \
             `onrush_jobs::sync_schema(&repo)` once at boot, after connecting. An app with \
             migrations runs `rush db diff add_extension_tables` and `rush db migrate` instead \
             (detail: {text})"
        ))
    } else {
        Error::internal(format!("jobs database error: {text}"))
    }
}

/// Run a query on a caller-supplied executor: an open transaction. No spawn shield and no
/// busy retry: the transaction already holds its lock, and its connection cannot move.
pub(crate) async fn query_on(
    executor: &mut dyn toasty::Executor,
    sql: &str,
    binds: &[Bind],
    types: Vec<Type>,
) -> Result<Vec<Value>> {
    let mut query = toasty::sql::query(sql.to_string()).column_types(types);
    for bind in binds.iter().cloned() {
        query = bind.apply_to_query(query);
    }
    query.exec(executor).await.map_err(|e| map_db_error(&e))
}

/// Whether an error text indicates the `onrush_jobs` table doesn't exist —
/// SQLite's `no such table` and Postgres's `relation "…" does not exist`.
fn is_missing_table(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("no such table") || (text.contains("relation") && text.contains("does not exist"))
}

/// Run `attempt` until it succeeds, the error is non-transient, or the busy
/// budget is exhausted. Only SQLite lock contention is treated as transient.
async fn retry_busy<T, F, Fut>(attempt: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut tries = 0;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(e) if tries < BUSY_RETRIES && is_busy(&e) => {
                tries += 1;
                tracing::trace!(error = %e, tries, "jobs database busy; retrying");
                tokio::time::sleep(busy_pause()).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether an error is SQLite lock contention (transient by design).
fn is_busy(e: &Error) -> bool {
    // The wait on the write gate timed out: the caller waited long enough already.
    if matches!(e, Error::ServiceUnavailable(_)) {
        return false;
    }
    let text = e.to_string().to_ascii_lowercase();
    text.contains("database is locked")
        || text.contains("database table is locked")
        || text.contains("database is busy")
}

fn busy_pause() -> Duration {
    use rand::RngExt;
    Duration::from_millis(rand::rng().random_range(BUSY_PAUSE_MS.0..=BUSY_PAUSE_MS.1))
}

// ---------------------------------------------------------------------------
// Row decoding
// ---------------------------------------------------------------------------

/// Split a result row into its column values. Raw-SQL rows arrive as
/// `Value::Record`; a single-column row may arrive bare.
pub(crate) fn record_fields(row: Value) -> Vec<Value> {
    match row {
        Value::Record(record) => record.into_iter().collect(),
        other => vec![other],
    }
}

/// Pull a `TEXT` column out of a decoded row field.
pub(crate) fn field_string(value: Value, column: &str) -> Result<String> {
    match value {
        Value::String(s) => Ok(s),
        other => Err(Error::internal(format!(
            "jobs row column `{column}` was not a string: {other:?}"
        ))),
    }
}

/// Pull a nullable `TEXT` column out of a decoded row field.
pub(crate) fn field_string_opt(value: Value, column: &str) -> Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        other => Err(Error::internal(format!(
            "jobs row column `{column}` was not a string or NULL: {other:?}"
        ))),
    }
}

/// Pull an integer column out of a decoded row field.
pub(crate) fn field_i64(value: Value, column: &str) -> Result<i64> {
    value
        .to_i64()
        .ok_or_else(|| Error::internal(format!("jobs row column `{column}` was not an integer")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test adapter: the instant as (unix seconds, nanoseconds) -> stored text.
    fn ts_unix(secs: i64, nanos: u32) -> String {
        ts(jiff::Timestamp::new(secs, i32::try_from(nanos).unwrap()).unwrap())
    }

    #[test]
    fn pin_stored_timestamp_text_is_fixed_width_micros_utc() {
        for (secs, nanos, expected) in [
            (0, 0, "1970-01-01T00:00:00.000000Z"),
            (1_700_000_000, 0, "2023-11-14T22:13:20.000000Z"),
            (1_700_000_000, 1_000, "2023-11-14T22:13:20.000001Z"),
            (1_700_000_000, 123_456_000, "2023-11-14T22:13:20.123456Z"),
            // Sub-microsecond digits are truncated, never rounded.
            (1_700_000_000, 999_999_999, "2023-11-14T22:13:20.999999Z"),
            (1_700_000_000, 1, "2023-11-14T22:13:20.000000Z"),
            (1_709_164_799, 500_000_000, "2024-02-28T23:59:59.500000Z"),
            (4_102_444_799, 1_000, "2099-12-31T23:59:59.000001Z"),
        ] {
            assert_eq!(ts_unix(secs, nanos), expected, "ts at {secs}.{nanos:09}");
        }
        // Lexicographic order is chronological order (the column contract).
        assert!(ts_unix(1_700_000_000, 999_000) < ts_unix(1_700_000_001, 0));
    }

    #[test]
    fn busy_detection_matches_sqlite_phrasings() {
        assert!(is_busy(&Error::internal(
            "jobs database error: database is locked"
        )));
        assert!(is_busy(&Error::internal("Database Is Locked"))); // case-insensitive
        assert!(is_busy(&Error::internal(
            "database table is locked: onrush_jobs"
        )));
        assert!(!is_busy(&Error::internal("no such table: onrush_jobs")));
        assert!(!is_busy(&Error::internal(
            "UNIQUE constraint failed: onrush_jobs.unique_key"
        )));
        // A timed-out wait on the write gate already waited `write_wait`: no retry, even
        // though its text says "busy".
        assert!(!is_busy(&Error::ServiceUnavailable(
            "the database is busy; retry shortly".into()
        )));
    }

    #[test]
    fn missing_table_detection_matches_sqlite_and_postgres_phrasings() {
        assert!(is_missing_table("no such table: onrush_jobs"));
        assert!(is_missing_table("No Such Table: onrush_jobs")); // case-insensitive
        assert!(is_missing_table(r#"relation "onrush_jobs" does not exist"#));
        assert!(!is_missing_table("database is locked"));
        assert!(!is_missing_table(
            "UNIQUE constraint failed: onrush_jobs.unique_key"
        ));
    }

    #[test]
    fn timestamps_are_fixed_width_utc_and_sort_chronologically() {
        let early = ts(jiff::Timestamp::new(1_700_000_000, 1_000).unwrap());
        let late = ts(jiff::Timestamp::new(1_700_000_001, 0).unwrap());
        assert_eq!(early.len(), late.len(), "fixed width");
        assert!(early.ends_with('Z'), "UTC suffix: {early}");
        assert!(early < late, "lexicographic == chronological");
        // Microsecond precision is always rendered (6 fractional digits).
        assert!(early.contains(".000001Z"), "{early}");
    }

    #[test]
    fn field_decoding_names_the_column_on_mismatch() {
        let err = field_string(Value::I64(3), "state").unwrap_err();
        assert!(err.to_string().contains("state"), "{err}");
        let err = field_i64(Value::String("x".into()), "attempt").unwrap_err();
        assert!(err.to_string().contains("attempt"), "{err}");
        assert_eq!(field_i64(Value::I64(7), "attempt").unwrap(), 7);
        assert_eq!(
            field_string(Value::String("ok".into()), "state").unwrap(),
            "ok"
        );
        // Nullable text: NULL becomes None, a string becomes Some, anything
        // else names the column.
        assert_eq!(field_string_opt(Value::Null, "error").unwrap(), None);
        assert_eq!(
            field_string_opt(Value::String("boom".into()), "error").unwrap(),
            Some("boom".to_string())
        );
        let err = field_string_opt(Value::I64(1), "error").unwrap_err();
        assert!(err.to_string().contains("error"), "{err}");
    }
}
