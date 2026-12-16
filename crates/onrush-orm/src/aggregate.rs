//! The SQL path behind [`Query::sum`]/[`avg`]/[`min`]/[`max`]/[`group_count`] and the grouped
//! `group_sum`/`group_avg`/`group_min`/`group_max`.
//!
//! Toasty 0.12's typed statement layer expresses `COUNT` and nothing else — its
//! expression tree (`ExprFunc`) simply has no `SUM`/`AVG`/`MIN`/`MAX` nodes. So the
//! aggregates run as **rush-rendered SQL**: this module turns the query builder's
//! own [`FilterNode`] tree into a `SELECT <aggregate> FROM <table> WHERE …`
//! statement and executes it through Toasty's raw-SQL API
//! ([`toasty::sql::query`]).
//!
//! # Security: parameter binding, never interpolation
//!
//! Every **value** in the filter tree (comparison operands, `LIKE` patterns, `IN`
//! candidates) is rendered as a numbered placeholder — `?1, ?2, …` on SQLite,
//! `$1, $2, …` on PostgreSQL — and bound as a driver-level parameter through
//! [`toasty::sql::Query::bind`], which hands it to the database driver as a typed
//! value, exactly like the migrations module binds its ledger rows. No value ever
//! reaches the SQL string. **Identifiers** (table/column names) come from Toasty's
//! runtime schema — i.e. from Rust identifiers the derive read — never from request
//! input, and are double-quoted with a defensive rejection of embedded quotes.
//!
//! # Dialects
//!
//! The two supported SQL backends differ in placeholder syntax and in what their
//! drivers can *decode*: PostgreSQL's `SUM(bigint)` / `AVG(anything)` return
//! `numeric`, which the driver has no Rust mapping for — so the rendered SQL casts
//! every numeric aggregate to a driver-decodable type (`BIGINT`, or the backend's
//! double-precision float spelling). SQLite tolerates the same casts. Relation
//! predicates ([`FilterNode::Rel`]) render as `[NOT] EXISTS` correlated subqueries —
//! identical on both backends, and immune to the `NOT IN`-vs-`NULL` trap by
//! construction.
//!
//! [`Query::sum`]: crate::query::Query::sum
//! [`avg`]: crate::query::Query::avg
//! [`min`]: crate::query::Query::min
//! [`max`]: crate::query::Query::max
//! [`group_count`]: crate::query::Query::group_count
//! [`FilterNode`]: crate::query::FilterNode
//! [`FilterNode::Rel`]: crate::query::FilterNode::Rel

pub(crate) mod ranking;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use onrush_core::AnyId;
use onrush_core::Decimal;
use onrush_core::uuid::Uuid;
use onrush_core::{Actor, Error, Result};
use toasty::schema::app::{self, FieldId, FieldTy, ModelId};
use toasty::schema::{db, mapping};
use toasty::stmt::Type as SqlType;
use toasty::stmt::Value as SqlValue;

use crate::field::group_key::GroupSpec;
use crate::query::{FilterNode, FilterOp, FilterSpec, RelMode, SiblingGuard};
use crate::repo::{Repo, SqlBackend, map_toasty_err};
use crate::resource::Resource;
use crate::value::Value;

/// The scalar kind of a dataset or aggregate column. It picks the SQL cast,
/// the decode hint, and the type checks. Carried at compile time by
/// [`FromSqlScalar::KIND`].
///
/// `#[non_exhaustive]`: later releases add kinds, so match with a `_` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ScalarKind {
    /// `i64` (`BIGINT`).
    Int,
    /// `f64` (`REAL` / `DOUBLE PRECISION`).
    Float,
    /// `String` (`TEXT`).
    Text,
    /// `bool` (also a group key).
    Bool,
    /// [`Uuid`] (also a group key). The column's *storage* (16-byte `BLOB`, native `uuid`, or text) is not
    /// part of the kind: the renderer reads it off the column and binds and decodes
    /// accordingly.
    Uuid,
    /// [`Decimal`] (`NUMERIC`): sums, averages, extremes and filters on PostgreSQL. A
    /// SQLite decimal is `TEXT`; the renderer turns it into exact integer keys
    /// (ADR 0012), so the answers are the same on both backends.
    Decimal,
}

/// Decode one scalar out of a raw-SQL result [`toasty::stmt::Value`]. The aggregate
/// result types (`i64`, `f64`, `String`, `bool`, and `Option`s of them) implement
/// it; apps never call it directly — it's the decode half of the typed
/// [`sum`](crate::query::Query::sum)/[`min`](crate::query::Query::min)/… methods.
pub trait FromSqlScalar: Sized {
    /// The kind used for SQL casts and decode hints.
    const KIND: ScalarKind;

    /// Read `Self` out of a raw-SQL result value. A mismatch is a loud internal
    /// error (a bug in the rendered SQL or the driver mapping), never a default.
    fn from_sql_scalar(value: &SqlValue) -> Result<Self>;
}

fn decode_err(expected: &str, got: &SqlValue) -> Error {
    Error::internal(format!(
        "aggregate result decode: expected {expected}, got {got:?} — this is a bug in \
         rush's rendered aggregate SQL or the driver's type mapping"
    ))
}

impl FromSqlScalar for i64 {
    const KIND: ScalarKind = ScalarKind::Int;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::I64(v) => Ok(*v),
            other => Err(decode_err("an integer", other)),
        }
    }
}

impl FromSqlScalar for f64 {
    const KIND: ScalarKind = ScalarKind::Float;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::F64(v) => Ok(*v),
            SqlValue::F32(v) => Ok(f64::from(*v)),
            other => Err(decode_err("a float", other)),
        }
    }
}

impl FromSqlScalar for String {
    const KIND: ScalarKind = ScalarKind::Text;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::String(s) => Ok(s.clone()),
            other => Err(decode_err("text", other)),
        }
    }
}

impl FromSqlScalar for bool {
    const KIND: ScalarKind = ScalarKind::Bool;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::Bool(b) => Ok(*b),
            // SQLite stores booleans as integers; depending on the statement shape
            // the raw-SQL metadata can surface them as such.
            SqlValue::I64(v) => Ok(*v != 0),
            other => Err(decode_err("a boolean", other)),
        }
    }
}

impl FromSqlScalar for Decimal {
    const KIND: ScalarKind = ScalarKind::Decimal;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::Decimal(d) => Ok(*d),
            // A decimal aggregate comes back as text (see `cast_expr`): a `numeric` past the
            // 96-bit range of a `Decimal` is then this error, not a panic in the driver. A
            // fraction longer than 28 places (an `AVG`) is rounded to fit.
            SqlValue::String(s) => s.trim().parse::<Decimal>().map_err(|_| {
                Error::internal(format!(
                    "the database returned the decimal {s}, which is outside the range of a \
                     `Decimal` (at most 28 digits, about 7.9e28)"
                ))
            }),
            other => Err(decode_err("a decimal", other)),
        }
    }
}

/// A uuid group key. The raw-SQL result is decoded by the column's storage: a native
/// `uuid` (PostgreSQL), 16 bytes (a SQLite `BLOB`) or canonical text (`#[column(type =
/// text)]`) — never through the driver's own uuid mapping, which panics on SQLite.
impl FromSqlScalar for Uuid {
    const KIND: ScalarKind = ScalarKind::Uuid;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::Uuid(u) => Ok(*u),
            SqlValue::Bytes(b) => {
                Uuid::from_slice(b).map_err(|_| decode_err("16 uuid bytes", value))
            }
            SqlValue::String(s) => {
                Uuid::parse_str(s).map_err(|_| decode_err("a uuid in text form", value))
            }
            other => Err(decode_err("a uuid", other)),
        }
    }
}

/// `NULL` ↔ `None`: how "no rows contributed a value" (aggregates) and "the `NULL`
/// group" (`group_count` on a nullable key) come back.
impl<T: FromSqlScalar> FromSqlScalar for Option<T> {
    const KIND: ScalarKind = T::KIND;
    fn from_sql_scalar(value: &SqlValue) -> Result<Self> {
        match value {
            SqlValue::Null => Ok(None),
            other => T::from_sql_scalar(other).map(Some),
        }
    }
}

/// The aggregate function being rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggFunc {
    /// `SUM`.
    Sum,
    /// `AVG`.
    Avg,
    /// `MIN`.
    Min,
    /// `MAX`.
    Max,
}

impl AggFunc {
    pub(crate) fn sql_name(self) -> &'static str {
        match self {
            AggFunc::Sum => "SUM",
            AggFunc::Avg => "AVG",
            AggFunc::Min => "MIN",
            AggFunc::Max => "MAX",
        }
    }
}

// ---------------------------------------------------------------------------
// Where a statement runs
// ---------------------------------------------------------------------------

/// The connection a bulk statement or aggregate runs on: a pooled connection of its own
/// (autocommit, [`Repo::query`](crate::Repo::query)) or the open transaction of a
/// [`TxRepo`](crate::TxRepo) (everything then commits or rolls back with it).
pub(crate) struct Conn<'h> {
    inner: ConnKind<'h>,
    backend: std::result::Result<SqlBackend, String>,
}

enum ConnKind<'h> {
    Owned(toasty::db::Connection),
    Tx(&'h mut dyn toasty::Executor),
}

impl<'h> Conn<'h> {
    /// A pooled connection, for the autocommit path.
    pub(crate) async fn pool(repo: &Repo) -> Result<Conn<'h>> {
        Ok(Conn {
            inner: ConnKind::Owned(repo.connection().await?),
            backend: repo.sql_backend(),
        })
    }

    /// The open transaction `exec`.
    pub(crate) fn tx(
        exec: &'h mut dyn toasty::Executor,
        backend: std::result::Result<SqlBackend, String>,
    ) -> Self {
        Conn {
            inner: ConnKind::Tx(exec),
            backend,
        }
    }

    /// The backend as it was given, to build a `Conn` on a transaction that this one opened.
    pub(crate) fn raw_backend(&self) -> std::result::Result<SqlBackend, String> {
        self.backend.clone()
    }

    /// Whether the statements run inside a caller's transaction.
    pub(crate) fn in_tx(&self) -> bool {
        matches!(self.inner, ConnKind::Tx(_))
    }

    /// The executor to run statements on.
    pub(crate) fn exec(&mut self) -> &mut dyn toasty::Executor {
        match &mut self.inner {
            ConnKind::Owned(conn) => conn,
            ConnKind::Tx(exec) => &mut **exec,
        }
    }

    /// The SQL dialect, or the refusal for a backend the renderer does not know.
    pub(crate) fn backend(&self) -> Result<SqlBackend> {
        self.backend.clone().map_err(|scheme| {
            Error::internal(format!(
                "aggregates are not supported on the `{scheme}` backend \
                 (supported: sqlite, postgres)"
            ))
        })
    }

    /// The schema of the database this connection reaches.
    pub(crate) fn schema(&mut self) -> std::sync::Arc<toasty_core::Schema> {
        self.exec().schema().clone()
    }

    /// Open the transaction that groups the statements of one bulk write. A pooled connection
    /// starts a real transaction (`BEGIN IMMEDIATE` on SQLite, which takes the write lock
    /// first). Inside a caller's transaction it is a **savepoint**: a failed bulk write undoes
    /// only its own statements, and the outer transaction decides its own fate.
    pub(crate) async fn begin(&mut self) -> Result<toasty::db::Transaction<'_>> {
        let sqlite = self.backend == Ok(SqlBackend::Sqlite);
        match &mut self.inner {
            ConnKind::Owned(conn) => {
                let mut builder = conn.transaction_builder();
                if sqlite {
                    builder =
                        builder.mode(toasty_core::driver::operation::TransactionMode::Immediate);
                }
                builder.begin().await.map_err(map_toasty_err)
            }
            ConnKind::Tx(exec) => exec.transaction().await.map_err(map_toasty_err),
        }
    }
}

// ---------------------------------------------------------------------------
// Execution (resolve → render → bind → run → decode)
// ---------------------------------------------------------------------------

/// Run one scalar aggregate (`SUM`/`AVG`/`MIN`/`MAX`) for resource `R` and return
/// the single result value (`Null` when no row contributed).
pub(crate) async fn execute_scalar<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    func: AggFunc,
    column: &str,
    out: ScalarKind,
) -> Result<SqlValue> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(aggregate_unsupported::<R>)?;
    // Clone the Arc so the borrow of the pool doesn't outlive the render.
    let schema = conn.schema();
    let scale = if out == ScalarKind::Decimal {
        decimal_scale::<R>(column)
    } else {
        None
    };
    if backend == SqlBackend::Sqlite {
        let probe = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
        if probe.column(model, column)?.decimal_text {
            let value =
                execute_decimal_text_scalar(conn, &schema, model, filters, func, column).await?;
            return finish_decimal(value, scale);
        }
    }
    let (sql, params) = render_scalar(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        func,
        column,
        out,
    )?;
    // A decimal aggregate is read as text (see `cast_expr`).
    let decode = match out {
        ScalarKind::Decimal => SqlType::String,
        other => hint(other),
    };
    let mut hints = vec![decode];
    if pg_decimal_avg(backend, func, out) {
        hints.push(SqlType::I64);
    }
    let rows = run_on(conn.exec(), sql, params, hints).await?;
    let mut iter = rows.into_iter();
    let row = iter
        .next()
        .ok_or_else(|| Error::internal("aggregate SELECT returned no row"))?;
    if iter.next().is_some() {
        return Err(Error::internal(
            "aggregate SELECT returned more than one row",
        ));
    }
    if pg_decimal_avg(backend, func, out) {
        let SqlValue::Record(cells) = row else {
            return Err(decode_err("a (sum, count) row", &row));
        };
        let mut cells = cells.into_iter();
        let (Some(total), Some(count)) = (cells.next(), cells.next()) else {
            return Err(Error::internal("avg row had fewer than two columns"));
        };
        return finish_decimal(avg_from_sum_count(total, count)?, scale);
    }
    let value = first_field(row)?;
    if out == ScalarKind::Decimal {
        finish_decimal(value, scale)
    } else {
        Ok(value)
    }
}

/// PostgreSQL averages a `numeric` with a scale of its own choosing. To give the same text as
/// SQLite, an average of a `Decimal` runs as `SUM` and `COUNT` and is divided in Rust.
fn pg_decimal_avg(backend: SqlBackend, func: AggFunc, out: ScalarKind) -> bool {
    backend == SqlBackend::Postgres && func == AggFunc::Avg && out == ScalarKind::Decimal
}

/// The average of a decimal total (text or `NULL`) over `count` rows (`NULL` when 0).
fn avg_from_sum_count(total: SqlValue, count: SqlValue) -> Result<SqlValue> {
    let count = match count {
        SqlValue::I64(n) => n,
        SqlValue::Null => 0,
        other => return Err(decode_err("a count", &other)),
    };
    let SqlValue::String(text) = total else {
        return Ok(SqlValue::Null);
    };
    if count == 0 {
        return Ok(SqlValue::Null);
    }
    let total = text.trim().parse::<Decimal>().map_err(|_| {
        Error::internal(format!(
            "the database returned the decimal {text}, which is outside the range of a `Decimal` \
             (at most 28 digits, about 7.9e28)"
        ))
    })?;
    let avg = total
        .checked_div(Decimal::from(count))
        .ok_or_else(|| Error::internal("the average of this `Decimal` column overflows"))?;
    Ok(SqlValue::String(avg.to_string()))
}

/// The declared `#[rush(scale = N)]` of a `Decimal` column of `R`, if it has one.
fn decimal_scale<R: Resource>(column: &str) -> Option<u32> {
    let schema = R::resource_schema();
    schema
        .queryable_fields
        .iter()
        .chain(schema.fields.iter())
        .filter(|f| f.name == column)
        .flat_map(|f| f.constraints.iter())
        .find_map(|c| match c {
            crate::resource::Constraint::Scale(n) => Some(u32::from(*n)),
            _ => None,
        })
}

/// The one text of a `Decimal` aggregate, whatever the backend. The value drops its trailing
/// zeros (SQLite and PostgreSQL would otherwise pick scales of their own). A column with
/// `#[rush(scale = N)]` then pads it to `N` places where that loses nothing, as a read of the
/// column does. `NULL` stays `NULL`.
fn finish_decimal(value: SqlValue, scale: Option<u32>) -> Result<SqlValue> {
    let SqlValue::String(text) = value else {
        return Ok(value);
    };
    let parsed = text.trim().parse::<Decimal>().map_err(|_| {
        Error::internal(format!(
            "the database returned the decimal {text}, which is outside the range of a `Decimal` \
             (at most 28 digits, about 7.9e28)"
        ))
    })?;
    let mut out = parsed.normalize();
    if let Some(places) = scale {
        out = crate::fit_scale(out, places).unwrap_or(out);
    }
    Ok(SqlValue::String(out.to_string()))
}

/// Run a `GROUP BY <key> … COUNT(*)` for resource `R`, returning `(key, count)`
/// pairs ordered by key (the `NULL` group last on both backends).
pub(crate) async fn execute_group_count<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    key: &GroupSpec,
    key_kind: ScalarKind,
) -> Result<Vec<(SqlValue, u64)>> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(aggregate_unsupported::<R>)?;
    let schema = conn.schema();
    let (sql, params) = render_group_count(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        key,
        key_kind,
    )?;
    let hints = if key_kind == ScalarKind::Uuid && backend == SqlBackend::Sqlite {
        // toasty-driver-sqlite panics (`todo!`) on a typed hint whose storage class the
        // cell does not have (a BLOB in a text uuid column, an INTEGER in a BLOB one), so
        // a uuid read on SQLite is decoded by runtime class and `FromSqlScalar` judges it.
        Vec::new()
    } else {
        vec![key_hint(&schema, model, key, key_kind)?, SqlType::I64]
    };
    let rows = run_on(conn.exec(), sql, params, hints).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let SqlValue::Record(record) = row else {
            return Err(decode_err("a (key, count) row", &row));
        };
        let mut fields = record.into_iter();
        let (Some(key), Some(count)) = (fields.next(), fields.next()) else {
            return Err(Error::internal(
                "group_count row had fewer than two columns",
            ));
        };
        let count = match count {
            SqlValue::I64(n) if n >= 0 => n as u64,
            other => return Err(decode_err("a non-negative count", &other)),
        };
        out.push((key, count));
    }
    Ok(out)
}

/// Run `SELECT key, <func>(value) … GROUP BY key` for resource `R`: `(key, value)` pairs in the
/// order of [`execute_group_count`] (key ascending, the `NULL` group last). A group whose
/// values are all `NULL` has the value `NULL`. A `Decimal` value comes back as the same text on
/// both backends (see [`finish_decimal`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_group_agg<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    key: &GroupSpec,
    key_kind: ScalarKind,
    func: AggFunc,
    value_column: &str,
    out: ScalarKind,
    report: bool,
) -> Result<Vec<(SqlValue, SqlValue, Option<u64>)>> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(aggregate_unsupported::<R>)?;
    let schema = conn.schema();
    let scale = if out == ScalarKind::Decimal {
        decimal_scale::<R>(value_column)
    } else {
        None
    };
    let text_decimal = backend == SqlBackend::Sqlite && {
        let probe = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
        probe.column(model, value_column)?.decimal_text
    };
    let two_part = text_decimal && matches!(func, AggFunc::Sum | AggFunc::Avg);
    let (sql, params) = render_group_agg(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        key,
        key_kind,
        func,
        value_column,
        out,
        report,
    )?;
    // The value cells of a row, as the statement renders them.
    let value_hints: Vec<SqlType> = if two_part {
        vec![SqlType::I64; crate::decimal_text::CHUNKS + 2]
    } else if pg_decimal_avg(backend, func, out) {
        vec![SqlType::String, SqlType::I64]
    } else if out == ScalarKind::Decimal {
        vec![SqlType::String]
    } else {
        vec![hint(out)]
    };
    let hints = if key_kind == ScalarKind::Uuid && backend == SqlBackend::Sqlite {
        // See `execute_group_count`: a uuid key on SQLite is decoded by runtime class.
        Vec::new()
    } else {
        let mut h = vec![key_hint(&schema, model, key, key_kind)?];
        if report {
            h.push(SqlType::I64);
        }
        h.extend(value_hints);
        h
    };
    let rows = run_on(conn.exec(), sql, params, hints).await?;
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let SqlValue::Record(record) = row else {
            return Err(decode_err("a (key, value) row", &row));
        };
        let mut cells = record.into_iter();
        let key = cells
            .next()
            .ok_or_else(|| Error::internal("group row had no key"))?;
        let row_count = if report {
            match cells.next() {
                Some(SqlValue::I64(n)) if n >= 0 => Some(n as u64),
                _ => return Err(Error::internal("missing group size")),
            }
        } else {
            None
        };
        let value = if two_part {
            let mut sums = [0_i128; crate::decimal_text::CHUNKS];
            for sum in &mut sums {
                *sum = match cells.next() {
                    Some(SqlValue::I64(n)) => i128::from(n),
                    Some(SqlValue::Null) | None => 0,
                    Some(other) => return Err(decode_err("an integer sum", &other)),
                };
            }
            let count = match cells.next() {
                Some(SqlValue::I64(n)) => n,
                Some(SqlValue::Null) | None => 0,
                Some(other) => return Err(decode_err("a count", &other)),
            };
            let malformed = match cells.next() {
                Some(SqlValue::I64(n)) => n,
                Some(SqlValue::Null) | None => 0,
                Some(other) => return Err(decode_err("a count", &other)),
            };
            if malformed > 0 {
                return Err(Error::internal(format!(
                    "{malformed} row(s) of `{}.{value_column}` hold a text that is not a plain \
                     decimal (such as `1e5` or `+5`, written by another tool), so the {} cannot \
                     be exact. Rewrite those rows as plain decimal text",
                    R::resource_schema().name,
                    func.sql_name().to_lowercase(),
                )));
            }
            if count == 0 {
                SqlValue::Null
            } else {
                let total = crate::decimal_text::combine_sums(sums)?;
                let v = if func == AggFunc::Avg {
                    total.checked_div(Decimal::from(count)).ok_or_else(|| {
                        Error::internal("the average of this `Decimal` column overflows")
                    })?
                } else {
                    total
                };
                SqlValue::String(v.to_string())
            }
        } else if pg_decimal_avg(backend, func, out) {
            let total = cells.next().unwrap_or(SqlValue::Null);
            let count = cells.next().unwrap_or(SqlValue::Null);
            avg_from_sum_count(total, count)?
        } else {
            cells.next().unwrap_or(SqlValue::Null)
        };
        let value = if out == ScalarKind::Decimal {
            finish_decimal(value, scale)?
        } else {
            value
        };
        out_rows.push((key, value, row_count));
    }
    Ok(out_rows)
}

/// Bind every parameter and execute against a caller-supplied executor — a plain
/// [`Connection`] or an open [`Transaction`]. Values reach the driver as typed parameters
/// ([`toasty::sql::Query::bind`]); the SQL string never contains a value. Running on a
/// transaction is the point for the bulk writes:
/// [`execute_delete_unless_last`] needs several statements to share one
/// physical connection *and* one open transaction so its lock actually
/// conflicts with a concurrently racing call's lock, rather than each
/// statement round-tripping through the pool on a connection of its own.
///
/// [`Connection`]: toasty::db::Connection
/// [`Transaction`]: toasty::db::Transaction
async fn run_on(
    executor: &mut dyn toasty::Executor,
    sql: String,
    params: Vec<SqlValue>,
    hints: Vec<SqlType>,
) -> Result<Vec<SqlValue>> {
    let mut query = toasty::sql::query(sql);
    for param in params {
        query = query.bind(param);
    }
    // An empty hint list means "infer": the driver decodes by each cell's runtime storage
    // class, which never panics (a typed hint does when a cell's class differs).
    if !hints.is_empty() {
        query = query.column_types(hints);
    }
    query.exec(executor).await.map_err(map_toasty_err)
}

fn first_field(row: SqlValue) -> Result<SqlValue> {
    match row {
        SqlValue::Record(record) => record
            .into_iter()
            .next()
            .ok_or_else(|| Error::internal("aggregate SELECT returned an empty row")),
        // Some drivers may collapse a single-column row.
        other => Ok(other),
    }
}

fn hint(kind: ScalarKind) -> SqlType {
    match kind {
        ScalarKind::Int => SqlType::I64,
        ScalarKind::Float => SqlType::F64,
        ScalarKind::Text => SqlType::String,
        ScalarKind::Bool => SqlType::Bool,
        // PostgreSQL only: a typed `Uuid` (or `String`) hint panics its driver when the live
        // cell differs, while `Bytes` comes back as the cell's own value (uuid, bytea or text)
        // for `FromSqlScalar` to judge. SQLite never sees this hint: its uuid reads go through
        // the empty-hints infer path, because its driver `todo!()`s an INTEGER/REAL cell under
        // `Bytes` too (see [`UuidStorage::decode_hint`]).
        ScalarKind::Uuid => SqlType::Bytes,
        ScalarKind::Decimal => SqlType::Decimal,
    }
}

/// How a uuid column is physically stored, which decides how a uuid is bound and decoded.
/// toasty-driver-sqlite 0.8 has no `Value::Uuid` bind arm (`todo!()`), decodes a `BLOB`
/// only under a `Bytes` hint (`todo!()` otherwise), and `expect`s valid text under a
/// `Uuid` hint, so every raw path picks the representation from the **column**, never
/// from the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UuidStorage {
    /// A 16-byte `BLOB` (SQLite's default): bound and decoded as `Bytes`.
    Blob,
    /// A native `uuid` (PostgreSQL's default): bound and decoded as `Uuid`.
    Native,
    /// Hyphenated text (`#[column(type = text)]`): bound and decoded as a `String`.
    Text,
}

impl UuidStorage {
    /// The storage of a column that holds a uuid, from its toasty storage type.
    fn of(column: &db::Column) -> Result<Self> {
        match &column.storage_ty {
            db::Type::Blob | db::Type::Binary(_) => Ok(Self::Blob),
            db::Type::Uuid => Ok(Self::Native),
            db::Type::Text | db::Type::VarChar(_) => Ok(Self::Text),
            other => Err(Error::internal(format!(
                "uuid column `{}` is stored as {other:?}, which raw SQL cannot bind or decode \
                 (supported: a 16-byte BLOB, a native uuid, or text)",
                column.name
            ))),
        }
    }

    /// The raw-SQL bind value for `uuid` in a column stored this way.
    pub(crate) fn bind(self, uuid: Uuid) -> SqlValue {
        match self {
            Self::Blob => SqlValue::Bytes(uuid.as_bytes().to_vec()),
            Self::Native => SqlValue::Uuid(uuid),
            Self::Text => SqlValue::String(uuid.hyphenated().to_string()),
        }
    }

    /// The decode hint for a uuid read. Always `Bytes`, whatever the storage: toasty's
    /// PostgreSQL driver panics under a typed `Uuid`/`String` hint when the live cell has a
    /// different type (`bytea` or text under a model that expects `uuid`), but under a
    /// `Bytes` hint it hands back what the cell is (`uuid` -> `Value::Uuid`, `bytea` ->
    /// `Bytes`, text -> `String`) and [`FromSqlScalar`] for [`Uuid`] turns it into a value
    /// or a clean `Err`. (SQLite never gets a hint for a uuid read; see `group_count`.)
    fn decode_hint(self) -> SqlType {
        SqlType::Bytes
    }
}

/// `true` for a model field that is a uuid. The *app-level* type is what says so: the
/// column's own logical type is bridged to `Bytes` on SQLite (a 16-byte `BLOB`) and is
/// `Uuid` only on PostgreSQL, and a plain bytes column must not be mistaken for one.
pub(crate) fn is_uuid_field(field: &app::Field) -> bool {
    field
        .ty
        .as_primitive()
        .is_some_and(|p| matches!(p.ty, SqlType::Uuid))
}

/// `true` for a model field of app type `Decimal` (`NUMERIC` on PostgreSQL, `TEXT` on SQLite).
pub(crate) fn is_decimal_field(field: &app::Field) -> bool {
    field
        .ty
        .as_primitive()
        .is_some_and(|p| matches!(p.ty, SqlType::Decimal))
}

/// `true` when `table.column` is the column of a model field of app type `Uuid`, whatever
/// its storage (BLOB, native uuid or `#[column(type = text)]`). The migration planner and
/// the boot type check key on this, never on the storage type alone.
pub(crate) fn is_uuid_model_column(db: &toasty::Db, table: &str, column: &str) -> bool {
    model_column_is(db, table, column, is_uuid_field)
}

/// `true` when `table.column` is the column of a model field of app type `Decimal` (a
/// native `numeric` on PostgreSQL, `TEXT` on SQLite). The migration planner keys on it to
/// backfill a NOT NULL column with `0`, never with the empty string a plain text column gets.
pub(crate) fn is_decimal_model_column(db: &toasty::Db, table: &str, column: &str) -> bool {
    model_column_is(db, table, column, is_decimal_field)
}

/// The `#[rush(default = ..)]` of the model field that backs `table.column`, if it has one.
/// The migration planner adds a column with this value as its `DEFAULT`, so rows that exist
/// get the declared value and not a zero.
pub(crate) fn declared_default(
    db: &toasty::Db,
    table: &str,
    column: &str,
) -> Option<crate::ColumnDefault> {
    use toasty::schema::app::Model;
    let schema = db.schema();
    let db_table = schema.db.tables.iter().find(|t| t.name == table)?;
    let db_column = db_table.columns.iter().find(|c| c.name == column)?;
    schema.app.models().find_map(|model| {
        let Model::Root(root) = model else {
            return None;
        };
        let mapped = schema.mapping.model(root.id);
        if mapped.table != db_table.id {
            return None;
        }
        let meta = crate::resource::registered_meta(root.id)?;
        let field = root.fields.iter().find(|field| {
            mapped
                .fields
                .get(field.id.index)
                .and_then(toasty::schema::mapping::Field::as_primitive)
                .is_some_and(|p| p.column == db_column.id)
        })?;
        let name = field.name.app.as_deref()?;
        (meta.defaults)().iter().find(|d| d.field == name).copied()
    })
}

fn model_column_is(
    db: &toasty::Db,
    table: &str,
    column: &str,
    wanted: fn(&app::Field) -> bool,
) -> bool {
    use toasty::schema::app::Model;
    let schema = db.schema();
    let Some(db_table) = schema.db.tables.iter().find(|t| t.name == table) else {
        return false;
    };
    let Some(db_column) = db_table.columns.iter().find(|c| c.name == column) else {
        return false;
    };
    schema.app.models().any(|model| {
        let Model::Root(root) = model else {
            return false;
        };
        let mapped = schema.mapping.model(root.id);
        mapped.table == db_table.id
            && root.fields.iter().any(|field| {
                wanted(field)
                    && mapped
                        .fields
                        .get(field.id.index)
                        .and_then(toasty::schema::mapping::Field::as_primitive)
                        .is_some_and(|p| p.column == db_column.id)
            })
    })
}

/// The decode hint for the model field `field`'s column, chosen by the column's storage
/// (see [`UuidStorage`]).
fn column_hint(
    schema: &toasty_core::Schema,
    model: ModelId,
    field: &str,
    kind: ScalarKind,
) -> Result<SqlType> {
    let renderer = SqlRenderer::new(
        &schema.app,
        &schema.db,
        &schema.mapping,
        SqlBackend::Sqlite, // the dialect is irrelevant to resolving a column
    );
    Ok(renderer.column(model, field)?.decode_hint(kind))
}

/// The decode hint of the key cell: the column's own for a column, text for a day.
fn key_hint(
    schema: &toasty_core::Schema,
    model: ModelId,
    key: &GroupSpec,
    kind: ScalarKind,
) -> Result<SqlType> {
    match key {
        GroupSpec::LocalDay { .. } => Ok(SqlType::String),
        other => column_hint(schema, model, other.column(), kind),
    }
}

/// The first and last instant (epoch seconds) for which a SQLite statement carries the offset
/// changes of a zone. The offset of an instant outside takes the nearest known one.
const DAY_KEY_FROM: i64 = 0; // 1970-01-01
const DAY_KEY_TO: i64 = 4_102_444_800; // 2100-01-01

/// The offset of `col` as a binary search over the offset changes of a zone: `before` holds
/// before `changes[0]`, and each `(at, after)` holds from `at` on. A balanced `CASE` tree reads
/// about 9 comparisons for each row instead of up to 260 (a zone with daylight saving time from
/// 1970 to 2100).
fn offset_case(out: &mut String, col: &str, before: i32, changes: &[(i64, i32)]) {
    if changes.is_empty() {
        out.push_str(&before.to_string());
        return;
    }
    let mid = changes.len() / 2;
    let (at, after) = changes[mid];
    out.push_str(&format!("(CASE WHEN {col} < {at} THEN "));
    offset_case(out, col, before, &changes[..mid]);
    out.push_str(" ELSE ");
    offset_case(out, col, after, &changes[mid + 1..]);
    out.push_str(" END)");
}

/// The SQL of a group key: the quoted column, or the local day of an epoch-second column.
///
/// The day is the text `YYYY-MM-DD`. PostgreSQL asks its own tz database
/// (`to_char(to_timestamp(c) AT TIME ZONE 'zone', 'YYYY-MM-DD')`). SQLite has none: the
/// statement holds the offset changes of the zone as a `CASE` and adds the offset before
/// `date(.., 'unixepoch')`. The zone name is checked to hold only the characters of an IANA
/// name before it enters the statement text.
fn key_sql(
    renderer: &SqlRenderer<'_>,
    model: ModelId,
    key: &GroupSpec,
    key_kind: ScalarKind,
) -> Result<String> {
    let resolved = renderer.column(model, key.column())?;
    let column = key.column();
    match key {
        GroupSpec::LocalDay { tz, .. } => {
            if resolved.kind() != Some(ScalarKind::Int) || key_kind != ScalarKind::Text {
                return Err(Error::internal(format!(
                    "`{}.{column}` cannot be grouped by local day — the column must be an \
                     integer of epoch seconds (a `datetime`, `created_at` or `updated_at` column)",
                    renderer.model_name(model),
                )));
            }
            let col = format!("t0.{}", quote_ident(&resolved.name)?);
            let name = tz.name();
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/'))
            {
                return Err(Error::internal(format!(
                    "`{name}` is not an IANA zone name"
                )));
            }
            Ok(match renderer.backend {
                SqlBackend::Postgres => {
                    format!("to_char(to_timestamp({col}) AT TIME ZONE '{name}', 'YYYY-MM-DD')")
                }
                _ => {
                    let (first, changes) = tz.offset_table(DAY_KEY_FROM, DAY_KEY_TO);
                    let mut offset = String::new();
                    offset_case(&mut offset, &col, first, &changes);
                    format!("date({col} + {offset}, 'unixepoch')")
                }
            })
        }
        _ => {
            if resolved.kind() != Some(key_kind)
                || !matches!(
                    key_kind,
                    ScalarKind::Int | ScalarKind::Text | ScalarKind::Bool | ScalarKind::Uuid
                )
            {
                return Err(Error::internal(format!(
                    "`{}.{column}` cannot be a group key — keys must be integer, text, \
                     boolean or uuid columns",
                    renderer.model_name(model),
                )));
            }
            Ok(format!("t0.{}", quote_ident(&resolved.name)?))
        }
    }
}

/// Error for an aggregate on a resource that reports no Toasty model id — i.e. a
/// hand-written `impl Resource`, which leaves `rush_model_id` at its `None` default, so
/// there is no table for rush to resolve. No silent fallback.
fn aggregate_unsupported<R: Resource>() -> Error {
    Error::internal(format!(
        "`{}` does not support aggregates — sum/avg/min/max/group_count resolve the \
         backing table through the Toasty model id that #[derive(Resource)] reports; \
         either declare the model with #[derive(Resource)] or write the SQL through \
         Toasty's raw query API via `repo.db()`",
        R::resource_schema().name
    ))
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// A resolved column: its database name plus the type facts the renderer checks.
#[derive(Clone)]
pub(crate) struct ResolvedColumn {
    name: String,
    ty: SqlType,
    nullable: bool,
    /// `Some` when the model field is a uuid (whatever the storage is).
    uuid: Option<UuidStorage>,
    /// `true` for a `Decimal` field that the database keeps as `TEXT` (SQLite). The renderer
    /// compares, sorts and sums it through the exact key of [`crate::decimal_text`].
    decimal_text: bool,
}

impl ResolvedColumn {
    fn new(column: &db::Column, uuid_field: bool, decimal_field: bool) -> Result<Self> {
        let uuid = if uuid_field || matches!(column.ty, SqlType::Uuid) {
            Some(UuidStorage::of(column)?)
        } else {
            None
        };
        Ok(ResolvedColumn {
            name: column.name.clone(),
            ty: column.ty.clone(),
            nullable: column.nullable,
            uuid,
            decimal_text: decimal_field && column.ty == SqlType::String,
        })
    }

    /// The column's [`ScalarKind`], or `None` for types outside the aggregate set.
    /// A uuid field is [`ScalarKind::Uuid`] whatever its storage; other key/FK columns
    /// count as integers (an `i64` key).
    fn kind(&self) -> Option<ScalarKind> {
        if self.uuid.is_some() {
            return Some(ScalarKind::Uuid);
        }
        if self.decimal_text {
            return Some(ScalarKind::Decimal);
        }
        Some(match self.ty {
            SqlType::I8
            | SqlType::I16
            | SqlType::I32
            | SqlType::I64
            | SqlType::U8
            | SqlType::U16
            | SqlType::U32
            | SqlType::U64
            | SqlType::Key(_)
            | SqlType::ForeignKey(_) => ScalarKind::Int,
            SqlType::F32 | SqlType::F64 => ScalarKind::Float,
            SqlType::String => ScalarKind::Text,
            SqlType::Bool => ScalarKind::Bool,
            SqlType::Decimal => ScalarKind::Decimal,
            _ => return None,
        })
    }

    fn is_text(&self) -> bool {
        self.uuid.is_none() && !self.decimal_text && matches!(self.ty, SqlType::String)
    }

    /// The driver decode hint for this column: by storage for a uuid, by kind otherwise.
    fn decode_hint(&self, kind: ScalarKind) -> SqlType {
        match self.uuid {
            Some(storage) => storage.decode_hint(),
            None => hint(kind),
        }
    }
}

/// Walks a [`FilterNode`] tree into dialect-correct SQL with numbered placeholders,
/// resolving model fields to table columns through Toasty's runtime schema.
struct SqlRenderer<'a> {
    app: &'a app::Schema,
    db: &'a db::Schema,
    mapping: &'a mapping::Mapping,
    backend: SqlBackend,
    sql: String,
    params: Vec<SqlValue>,
    /// Next table alias number (`t0` is the aggregated table; every `EXISTS`
    /// subquery gets a fresh one, so nested predicates correlate correctly).
    aliases: usize,
    /// How the *root* table (alias 0) is referenced. `None` renders `t0` (the
    /// SELECT shape, where the FROM aliases it); the bulk writes set the quoted
    /// table name instead, because `DELETE`/`UPDATE` cannot alias their target on
    /// SQLite — nested `EXISTS` subqueries then correlate against the bare name.
    root_label: Option<String>,
    /// Like `root_label`, for one deeper level: a cascade write names the table it changes by
    /// its bare name too (`level`, `quoted table`).
    target_label: Option<(usize, String)>,
}

impl<'a> SqlRenderer<'a> {
    fn new(
        app: &'a app::Schema,
        db: &'a db::Schema,
        mapping: &'a mapping::Mapping,
        backend: SqlBackend,
    ) -> Self {
        SqlRenderer {
            app,
            db,
            mapping,
            backend,
            sql: String::new(),
            params: Vec::new(),
            aliases: 1, // t0 is taken by the root table
            root_label: None,
            target_label: None,
        }
    }

    fn next_alias(&mut self) -> usize {
        let alias = self.aliases;
        self.aliases += 1;
        alias
    }

    /// Append a placeholder for `value` and queue it for binding. The **only** way
    /// a value gets into the statement.
    fn push_param(
        &mut self,
        model: ModelId,
        field: &str,
        column: &ResolvedColumn,
        value: &Value,
    ) -> Result<()> {
        let mismatch = |me: &Self| {
            Error::internal(format!(
                "the value for `{}.{field}` does not match the column's type: a uuid column \
                 compares only against uuids, and a uuid only against a uuid column",
                me.model_name(model)
            ))
        };
        let bound = match (value, column.uuid) {
            (Value::Null, _) => {
                return Err(Error::internal(format!(
                    "filter on `{}.{field}` compares against NULL — use `.is_null()` / \
                     `.is_not_null()` (SQL comparisons with NULL match nothing)",
                    self.model_name(model)
                )));
            }
            (Value::Uuid(u), Some(storage)) => storage.bind(*u),
            (Value::Uuid(_), None) | (_, Some(_)) => return Err(mismatch(self)),
            // A decimal is a native `numeric` on PostgreSQL and canonical text on SQLite.
            (Value::Decimal(d), None) if column.ty == SqlType::String => {
                SqlValue::String(d.to_string())
            }
            (Value::Decimal(d), None) => SqlValue::Decimal(*d),
            (Value::Text(s), None) => SqlValue::String(s.clone()),
            (Value::Int(i), None) => SqlValue::I64(*i),
            (Value::Float(f), None) => SqlValue::F64(*f),
            (Value::Bool(b), None) => SqlValue::Bool(*b),
        };
        self.push_raw_param(bound);
        Ok(())
    }

    /// Append a placeholder for an already-typed [`SqlValue`] and queue it for
    /// binding, bypassing the [`Value`]/`NULL` check `push_param` does — for
    /// internal callers that already hold a driver-level value read back off a
    /// row (e.g. the primary-key value [`execute_delete_unless_last`] binds its
    /// step-4 `DELETE` to), never a caller-supplied filter value.
    fn push_raw_param(&mut self, value: SqlValue) {
        self.params.push(value);
        let n = self.params.len();
        match self.backend {
            SqlBackend::Sqlite => write!(self.sql, "?{n}"),
            SqlBackend::Postgres => write!(self.sql, "${n}"),
        }
        .expect("writing to a String cannot fail");
    }

    /// Append ` RETURNING "col", …` (nothing for no columns). SQLite (3.35+) and PostgreSQL
    /// both accept it on `UPDATE` and `DELETE`, with the bare column names (a bulk write's
    /// target has no alias).
    fn render_returning(&mut self, columns: &[ResolvedColumn]) -> Result<()> {
        for (i, column) in columns.iter().enumerate() {
            self.sql.push_str(if i == 0 { " RETURNING " } else { ", " });
            self.sql.push_str(&quote_ident(&column.name)?);
        }
        Ok(())
    }

    fn model_name(&self, model: ModelId) -> String {
        self.app.model(model).name().upper_camel_case()
    }

    /// The quoted database table name backing `model`.
    fn table_name(&self, model: ModelId) -> Result<String> {
        let table_id = self.mapping.model(model).table;
        quote_ident(&self.db.table(table_id).name)
    }

    /// Resolve a model field name to its backing column.
    fn column(&self, model: ModelId, field: &str) -> Result<ResolvedColumn> {
        let root = self.app.model(model).as_root_unwrap();
        let model_field = root.field_by_name(field).ok_or_else(|| {
            Error::internal(format!(
                "`{}` has no queryable column `{field}` — use the field handles generated \
                 by #[derive(Resource)]",
                self.model_name(model)
            ))
        })?;
        let mapped = self
            .mapping
            .model(model)
            .fields
            .get(model_field.id.index)
            .and_then(mapping::Field::as_primitive)
            .ok_or_else(|| {
                Error::internal(format!(
                    "`{}.{field}` is not a scalar column (relations cannot be compared or \
                     aggregated directly — use a relation predicate or the FK column)",
                    self.model_name(model)
                ))
            })?;
        let column = self.db.column(mapped.column);
        // Defense in depth: schema identifiers come from Rust identifiers, which
        // cannot contain quotes — but the SQL string is built here, so check here.
        quote_ident(&column.name)?;
        ResolvedColumn::new(
            column,
            is_uuid_field(model_field),
            is_decimal_field(model_field),
        )
    }

    /// The primary-key columns of `model`'s table, each flagged as a uuid when the model
    /// field mapped onto it is one (the db column alone cannot tell a uuid `BLOB` from
    /// any other bytes).
    fn primary_key_columns(&self, model: ModelId) -> Result<Vec<ResolvedColumn>> {
        let mapped = self.mapping.model(model);
        let root = self.app.model(model).as_root_unwrap();
        self.db
            .table(mapped.table)
            .primary_key_columns()
            .map(|c| {
                let uuid_field = root.fields.iter().any(|f| {
                    is_uuid_field(f)
                        && mapped
                            .fields
                            .get(f.id.index)
                            .and_then(mapping::Field::as_primitive)
                            .is_some_and(|p| p.column == c.id)
                });
                ResolvedColumn::new(c, uuid_field, false)
            })
            .collect()
    }

    /// Append `t{alias}."column"` — or `"table"."column"` for the root of a bulk
    /// write (see [`Self::root_label`]).
    fn push_column(&mut self, alias: usize, column: &ResolvedColumn) -> Result<()> {
        let text = self.column_text(alias, column)?;
        self.sql.push_str(&text);
        Ok(())
    }

    /// The text [`Self::push_column`] appends.
    fn column_text(&self, alias: usize, column: &ResolvedColumn) -> Result<String> {
        let quoted = quote_ident(&column.name)?;
        Ok(match (&self.root_label, &self.target_label, alias) {
            (Some(root), _, 0) => format!("{root}.{quoted}"),
            (_, Some((level, table)), alias) if *level == alias => format!("{table}.{quoted}"),
            _ => format!("t{alias}.{quoted}"),
        })
    }

    /// Append `(key…) <op> (?…)` for a `Decimal` kept as `TEXT`: an exact comparison against
    /// the bound value (see [`crate::decimal_text`]).
    fn push_decimal_cmp(
        &mut self,
        model: ModelId,
        alias: usize,
        field: &str,
        column: &ResolvedColumn,
        op: &str,
        value: &Value,
    ) -> Result<()> {
        let decimal = match value {
            Value::Decimal(d) => *d,
            Value::Int(i) => Decimal::from(*i),
            Value::Text(s) => crate::value::parse_decimal_exact(s).ok_or_else(|| {
                Error::internal(format!(
                    "the value for `{}.{field}` is not a decimal",
                    self.model_name(model)
                ))
            })?,
            _ => {
                return Err(Error::internal(format!(
                    "the value for `{}.{field}` does not match the column's type: a decimal \
                     column compares only against decimals",
                    self.model_name(model)
                )));
            }
        };
        let keys = crate::decimal_text::key_exprs(&self.column_text(alias, column)?);
        write!(self.sql, "({}) {op} (", keys.join(", ")).expect("writing to a String cannot fail");
        for (i, key) in crate::decimal_text::key_params(&decimal)
            .into_iter()
            .enumerate()
        {
            if i > 0 {
                self.sql.push_str(", ");
            }
            self.push_raw_param(SqlValue::I64(key));
        }
        self.sql.push(')');
        Ok(())
    }

    /// Append ` ORDER BY …` for `order` (`(field, descending)` pairs; nothing when empty). A
    /// `Decimal` kept as `TEXT` sorts by its six exact key chunks.
    fn render_order(&mut self, model: ModelId, order: &[(&str, bool)]) -> Result<()> {
        for (i, (field, desc)) in order.iter().enumerate() {
            self.sql.push_str(if i == 0 { " ORDER BY " } else { ", " });
            let column = self.column(model, field)?;
            let dir = if *desc { " DESC" } else { " ASC" };
            if column.decimal_text {
                let keys = crate::decimal_text::key_exprs(&self.column_text(0, &column)?);
                let keys: Vec<String> = keys.into_iter().map(|k| format!("{k}{dir}")).collect();
                self.sql.push_str(&keys.join(", "));
            } else {
                self.push_column(0, &column)?;
                self.sql.push_str(dir);
            }
        }
        Ok(())
    }

    /// Render one filter node against `model` (aliased `t{alias}`).
    fn render_filter(&mut self, model: ModelId, alias: usize, node: &FilterNode) -> Result<()> {
        match node {
            FilterNode::Cmp(spec) => {
                let column = self.column(model, spec.field)?;
                if spec.op.is_like() && !column.is_text() {
                    return Err(Error::internal(format!(
                        "`{:?}` is not supported on `{}.{}` — it is not a text column",
                        spec.op,
                        self.model_name(model),
                        spec.field,
                    )));
                }
                let op = match spec.op {
                    FilterOp::Eq => "=",
                    FilterOp::Ne => "<>",
                    FilterOp::Gt => ">",
                    FilterOp::Ge => ">=",
                    FilterOp::Lt => "<",
                    FilterOp::Le => "<=",
                    FilterOp::Like | FilterOp::LikeEscaped => "LIKE",
                    // SQLite has no ILIKE; its LIKE folds ASCII case.
                    FilterOp::ILike | FilterOp::ILikeEscaped => match self.backend {
                        SqlBackend::Sqlite => "LIKE",
                        SqlBackend::Postgres => "ILIKE",
                    },
                };
                if column.decimal_text {
                    return self.push_decimal_cmp(
                        model,
                        alias,
                        spec.field,
                        &column,
                        op,
                        &spec.value,
                    );
                }
                self.push_column(alias, &column)?;
                write!(self.sql, " {op} ").expect("writing to a String cannot fail");
                self.push_param(model, spec.field, &column, &spec.value)?;
                if matches!(spec.op, FilterOp::LikeEscaped | FilterOp::ILikeEscaped) {
                    // `E'\\'` is one backslash on PostgreSQL whatever
                    // `standard_conforming_strings` says; SQLite has no `E''` literals.
                    self.sql.push_str(match self.backend {
                        SqlBackend::Sqlite => " ESCAPE '\\'",
                        SqlBackend::Postgres => " ESCAPE E'\\\\'",
                    });
                }
            }
            FilterNode::Null { field, not } => {
                let column = self.column(model, field)?;
                if !column.nullable {
                    return Err(Error::internal(format!(
                        "`{}.{field}` is not a nullable column, so IS NULL / IS NOT NULL \
                         cannot apply",
                        self.model_name(model)
                    )));
                }
                self.push_column(alias, &column)?;
                self.sql
                    .push_str(if *not { " IS NOT NULL" } else { " IS NULL" });
            }
            FilterNode::InList { field, values, not } => {
                // An empty list is folded away before rendering — `IN ()` to
                // match-nothing, `NOT IN ()` (an empty `is_not_in`) to
                // match-everything; a hand-built spec that smuggles one in fails
                // loudly here.
                if values.is_empty() {
                    return Err(Error::internal(format!(
                        "an empty IN () reached the aggregate SQL renderer for `{}.{field}`",
                        self.model_name(model)
                    )));
                }
                let column = self.column(model, field)?;
                if column.decimal_text {
                    // An exact `IN`: an `OR` of exact equalities (`NULL` never matches).
                    self.sql.push_str(if *not { "NOT (" } else { "(" });
                    for (i, value) in values.iter().enumerate() {
                        if i > 0 {
                            self.sql.push_str(" OR ");
                        }
                        self.push_decimal_cmp(model, alias, field, &column, "=", value)?;
                    }
                    self.sql.push(')');
                    return Ok(());
                }
                self.push_column(alias, &column)?;
                self.sql.push_str(if *not { " NOT IN (" } else { " IN (" });
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        self.sql.push_str(", ");
                    }
                    self.push_param(model, field, &column, value)?;
                }
                self.sql.push(')');
            }
            FilterNode::Any(children) | FilterNode::All(children) => {
                if children.is_empty() {
                    return Err(Error::internal(
                        "an empty combinator reached the aggregate SQL renderer",
                    ));
                }
                let joiner = if matches!(node, FilterNode::Any(_)) {
                    " OR "
                } else {
                    " AND "
                };
                self.sql.push('(');
                for (i, child) in children.iter().enumerate() {
                    if i > 0 {
                        self.sql.push_str(joiner);
                    }
                    self.sql.push('(');
                    self.render_filter(model, alias, child)?;
                    self.sql.push(')');
                }
                self.sql.push(')');
            }
            FilterNode::Parent(scope) => {
                let parent = scope.model;
                let table = self.table_name(parent)?;
                let pk = self.primary_key_columns(parent)?;
                let [key] = pk.as_slice() else {
                    return Err(Error::internal("Expected a single parent key"));
                };
                let fk = self.column(model, scope.field)?;
                let sub = self.next_alias();
                self.push_column(alias, &fk)?;
                self.sql.push_str(" IN (SELECT ");
                self.push_column(sub, key)?;
                write!(self.sql, " FROM {table} AS t{sub}").unwrap();
                for (i, node) in scope.filters.iter().enumerate() {
                    self.sql
                        .push_str(if i == 0 { " WHERE (" } else { " AND (" });
                    self.render_filter(parent, sub, node)?;
                    self.sql.push(')');
                }
                self.sql.push(')');
            }
            FilterNode::Rel {
                relation,
                mode,
                node,
            } => self.render_rel(model, alias, relation, *mode, node)?,
        }
        Ok(())
    }

    /// Render a relation predicate as a correlated `[NOT] EXISTS` subquery — the
    /// `NULL`-safe quantifier shape (`fk = pk` simply never matches an orphan's
    /// `NULL` fk, in both the EXISTS and the NOT EXISTS direction).
    fn render_rel(
        &mut self,
        model: ModelId,
        alias: usize,
        relation: &str,
        mode: RelMode,
        child_filter: &FilterNode,
    ) -> Result<()> {
        let root = self.app.model(model).as_root_unwrap();
        let unsupported = |me: &Self| {
            Error::internal(format!(
                "`{}` has no #[has_many] relation `{relation}` to quantify with \
                 `.any()`/`.none()`",
                me.model_name(model)
            ))
        };
        let field = root
            .field_by_name(relation)
            .ok_or_else(|| unsupported(self))?;
        let FieldTy::Has(has) = &field.ty else {
            return Err(unsupported(self));
        };
        if !has.is_many() {
            return Err(unsupported(self));
        }
        let child_model = has.target;
        let pair = self.app.field(has.pair_id);
        let FieldTy::BelongsTo(belongs_to) = &pair.ty else {
            return Err(Error::internal(format!(
                "the `has_many` pair of `{}.{relation}` is not a belongs_to field — \
                 cannot resolve the FK linkage",
                self.model_name(model)
            )));
        };

        let child_alias = self.next_alias();
        let child_table = self.table_name(child_model)?;
        if mode == RelMode::None {
            self.sql.push_str("NOT ");
        }
        write!(
            self.sql,
            "EXISTS (SELECT 1 FROM {child_table} AS t{child_alias} WHERE "
        )
        .expect("writing to a String cannot fail");
        for fk_field in &belongs_to.foreign_key.fields {
            // `child.fk = parent.pk` — resolved by field *id* from the schema's own
            // linkage, the same source of truth Toasty's include machinery uses.
            let source = self.column_by_id(child_model, fk_field.source.index)?;
            let target = self.column_by_id(model, fk_field.target.index)?;
            self.push_column(child_alias, &source)?;
            self.sql.push_str(" = ");
            self.push_column(alias, &target)?;
            self.sql.push_str(" AND ");
        }
        self.sql.push('(');
        self.render_filter(child_model, child_alias, child_filter)?;
        self.sql.push_str("))");
        Ok(())
    }

    /// Resolve a column by the app field *index* (for FK linkage, where the schema
    /// hands us `FieldId`s rather than names).
    fn column_by_id(&self, model: ModelId, index: usize) -> Result<ResolvedColumn> {
        let mapped = self
            .mapping
            .model(model)
            .fields
            .get(index)
            .and_then(mapping::Field::as_primitive)
            .ok_or_else(|| {
                Error::internal(format!(
                    "FK field #{index} of `{}` is not a scalar column",
                    self.model_name(model)
                ))
            })?;
        let column = self.db.column(mapped.column);
        let uuid_field = self
            .app
            .model(model)
            .as_root_unwrap()
            .fields
            .get(index)
            .is_some_and(is_uuid_field);
        quote_ident(&column.name)?;
        let decimal_field = self
            .app
            .model(model)
            .as_root_unwrap()
            .fields
            .get(index)
            .is_some_and(is_decimal_field);
        ResolvedColumn::new(column, uuid_field, decimal_field)
    }

    /// Append ` WHERE …` for the spec's AND-combined filter trees (nothing when
    /// there are no filters).
    fn render_where(&mut self, model: ModelId, filters: &[FilterNode]) -> Result<()> {
        for (i, node) in filters.iter().enumerate() {
            self.sql.push_str(if i == 0 { " WHERE " } else { " AND " });
            self.sql.push('(');
            self.render_filter(model, 0, node)?;
            self.sql.push(')');
        }
        Ok(())
    }
}

/// Quote an identifier from the schema. Identifiers originate in Rust field/struct
/// names (no quotes possible); the check is defense in depth, not an expected path.
fn quote_ident(name: &str) -> Result<String> {
    if name.contains('"') {
        return Err(Error::internal(format!(
            "refusing to render SQL identifier containing a quote: {name:?}"
        )));
    }
    Ok(format!("\"{name}\""))
}

/// The cast wrapping that makes an aggregate decodable on both backends (see the
/// module docs); `Text` aggregates need none.
fn cast_expr(backend: SqlBackend, inner: &str, out: ScalarKind) -> Result<String> {
    Ok(match out {
        ScalarKind::Int => format!("CAST({inner} AS BIGINT)"),
        ScalarKind::Float => match backend {
            SqlBackend::Sqlite => format!("CAST({inner} AS REAL)"),
            SqlBackend::Postgres => format!("CAST({inner} AS DOUBLE PRECISION)"),
        },
        ScalarKind::Text => inner.to_string(),
        // `SUM`/`AVG`/`MIN`/`MAX` over `numeric` return `numeric`, which can pass the 96-bit
        // range of a `Decimal` (a `SUM` of large values). The PostgreSQL driver panics when it
        // decodes such a cell, so the value comes back as text, and `FromSqlScalar` parses it.
        ScalarKind::Decimal => match backend {
            SqlBackend::Postgres => format!("CAST({inner} AS TEXT)"),
            SqlBackend::Sqlite => inner.to_string(),
        },
        ScalarKind::Bool | ScalarKind::Uuid => {
            return Err(Error::internal(
                "no aggregate produces a boolean or a uuid — this is a rush bug",
            ));
        }
    })
}

/// Whether `func` over a column of `kind` can give a value of kind `out`.
fn agg_compatible(func: AggFunc, kind: ScalarKind, out: ScalarKind) -> bool {
    match func {
        AggFunc::Sum => {
            kind == out
                && matches!(
                    kind,
                    ScalarKind::Int | ScalarKind::Float | ScalarKind::Decimal
                )
        }
        AggFunc::Avg => {
            (out == ScalarKind::Float && matches!(kind, ScalarKind::Int | ScalarKind::Float))
                || (out == ScalarKind::Decimal && kind == ScalarKind::Decimal)
        }
        AggFunc::Min | AggFunc::Max => {
            kind == out
                && matches!(
                    kind,
                    ScalarKind::Int | ScalarKind::Float | ScalarKind::Text | ScalarKind::Decimal
                )
        }
    }
}

/// Render `SELECT <func>(column) FROM <table> WHERE <filters>` and collect the bind
/// parameters. Checks func/column-type compatibility (unreachable through the typed
/// [`FieldRef`](crate::FieldRef) ops; guards hand-built handles, exactly like the
/// typed query bridge does).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_scalar(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    func: AggFunc,
    column: &str,
    out: ScalarKind,
) -> Result<(String, Vec<SqlValue>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let resolved = renderer.column(model, column)?;
    let kind = resolved.kind().ok_or_else(|| {
        Error::internal(format!(
            "`{}.{column}` has a column type outside the aggregate set",
            renderer.model_name(model)
        ))
    })?;
    let compatible = agg_compatible(func, kind, out);
    if !compatible {
        return Err(Error::internal(format!(
            "{}({}) is not supported on `{}.{column}` — the column's type doesn't fit the \
             aggregate (sum/avg need a numeric column; min/max numeric or text)",
            func.sql_name(),
            column,
            renderer.model_name(model),
        )));
    }

    let table = renderer.table_name(model)?;
    let quoted_column = quote_ident(&resolved.name)?;
    let select = if pg_decimal_avg(backend, func, out) {
        format!("CAST(SUM(t0.{quoted_column}) AS TEXT), CAST(COUNT(t0.{quoted_column}) AS BIGINT)")
    } else {
        let inner = format!("{}(t0.{quoted_column})", func.sql_name());
        cast_expr(backend, &inner, out)?
    };
    write!(renderer.sql, "SELECT {select} FROM {table} AS t0")
        .expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    Ok((renderer.sql, renderer.params))
}

/// Run `SUM`/`AVG`/`MIN`/`MAX` over a `Decimal` that SQLite keeps as `TEXT`, exactly.
///
/// `SUM` and `AVG` add each of the six key chunks of [`crate::decimal_text`] in SQL, then add
/// the carries in Rust: one row comes back, however many rows match. `MIN` and `MAX` sort by the
/// key and read the first text. The result is the value a PostgreSQL `numeric` would give.
async fn execute_decimal_text_scalar(
    conn: &mut Conn<'_>,
    schema: &toasty_core::Schema,
    model: ModelId,
    filters: &[FilterNode],
    func: AggFunc,
    column: &str,
) -> Result<SqlValue> {
    let mut renderer =
        SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, SqlBackend::Sqlite);
    let resolved = renderer.column(model, column)?;
    let table = renderer.table_name(model)?;
    let col = renderer.column_text(0, &resolved)?;
    let keys = crate::decimal_text::key_exprs(&col);
    match func {
        AggFunc::Sum | AggFunc::Avg => {
            let sums: Vec<String> = keys.iter().map(|k| format!("SUM({k})")).collect();
            write!(
                renderer.sql,
                "SELECT {}, COUNT({col}), SUM({}) FROM {table} AS t0",
                sums.join(", "),
                crate::decimal_text::malformed_expr(&col)
            )
            .expect("writing to a String cannot fail");
            renderer.render_where(model, filters)?;
            let model_name = renderer.model_name(model);
            let rows = run_on(
                conn.exec(),
                renderer.sql,
                renderer.params,
                vec![SqlType::I64; crate::decimal_text::CHUNKS + 2],
            )
            .await?;
            let row = rows
                .into_iter()
                .next()
                .ok_or_else(|| Error::internal("aggregate SELECT returned no row"))?;
            let SqlValue::Record(cells) = row else {
                return Err(decode_err("a row of sums", &row));
            };
            let mut cells = cells.into_iter();
            let mut sums = [0_i128; crate::decimal_text::CHUNKS];
            for sum in &mut sums {
                *sum = match cells.next() {
                    Some(SqlValue::I64(n)) => i128::from(n),
                    Some(SqlValue::Null) | None => 0,
                    Some(other) => return Err(decode_err("an integer sum", &other)),
                };
            }
            let count = match cells.next() {
                Some(SqlValue::I64(n)) => n,
                Some(other) => return Err(decode_err("a count", &other)),
                None => 0,
            };
            let malformed = match cells.next() {
                Some(SqlValue::I64(n)) => n,
                Some(SqlValue::Null) | None => 0,
                Some(other) => return Err(decode_err("a count", &other)),
            };
            if malformed > 0 {
                return Err(Error::internal(format!(
                    "{malformed} row(s) of `{}.{column}` hold a text that is not a plain decimal \
                     (such as `1e5` or `+5`, written by another tool), so the {} cannot be exact. \
                     Rewrite those rows as plain decimal text",
                    model_name,
                    func.sql_name().to_lowercase(),
                )));
            }
            if count == 0 {
                return Ok(SqlValue::Null);
            }
            let total = crate::decimal_text::combine_sums(sums)?;
            let value = if func == AggFunc::Avg {
                total.checked_div(Decimal::from(count)).ok_or_else(|| {
                    Error::internal("the average of this `Decimal` column overflows")
                })?
            } else {
                total
            };
            Ok(SqlValue::String(value.to_string()))
        }
        AggFunc::Min | AggFunc::Max => {
            write!(renderer.sql, "SELECT {col} FROM {table} AS t0")
                .expect("writing to a String cannot fail");
            renderer.render_where(model, filters)?;
            renderer.sql.push_str(if filters.is_empty() {
                " WHERE "
            } else {
                " AND "
            });
            write!(renderer.sql, "{col} IS NOT NULL").expect("writing to a String cannot fail");
            let dir = if func == AggFunc::Min { "ASC" } else { "DESC" };
            let order: Vec<String> = keys.iter().map(|k| format!("{k} {dir}")).collect();
            write!(renderer.sql, " ORDER BY {} LIMIT 1", order.join(", "))
                .expect("writing to a String cannot fail");
            let rows = run_on(
                conn.exec(),
                renderer.sql,
                renderer.params,
                vec![SqlType::String],
            )
            .await?;
            match rows.into_iter().next() {
                Some(row) => first_field(row),
                None => Ok(SqlValue::Null),
            }
        }
    }
}

/// Render `SELECT <primary key> FROM <table> WHERE <filters> ORDER BY … LIMIT … OFFSET …`:
/// the first phase of a query that compares or sorts a SQLite `Decimal` (see
/// [`select_ids_on`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_select_ids(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    order: &[(&str, bool)],
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<(String, Vec<SqlValue>, ResolvedColumn)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let pk = match renderer.primary_key_columns(model)?.as_slice() {
        [pk] => pk.clone(),
        _ => {
            return Err(Error::internal(format!(
                "`{}` has no single primary key column, so a Decimal query cannot select its rows",
                renderer.model_name(model)
            )));
        }
    };
    let table = renderer.table_name(model)?;
    write!(
        renderer.sql,
        "SELECT {} FROM {table} AS t0",
        renderer.column_text(0, &pk)?
    )
    .expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    renderer.render_order(model, order)?;
    match (limit, offset) {
        (Some(l), Some(o)) => write!(renderer.sql, " LIMIT {l} OFFSET {o}"),
        (Some(l), None) => write!(renderer.sql, " LIMIT {l}"),
        (None, Some(o)) => write!(renderer.sql, " LIMIT -1 OFFSET {o}"),
        (None, None) => Ok(()),
    }
    .expect("writing to a String cannot fail");
    Ok((renderer.sql, renderer.params, pk))
}

/// The keys of the rows that match `filters` in `order`, windowed by `limit`/`offset`, as the
/// query builder's own [`Value`]s. SQLite only: the comparison and the sort of a `Decimal` run
/// in SQL through the exact key of [`crate::decimal_text`]. The caller loads the rows by key.
pub(crate) async fn select_ids_on<R: Resource>(
    exec: &mut dyn toasty::Executor,
    filters: &[FilterNode],
    order: &[(&str, bool)],
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<Vec<Value>> {
    let model = R::rush_model_id().ok_or_else(aggregate_unsupported::<R>)?;
    let schema = exec.schema().clone();
    let (sql, params, pk) = render_select_ids(
        &schema.app,
        &schema.db,
        &schema.mapping,
        SqlBackend::Sqlite,
        model,
        filters,
        order,
        limit,
        offset,
    )?;
    // A uuid key is read by its runtime storage class (see `execute_group_count`).
    let rows = run_on(exec, sql, params, Vec::new()).await?;
    rows.into_iter()
        .map(|row| {
            let cell = first_field(row)?;
            if pk.uuid.is_some() {
                Uuid::from_sql_scalar(&cell).map(Value::Uuid)
            } else {
                i64::from_sql_scalar(&cell).map(Value::Int)
            }
        })
        .collect()
}

/// `SELECT COUNT(*)` over `filters`, for a SQLite query that compares a `Decimal`.
pub(crate) async fn count_on<R: Resource>(
    exec: &mut dyn toasty::Executor,
    filters: &[FilterNode],
) -> Result<u64> {
    let model = R::rush_model_id().ok_or_else(aggregate_unsupported::<R>)?;
    let schema = exec.schema().clone();
    let mut renderer =
        SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, SqlBackend::Sqlite);
    let table = renderer.table_name(model)?;
    write!(renderer.sql, "SELECT COUNT(*) FROM {table} AS t0")
        .expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    let rows = run_on(exec, renderer.sql, renderer.params, vec![SqlType::I64]).await?;
    let row = rows
        .into_iter()
        .next()
        .ok_or_else(|| Error::internal("count SELECT returned no row"))?;
    match first_field(row)? {
        SqlValue::I64(n) if n >= 0 => Ok(n as u64),
        other => Err(decode_err("a non-negative count", &other)),
    }
}

/// Render `DELETE FROM <table> WHERE <filters>` and collect the bind parameters —
/// the bulk-delete path ([`Query::destroy_all`](crate::Query::destroy_all)/[`purge_all`](crate::Query::purge_all)). Reuses
/// the exact filter translation the aggregates use; the root table is referenced
/// by name (no alias) because SQLite's `DELETE` cannot alias its target.
pub(crate) fn render_delete_all(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    returning: &[ResolvedColumn],
) -> Result<(String, Vec<SqlValue>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    write!(renderer.sql, "DELETE FROM {table}").expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    renderer.render_returning(returning)?;
    Ok((renderer.sql, renderer.params))
}

/// Render `SELECT 1 FROM <table> WHERE <filters> LIMIT <limit>`: the bounded probe a bulk
/// write runs before it asks for `RETURNING`. The scan stops after `limit` rows, so it costs
/// little even when the write matches millions of rows.
pub(crate) fn render_probe(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    limit: usize,
) -> Result<(String, Vec<SqlValue>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    write!(renderer.sql, "SELECT 1 FROM {table}").expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    write!(renderer.sql, " LIMIT {limit}").expect("writing to a String cannot fail");
    Ok((renderer.sql, renderer.params))
}

/// Render `SELECT <select_field> FROM <table> WHERE <filters>` — for
/// [`Query::delete_unless_last`](crate::query::Query::delete_unless_last).
///
/// This is *not* an aggregate SELECT: it exists to (a) identify the row(s)
/// `filters` matches, and (b) read `select_field`'s value off whatever it
/// finds — used both to read the target row's own sibling-scoping value
/// (never a caller-supplied bind — see [`execute_delete_unless_last`]'s doc
/// for why that matters) and, called again with a sibling-scoped filter, to
/// lock every sibling row so a second, concurrently racing call genuinely
/// blocks instead of evaluating against a stale, pre-delete view.
///
/// `lock = true` appends `ORDER BY <the table's primary key>` and, on
/// PostgreSQL, `FOR UPDATE`. **The `ORDER BY` is belt-and-braces determinism,
/// not load-bearing.** An earlier design had a *separate* lock in step 2 (the
/// target row, before the sibling-group lock) — two concurrent calls
/// targeting two different sibling rows could each lock their own target
/// first, then request the other's sibling-group lock, acquiring the two
/// rows in opposite order: a genuine lock-order cycle, which PostgreSQL
/// detected and killed one side of with `deadlock detected`. That is why the
/// `ORDER BY` was added, and why step 2 no longer locks at all (see
/// [`execute_delete_unless_last`]'s doc). With step 2 unlocked, two racing
/// calls' lock sets in step 3 are either identical (same sibling group, same
/// `WHERE`, same scan order) or disjoint (different groups never contend at
/// all) — a lock-order cycle does not appear constructible from this shape,
/// and removing the `ORDER BY` fails no test in this crate's race harness
/// (2-, 3-, and 5-way SQLite/PostgreSQL races, zero deadlocks either way).
/// The clause stays for cheap, free determinism (both racers scan the group
/// in the same order, so PostgreSQL's `FOR UPDATE` wait queue behaves
/// predictably) — not because a deadlock has been demonstrated without it.
/// SQLite has no row-lock syntax to add here (the `ORDER BY` is harmless but
/// unnecessary) — `execute_delete_unless_last` instead opens the whole
/// transaction with `BEGIN IMMEDIATE`, which grabs SQLite's single write lock
/// before any statement in the transaction runs, so there is only ever one
/// writer to order.
///
/// Returns the resolved column's [`ScalarKind`] alongside the SQL so the
/// caller can pick a decode hint without a second schema lookup.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_select_locked(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    select_field: &str,
    lock: bool,
) -> Result<(String, Vec<SqlValue>, ScalarKind)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let table_id = mapping.model(model).table;
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    let column = renderer.column(model, select_field)?;
    let kind = column.kind().ok_or_else(|| {
        Error::internal(format!(
            "`{}.{select_field}` has a column type delete_unless_last's sibling guard \
             cannot compare — needs an int/float/text/uuid column",
            renderer.model_name(model)
        ))
    })?;
    let quoted = quote_ident(&column.name)?;
    write!(renderer.sql, "SELECT {quoted} FROM {table}").expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    if lock {
        if let Some(pk) = db.table(table_id).primary_key_columns().next() {
            let pk_quoted = quote_ident(&pk.name)?;
            write!(renderer.sql, " ORDER BY {pk_quoted}").expect("writing to a String cannot fail");
        }
        if backend == SqlBackend::Postgres {
            renderer.sql.push_str(" FOR UPDATE");
        }
    }
    Ok((renderer.sql, renderer.params, kind))
}

/// Render `SELECT <select_field>, <primary key columns…> FROM <table> WHERE
/// <filters>` — [`execute_delete_unless_last`]'s step 2. Selects the
/// sibling-scoping value **and** the target row's own primary key in one
/// unlocked read, so step 4 can bind its `DELETE` to the exact row this step
/// identified (a primary-key equality) instead of re-running `filters` —
/// which a concurrent `INSERT` arriving after step 3's lock could also match,
/// widening the delete beyond the one row step 2 found and step 3 locked. See
/// [`execute_delete_unless_last`]'s doc for the full account.
///
/// Returns the sibling-field's [`ScalarKind`] (for the step-2 decode hint)
/// alongside the resolved primary-key columns (for both the decode hints and,
/// once the row comes back, [`render_delete_by_pk`]'s bind).
pub(crate) fn render_select_target(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    select_field: &str,
) -> Result<(String, Vec<SqlValue>, ScalarKind, Vec<ResolvedColumn>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    let column = renderer.column(model, select_field)?;
    let kind = column.kind().ok_or_else(|| {
        Error::internal(format!(
            "`{}.{select_field}` has a column type delete_unless_last's sibling guard \
             cannot compare — needs an int/float/text/uuid column",
            renderer.model_name(model)
        ))
    })?;
    let quoted = quote_ident(&column.name)?;

    let pk_columns = renderer.primary_key_columns(model)?;
    if pk_columns.is_empty() {
        return Err(Error::internal(format!(
            "`{}` has no primary key column — delete_unless_last cannot bind its DELETE \
             to a specific row without one",
            renderer.model_name(model)
        )));
    }

    write!(renderer.sql, "SELECT {quoted}").expect("writing to a String cannot fail");
    for pk in &pk_columns {
        let pk_quoted = quote_ident(&pk.name)?;
        write!(renderer.sql, ", {pk_quoted}").expect("writing to a String cannot fail");
    }
    write!(renderer.sql, " FROM {table}").expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    Ok((renderer.sql, renderer.params, kind, pk_columns))
}

/// Render `DELETE FROM <table> WHERE (<filters>) AND (<primary key> = ? […])`
/// — [`execute_delete_unless_last`]'s step 4. `pk` is the primary-key
/// column(s)/value(s) [`render_select_target`] read off the row step 2
/// identified (and step 3, for [`SiblingGuard::Require`](crate::query::SiblingGuard::Require),
/// locked as a member of its own sibling group) — bound here as ordinary
/// parameters, **not** re-derived from `filters`. Re-running `filters` alone
/// would let a row a concurrent `INSERT` added *after* step 3's lock — which
/// is therefore unlocked and, if it happens to match `filters` too — get
/// swept into the same `DELETE`, stripping the sibling group further than
/// the one row this call actually verified. A primary-key equality cannot be
/// widened by a concurrent insert: it names one row by identity, not by
/// predicate. `filters` is still ANDed in (not replaced) so any owner-scoping
/// it carries keeps applying.
///
/// That ANDing is **not** purely redundant belt-and-braces on top of the
/// primary key — it is load-bearing against a *different*, still-open race:
/// a concurrent `UPDATE` of `sibling_field` itself (not an `INSERT`) between
/// step 3's lock and this `DELETE`. On PostgreSQL, if that `UPDATE` moves the
/// target row out of the sibling group step 3 locked and into a different,
/// disjoint one, the row-level EPQ re-check drops it from step 3's locked
/// result set — step 3 then sees only the *other*, unmoved siblings, which
/// still satisfies "more than one survivor", so the guard passes for a group
/// the target row has already left. The primary key alone would still delete
/// it — it does still name that one row by identity — potentially stripping
/// its *new* group (which this call never examined) to zero. An owner/group
/// filter ANDed in from `filters` (e.g. `user_id = U`, re-evaluated by
/// PostgreSQL against the row's *current*, post-`UPDATE` values) is what
/// stops that: it no longer matches once the row's scoping value has
/// changed, so the `DELETE` affects zero rows instead of deleting a
/// reparented row out from under a group it just joined. Reproduced on real
/// PostgreSQL at 197/200 rounds when `filters` carries no such scoping
/// predicate (a bare primary-key equality only, as `delete_unless_last`'s
/// public contract technically permits) — see `Query::delete_unless_last`'s
/// doc for the honest statement of this gap and why it is not closed here.
/// A caller whose filters AND `id = X` with `user_id = U` is not exposed to
/// it: a reparented row no longer matches, and the `DELETE` is a no-op.
pub(crate) fn render_delete_by_pk(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    pk: Vec<(ResolvedColumn, SqlValue)>,
) -> Result<(String, Vec<SqlValue>)> {
    if pk.is_empty() {
        return Err(Error::internal(
            "delete_unless_last: no primary key value to bind the DELETE to — this is a \
             rush bug in render_select_target/render_delete_by_pk",
        ));
    }
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    write!(renderer.sql, "DELETE FROM {table}").expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    renderer.sql.push_str(if filters.is_empty() {
        " WHERE "
    } else {
        " AND "
    });
    renderer.sql.push('(');
    for (i, (column, value)) in pk.into_iter().enumerate() {
        if i > 0 {
            renderer.sql.push_str(" AND ");
        }
        renderer.push_column(0, &column)?;
        renderer.sql.push_str(" = ");
        renderer.push_raw_param(value);
    }
    renderer.sql.push(')');
    Ok((renderer.sql, renderer.params))
}

/// Convert a raw-SQL result value back into the query-builder's own [`Value`] —
/// used to turn the sibling column's value, just read off the locked target
/// row, into a fresh [`FilterNode::Cmp`] for the sibling lock/count query.
fn sql_value_to_filter_value(value: SqlValue, kind: ScalarKind) -> Result<Value> {
    // A uuid sibling was read by the column's storage (bytes, native or text); turn it
    // back into a `Value::Uuid` so the sibling query binds it by storage again.
    if kind == ScalarKind::Uuid && !matches!(value, SqlValue::Null) {
        return Uuid::from_sql_scalar(&value).map(Value::Uuid);
    }
    match value {
        SqlValue::String(s) => Ok(Value::Text(s)),
        SqlValue::I64(i) => Ok(Value::Int(i)),
        SqlValue::F64(f) => Ok(Value::Float(f)),
        SqlValue::F32(f) => Ok(Value::Float(f64::from(f))),
        SqlValue::Bool(b) => Ok(Value::Bool(b)),
        SqlValue::Null => Ok(Value::Null),
        other => Err(decode_err(
            "a sibling-grouping value (int/float/text/bool/uuid)",
            &other,
        )),
    }
}

/// Render `UPDATE <table> SET col = ?, … WHERE <filters>` and collect the bind
/// parameters — the bulk-update path ([`Query::update_all`](crate::Query::update_all)).
/// Each set target is resolved through the model schema like any filter column, and
/// its value is type-checked against the column before it becomes a bound parameter
/// (SQLite would otherwise coerce silently).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_update_all(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    sets: &[(String, Value)],
    lock_version: Option<&str>,
    returning: &[ResolvedColumn],
) -> Result<(String, Vec<SqlValue>)> {
    if sets.is_empty() {
        return Err(Error::internal(
            "update_all has no changes to apply — the changeset set no fields",
        ));
    }
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    write!(renderer.sql, "UPDATE {table} SET ").expect("writing to a String cannot fail");
    for (i, (field, value)) in sets.iter().enumerate() {
        if i > 0 {
            renderer.sql.push_str(", ");
        }
        let column = renderer.column(model, field)?;
        let quoted = quote_ident(&column.name)?;
        // Bare column name in SET (an alias/table prefix is invalid there).
        write!(renderer.sql, "{quoted} = ").expect("writing to a String cannot fail");
        match value {
            Value::Null => {
                if !column.nullable {
                    return Err(Error::internal(format!(
                        "update_all cannot set `{}.{field}` to NULL — the column is not \
                         nullable",
                        renderer.model_name(model)
                    )));
                }
                renderer.sql.push_str("NULL");
            }
            other => {
                let compatible = matches!(
                    (column.kind(), other),
                    (Some(ScalarKind::Int), Value::Int(_))
                        | (Some(ScalarKind::Float), Value::Int(_) | Value::Float(_))
                        | (Some(ScalarKind::Text), Value::Text(_))
                        | (Some(ScalarKind::Bool), Value::Bool(_))
                        | (Some(ScalarKind::Uuid), Value::Uuid(_))
                        | (Some(ScalarKind::Decimal), Value::Decimal(_))
                        // SQLite keeps a decimal as `TEXT` (see `push_param`).
                        | (Some(ScalarKind::Text), Value::Decimal(_))
                );
                if !compatible {
                    return Err(Error::internal(format!(
                        "update_all: the value for `{}.{field}` does not match the \
                         column's type — build the changeset with typed `put`s (or the \
                         `cast_*` helpers) so the write can't be silently coerced",
                        renderer.model_name(model)
                    )));
                }
                renderer.push_param(model, field, &column, other)?;
            }
        }
    }
    if let Some(field) = lock_version {
        let quoted = quote_ident(&renderer.column(model, field)?.name)?;
        write!(renderer.sql, ", {quoted} = {quoted} + 1").expect("writing to a String cannot fail");
    }
    renderer.render_where(model, filters)?;
    renderer.render_returning(returning)?;
    Ok((renderer.sql, renderer.params))
}

/// Error for a bulk write on a resource that reports no Toasty model id (see
/// [`aggregate_unsupported`]).
fn bulk_unsupported<R: Resource>() -> Error {
    Error::internal(format!(
        "`{}` does not support bulk writes — destroy_all/update_all resolve the backing \
         table through the Toasty model id that #[derive(Resource)] reports; either \
         declare the model with #[derive(Resource)] or write the SQL through `repo.db()`",
        R::resource_schema().name
    ))
}

/// Run a rendered write on a caller-supplied executor (an open transaction) and return the
/// affected-row count — see [`run_on`] for why the bulk writes need this.
async fn run_statement_on(
    executor: &mut dyn toasty::Executor,
    sql: String,
    params: Vec<SqlValue>,
) -> Result<u64> {
    let mut stmt = toasty::sql::statement(sql);
    for param in params {
        stmt = stmt.bind(param);
    }
    stmt.exec(executor).await.map_err(map_toasty_err)
}

/// The rows a bulk write touched: how many, and (when collected) which.
pub(crate) struct Touched {
    /// The number of rows written or removed.
    pub(crate) rows: u64,
    /// Each row's id and parent key, when the statement returned them and there were at most
    /// [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS) of them; `None` otherwise (not asked
    /// for, a composite key, past the cap, or a cell that could not be read as an id): the
    /// caller then reports the write coarsely.
    pub(crate) ids: Option<Vec<TouchedRow>>,
}

/// One row a bulk write touched.
pub(crate) struct TouchedRow {
    pub(crate) id: AnyId,
    /// The row's `#[rush(parent)]` key.
    pub(crate) parent: Option<AnyId>,
}

/// The columns a bulk write `RETURNING`s for its change notice: the single-column primary
/// key, then the `#[rush(parent)]` column when `R` has one. Empty (no `RETURNING`) for a
/// composite or missing key.
fn returning_columns<R: Resource>(
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
) -> Vec<ResolvedColumn> {
    let renderer = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let Ok(mut columns) = renderer.primary_key_columns(model) else {
        return Vec::new();
    };
    if columns.len() != 1 {
        return Vec::new();
    }
    if let Some(link) = R::RUSH_PARENT {
        match renderer.column(model, link.field) {
            Ok(column) => columns.push(column),
            Err(_) => return Vec::new(),
        }
    }
    columns
}

/// An id read off a `RETURNING` cell: a uuid by the column's storage, else an integer.
fn returned_id(cell: &SqlValue, column: &ResolvedColumn) -> Option<AnyId> {
    match (column.uuid, cell) {
        (_, SqlValue::Null) => None,
        (Some(_), cell) => Uuid::from_sql_scalar(cell).ok().map(AnyId::Uuid),
        (None, SqlValue::I64(n)) => Some(AnyId::Int(*n)),
        _ => None,
    }
}

/// Read the rows a `RETURNING` bulk statement returned as ids. `None` if any row cannot be
/// read: the write is already done, so the notice just goes out coarse.
fn returned_rows(rows: Vec<SqlValue>, columns: &[ResolvedColumn]) -> Option<Vec<TouchedRow>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let cells: Vec<SqlValue> = match row {
            SqlValue::Record(record) => record.into_iter().collect(),
            single if columns.len() == 1 => vec![single],
            _ => return None,
        };
        if cells.len() != columns.len() {
            return None;
        }
        let id = returned_id(&cells[0], &columns[0])?;
        let parent = match columns.get(1) {
            Some(column) => Some(returned_id(&cells[1], column)?),
            None => None,
        };
        out.push(TouchedRow { id, parent });
    }
    Some(out)
}

/// Run a bulk statement on a caller-supplied executor (a pooled connection or an open
/// transaction), with `RETURNING` when `columns` is non-empty, and fold what comes back into
/// a [`Touched`].
async fn run_bulk_on(
    exec: &mut dyn toasty::Executor,
    backend: SqlBackend,
    sql: String,
    params: Vec<SqlValue>,
    columns: &[ResolvedColumn],
) -> Result<Touched> {
    if columns.is_empty() {
        let rows = run_statement_on(exec, sql, params).await?;
        return Ok(Touched { rows, ids: None });
    }
    // SQLite decodes a read that touches a uuid by each cell's storage class (see
    // `group_count`); PostgreSQL decodes by the typed hints.
    let infer = backend == SqlBackend::Sqlite;
    let hints = if infer {
        Vec::new()
    } else {
        columns
            .iter()
            .map(|c| c.decode_hint(c.kind().unwrap_or(ScalarKind::Int)))
            .collect()
    };
    let rows = run_on(exec, sql, params, hints).await?;
    let count = rows.len();
    let ids = if count <= crate::changes::MAX_BULK_IDS {
        returned_rows(rows, columns)
    } else {
        None
    };
    Ok(Touched {
        rows: count as u64,
        ids,
    })
}

/// The `RETURNING` columns of a bulk write, or none when the write may touch more than
/// [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS) rows. `RETURNING` sends every affected id to
/// the application, whatever the cap, so a purge of millions of rows would hold millions of
/// ids in memory. A bounded probe (`SELECT 1 … LIMIT cap + 1`, same filters) decides first.
/// A probe that fails gives no columns: the notice goes out coarse, and the write runs as
/// before. Rows that a concurrent writer adds between the probe and the write can still push
/// the returned rows past the cap; the notice is then coarse too.
async fn bounded_returning<R: Resource>(
    conn: &mut Conn<'_>,
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
) -> Result<Vec<ResolvedColumn>> {
    let columns = returning_columns::<R>(schema, backend, model);
    if columns.is_empty() {
        return Ok(columns);
    }
    let cap = crate::changes::MAX_BULK_IDS;
    let Ok((sql, params)) = render_probe(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        cap + 1,
    ) else {
        return Ok(Vec::new());
    };
    match run_on(conn.exec(), sql, params, vec![SqlType::I64]).await {
        Ok(rows) if rows.len() <= cap => Ok(columns),
        // A failed probe inside a caller's transaction would have failed the write too (and
        // PostgreSQL has aborted the transaction): surface it. Outside one, the write runs
        // without `RETURNING` and its notice goes out coarse.
        Err(e) if conn.in_tx() => Err(e),
        _ => Ok(Vec::new()),
    }
}

/// Execute a bulk `DELETE` for resource `R`; returns the rows removed. With `collect`, the
/// statement `RETURNING`s the removed ids (see [`Touched`]).
///
/// A model with declared relations cascades, as a single destroy does (see
/// [`read_cascade`]): the same hops, so the same delete or detach per table. The statements run
/// in one transaction, in this order:
///
/// 1. capture the matched root rows (their keys and join columns) in a temporary table: one
///    `INSERT … SELECT` with the bulk filters, so owner, parent and policy scoping apply;
/// 2. read what each path reaches, for the notices (a bounded `SELECT` per table);
/// 3. delete or detach each table from the leaves up, so each statement still finds the rows
///    between it and the root;
/// 4. delete the root rows, with the `RETURNING` of the notice.
///
/// Step 1 is why the order is safe: the children are chosen by the captured rows, not by the
/// bulk filter, which a relation predicate or a detached key could otherwise change before the
/// root delete runs. A model without relations skips all of it: one statement, as before.
pub(crate) async fn execute_delete_all<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    collect: bool,
    notify: bool,
) -> Result<(Touched, Vec<Cascaded>)> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(bulk_unsupported::<R>)?;
    let schema = conn.schema();
    let first = cascade_hops(&schema, model, &[], MAX_CASCADE_DEPTH);
    if !first.is_empty() {
        let mut tx = conn.begin().await?;
        let done = cascade_delete_all::<R>(
            &mut tx, &schema, backend, model, filters, collect, notify, &first,
        )
        .await;
        return match done {
            Ok(done) => {
                tx.commit().await.map_err(map_toasty_err)?;
                Ok(done)
            }
            Err(e) => {
                rollback(tx).await;
                Err(e)
            }
        };
    }
    // No relation of its own, but another table may still require it: name those rows
    // before the foreign key refuses the delete. No filter selects every row, as a key that
    // is not null does.
    if has_blockers(&schema, model) {
        let node = (!filters.is_empty()).then(|| FilterNode::All(filters.to_vec()));
        let source = node
            .as_ref()
            .map_or(CascadeRoot::Every, CascadeRoot::Filter);
        let in_tx = conn.in_tx();
        ensure_roots_unreferenced::<R>(conn.exec(), &schema, model, source, in_tx).await?;
    }
    let columns = if collect {
        bounded_returning::<R>(conn, &schema, backend, model, filters).await?
    } else {
        Vec::new()
    };
    let (sql, params) = render_delete_all(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        &columns,
    )?;
    let touched = run_bulk_on(conn.exec(), backend, sql, params, &columns).await?;
    Ok((touched, Vec::new()))
}

/// [`ensure_unreferenced`] for the rows a bulk delete selects.
async fn ensure_roots_unreferenced<R: Resource>(
    exec: &mut dyn toasty::Executor,
    schema: &toasty_core::Schema,
    model: ModelId,
    source: CascadeRoot<'_>,
    in_tx: bool,
) -> Result<()> {
    if !has_blockers(schema, model) {
        return Ok(());
    }
    let blockers = read_blockers(exec, model, source, in_tx, None).await;
    if blockers.is_empty() {
        Ok(())
    } else {
        Err(blocked_error::<R>(&blockers, true))
    }
}

/// The body of [`execute_delete_all`] for a model with relations, on its open transaction.
#[allow(clippy::too_many_arguments)]
async fn cascade_delete_all<R: Resource>(
    tx: &mut toasty::db::Transaction<'_>,
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    collect: bool,
    notify: bool,
    first: &[Vec<Hop>],
) -> Result<(Touched, Vec<Cascaded>)> {
    let matched = capture_roots(tx, schema, backend, model, filters, Vec::new(), first).await?;
    if matched == 0 {
        drop_roots(tx).await?;
        return Ok((Touched { rows: 0, ids: None }, Vec::new()));
    }
    ensure_roots_unreferenced::<R>(tx, schema, model, CascadeRoot::Temp, true).await?;
    let levels = read_cascade_levels(tx, model, CascadeRoot::Temp, true, notify).await?;
    cascade_write(tx, schema, backend, model, &levels).await?;
    let columns = if collect && matched as usize <= crate::changes::MAX_BULK_IDS {
        returning_columns::<R>(schema, backend, model)
    } else {
        Vec::new()
    };
    let sql = render_delete_roots(schema, backend, model, &columns)?;
    let touched = run_bulk_on(tx, backend, sql, Vec::new(), &columns).await?;
    drop_roots(tx).await?;
    Ok((
        touched,
        levels.into_iter().map(|(_, level)| level).collect(),
    ))
}

/// The root columns a cascade needs from the rows it captured: the key (to delete them) and,
/// for each first hop, the columns that join it to its table.
fn root_columns(
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
    first: &[Vec<Hop>],
) -> Result<(Vec<ResolvedColumn>, Vec<Vec<String>>)> {
    let renderer = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let mut columns = renderer.primary_key_columns(model)?;
    let mut sets = vec![columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>()];
    for path in first {
        let Some(hop) = path.first() else { continue };
        let mut set = Vec::new();
        for (_, from) in &hop.join {
            let column = renderer.column_by_id(model, *from)?;
            set.push(column.name.clone());
            if !columns.iter().any(|c| c.name == column.name) {
                columns.push(column);
            }
        }
        if !sets.contains(&set) {
            sets.push(set);
        }
    }
    Ok((columns, sets))
}

/// Capture the root rows that `filters` (and, for a single row, its key `pk`) match in the
/// temporary table [`CASCADE_ROOTS`], with an index per join. Returns how many rows it holds.
/// The table lives in the open transaction: a rollback removes it.
async fn capture_roots(
    tx: &mut toasty::db::Transaction<'_>,
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    pk: Vec<(ResolvedColumn, SqlValue)>,
    first: &[Vec<Hop>],
) -> Result<u64> {
    let (columns, sets) = root_columns(schema, backend, model, first)?;
    let mut renderer = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let table = renderer.table_name(model)?;
    let temp = quote_ident(CASCADE_ROOTS)?;
    let names = columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Result<Vec<_>>>()?;
    let select = names
        .iter()
        .map(|name| format!("{table}.{name} AS {name}"))
        .collect::<Vec<_>>()
        .join(", ");
    // The columns are typed by the root table; the first statement copies no row.
    let create =
        format!("CREATE TEMPORARY TABLE {temp} AS SELECT {select} FROM {table} WHERE 1 = 0");
    toasty::sql::statement(create)
        .exec(tx)
        .await
        .map_err(|e| temporary_refused(&renderer.model_name(model), e))?;
    renderer.root_label = Some(table.clone());
    let select = names
        .iter()
        .map(|name| format!("{table}.{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    write!(
        renderer.sql,
        "INSERT INTO {temp} ({}) SELECT {select} FROM {table}",
        names.join(", ")
    )
    .expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    for (i, (column, value)) in pk.into_iter().enumerate() {
        let lead = match (i, filters.is_empty()) {
            (0, true) => " WHERE ",
            _ => " AND ",
        };
        renderer.sql.push_str(lead);
        renderer.push_column(0, &column)?;
        renderer.sql.push_str(" = ");
        renderer.push_raw_param(value);
    }
    // PostgreSQL, `READ COMMITTED`: lock the captured rows. The writes after this statement
    // use the captured keys, not the filter, so a row that a concurrent transaction changes
    // in the meantime (a new owner, a key that a child joins on) would be deleted all the
    // same. A lock makes this statement wait for such a change and re-check the filter on the
    // new row, as a plain `DELETE … WHERE` does, and no later change reaches the rows before
    // the commit. SQLite needs none: `BEGIN IMMEDIATE` holds the only write lock.
    if backend == SqlBackend::Postgres {
        write!(renderer.sql, " FOR UPDATE OF {table}").expect("writing to a String cannot fail");
    }
    let matched = run_statement_on(tx, renderer.sql, renderer.params).await?;
    for (i, set) in sets.iter().enumerate() {
        let cols = set
            .iter()
            .map(|name| quote_ident(name))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let index = quote_ident(&format!("{CASCADE_ROOTS}_{i}"))?;
        run_statement_on(
            tx,
            format!("CREATE INDEX {index} ON {temp} ({cols})"),
            Vec::new(),
        )
        .await?;
    }
    Ok(matched)
}

/// Map the error of the `CREATE TEMPORARY TABLE` of [`capture_roots`]. A PostgreSQL role
/// without the `TEMPORARY` privilege on the database gets an error that names the privilege
/// and the fix, because the raw message does not say why a bulk delete needs a table. Any
/// other error maps as usual.
fn temporary_refused(model: &str, e: toasty::Error) -> Error {
    let raw = e.to_string();
    if raw.contains("permission denied to create temporary tables") {
        return Error::internal(format!(
            "a bulk delete of `{model}` cascades through its relations, and it keeps the \
             matched rows in a temporary table: grant the role the TEMPORARY privilege \
             (`GRANT TEMPORARY ON DATABASE <database> TO <role>`) ({raw})"
        ));
    }
    map_toasty_err(e)
}

/// Drop the temporary table of [`capture_roots`] (a commit would keep it for the connection).
async fn drop_roots(tx: &mut toasty::db::Transaction<'_>) -> Result<()> {
    let temp = quote_ident(CASCADE_ROOTS)?;
    run_statement_on(tx, format!("DROP TABLE {temp}"), Vec::new()).await?;
    Ok(())
}

/// Delete or detach every table the cascade reached, the paths that are deepest first: a path
/// is always read before the paths below it, so the reverse order removes a table only after
/// the tables that reach through it.
async fn cascade_write(
    tx: &mut toasty::db::Transaction<'_>,
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
    levels: &[(Vec<Hop>, Cascaded)],
) -> Result<()> {
    for (hops, _) in levels.iter().rev() {
        let sql = render_cascade_write(
            &schema.app,
            &schema.db,
            &schema.mapping,
            backend,
            model,
            hops,
        )?;
        run_statement_on(tx, sql, Vec::new()).await?;
    }
    Ok(())
}

/// Render the delete of the captured root rows: `DELETE FROM <root> WHERE <key> IN (SELECT
/// <key> FROM <captured>)`, with the `RETURNING` of the notice.
fn render_delete_roots(
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    model: ModelId,
    returning: &[ResolvedColumn],
) -> Result<String> {
    let mut renderer = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let table = renderer.table_name(model)?;
    renderer.root_label = Some(table.clone());
    let keys = renderer.primary_key_columns(model)?;
    let temp = quote_ident(CASCADE_ROOTS)?;
    write!(renderer.sql, "DELETE FROM {table} WHERE ").expect("writing to a String cannot fail");
    renderer.push_level_columns(0, &keys)?;
    renderer.sql.push_str(" IN (SELECT ");
    renderer.root_label = None;
    renderer.push_level_columns(0, &keys)?;
    write!(renderer.sql, " FROM {temp} AS t0)").expect("writing to a String cannot fail");
    renderer.render_returning(returning)?;
    Ok(renderer.sql)
}

/// The `#[rush(parent)]` key of row `id`, read on `exec` (the executor the write runs on, so
/// inside a transaction it sees the transaction's own state) with one
/// `SELECT <fk>, <pk> FROM <table> WHERE <pk> = ?` that, unlike a `fetch`, does not hide a
/// soft-deleted row. What a destroy, purge or restore reads before it writes, since the write
/// itself returns only whether a row changed. Best effort: `None` for a resource without a
/// parent link, a missing row, or a read that fails (the notice then has no parent).
///
/// On PostgreSQL, an SQL error aborts the transaction it happens in, and the write after it
/// would fail. The read names the parent column, which a column privilege can refuse alone.
/// So inside a transaction (`in_tx`) the read runs under a savepoint: a failed read rolls back
/// to it, and the write goes on. Two more statements, only for a parent-scoped resource.
pub(crate) async fn read_parent_key<R: Resource>(
    exec: &mut dyn toasty::Executor,
    id: R::Id,
    in_tx: bool,
) -> Option<AnyId> {
    let link = R::RUSH_PARENT?;
    let model = R::rush_model_id()?;
    let backend = match exec.capability().sql? {
        toasty_core::driver::Dialect::Sqlite => SqlBackend::Sqlite,
        toasty_core::driver::Dialect::Postgresql => SqlBackend::Postgres,
        _ => return None,
    };
    let schema = exec.schema().clone();
    let key = crate::policy::key_node::<R>(id).ok()?;
    let (sql, params, kind, pk_columns) = render_select_target(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        std::slice::from_ref(&key),
        link.field,
    )
    .ok()?;
    // As `delete_unless_last`: a read that touches a uuid on SQLite is decoded by storage
    // class (no hints); everything else keeps typed hints.
    let infer = backend == SqlBackend::Sqlite
        && (kind == ScalarKind::Uuid || pk_columns.iter().any(|c| c.uuid.is_some()));
    let hints = if infer {
        Vec::new()
    } else {
        let mut hints = vec![column_hint(&schema, model, link.field, kind).ok()?];
        for column in &pk_columns {
            hints.push(column.decode_hint(column.kind()?));
        }
        hints
    };
    let savepoint = in_tx && backend == SqlBackend::Postgres;
    if savepoint
        && toasty::sql::statement(format!("SAVEPOINT {PARENT_SAVEPOINT}"))
            .exec(exec)
            .await
            .is_err()
    {
        return None;
    }
    let read = run_on(exec, sql, params, hints).await;
    if savepoint {
        let end = if read.is_ok() {
            "RELEASE SAVEPOINT"
        } else {
            "ROLLBACK TO SAVEPOINT"
        };
        let _ = toasty::sql::statement(format!("{end} {PARENT_SAVEPOINT}"))
            .exec(exec)
            .await;
        if read.is_err() {
            let _ = toasty::sql::statement(format!("RELEASE SAVEPOINT {PARENT_SAVEPOINT}"))
                .exec(exec)
                .await;
        }
    }
    let SqlValue::Record(record) = read.ok()?.pop()? else {
        return None;
    };
    let cell = record.into_iter().next()?;
    crate::changes::parent_id(sql_value_to_filter_value(cell, kind).ok()?)
}

/// Map immediate parent ids to their workspace ids in one query per batch.
/// The path runs from the immediate parent to the child of the workspace.
/// Read stored keys, including on soft-deleted ancestors, on the writer's executor.
pub(crate) async fn workspace_ancestors(
    exec: &mut dyn toasty::Executor,
    path: &[&crate::resource::RegisteredMeta],
    parents: BTreeSet<AnyId>,
) -> Result<BTreeMap<AnyId, AnyId>> {
    if parents.is_empty() {
        return Ok(BTreeMap::new());
    }
    let backend = match exec.capability().sql {
        Some(toasty_core::driver::Dialect::Sqlite) => SqlBackend::Sqlite,
        Some(toasty_core::driver::Dialect::Postgresql) => SqlBackend::Postgres,
        _ => return Err(Error::internal("workspace audit needs a SQL backend")),
    };
    let schema = exec.schema().clone();
    let mut sql = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let mut columns = Vec::new();
    for meta in path {
        let model = (meta.model_id)();
        let field =
            (meta.parent_field)().ok_or_else(|| Error::internal("missing workspace parent"))?;
        columns.push((model, sql.column(model, "id")?, sql.column(model, field)?));
    }
    let (first, key, _) = &columns[0];
    let last = columns.len() - 1;
    let workspace = &columns[last].2;
    sql.sql.push_str("SELECT ");
    sql.push_column(0, key)?;
    sql.sql.push_str(", ");
    sql.push_column(last, workspace)?;
    let table = sql.table_name(*first)?;
    write!(sql.sql, " FROM {table} AS t0").unwrap();
    for (i, (model, id, _)) in columns.iter().enumerate().skip(1) {
        let table = sql.table_name(*model)?;
        write!(sql.sql, " JOIN {table} AS t{i} ON ").unwrap();
        sql.push_column(i, id)?;
        sql.sql.push_str(" = ");
        sql.push_column(i - 1, &columns[i - 1].2)?;
    }
    let values = parents
        .iter()
        .map(|id| match id {
            AnyId::Int(n) => Ok(Value::Int(*n)),
            AnyId::Uuid(u) => Ok(Value::Uuid(*u)),
            _ => Err(Error::internal("unknown workspace parent id type")),
        })
        .collect::<Result<Vec<_>>>()?;
    sql.sql.push_str(" WHERE ");
    sql.render_filter(
        *first,
        0,
        &FilterNode::InList {
            field: "id",
            values,
            not: false,
        },
    )?;
    let select = [key.clone(), workspace.clone()];
    let hints = if backend == SqlBackend::Sqlite {
        Vec::new()
    } else {
        select
            .iter()
            .map(|c| c.decode_hint(c.kind().unwrap_or(ScalarKind::Int)))
            .collect()
    };
    let rows = run_on(exec, sql.sql, sql.params, hints).await?;
    let rows =
        returned_rows(rows, &select).ok_or_else(|| Error::internal("invalid workspace key"))?;
    Ok(rows
        .into_iter()
        .filter_map(|row| Some((row.id, row.parent?)))
        .collect())
}

/// The savepoint the parent-key read runs under on PostgreSQL inside a transaction.
const PARENT_SAVEPOINT: &str = "rush_parent_read";

/// One table that deleting a row reaches through declared relations: the children the
/// statement removes, the children it detaches (a nullable foreign key), or the parent that a
/// required `has_one` takes with it.
pub(crate) struct Cascaded {
    /// The table name, which is the topic key of the resource.
    pub(crate) table: String,
    /// `Some(columns)`: the `belongs_to` is nullable, so the rows stay and the engine sets
    /// these foreign-key columns to `NULL` (`#[rush(private)]` ones left out). `None`: the
    /// rows are deleted.
    pub(crate) detached: Option<Vec<String>>,
    /// The resource's `#[rush(soft_delete)]` column, if it has one. The cascade removes the
    /// row for good either way: Toasty plans a plain `DELETE`.
    pub(crate) soft_delete: Option<&'static str>,
    /// Whether the resource is `#[rush(audited)]`: the cascade then writes an audit row for each
    /// row it reaches.
    pub(crate) audited: bool,
    pub(crate) workspaces: crate::audit::WorkspaceKeys,
    /// The rows reached, or [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS) + 1 for "more than
    /// the cap" (`ids` is then `None`).
    pub(crate) rows: u64,
    /// The rows' ids and parent keys, when there are at most the cap and the key is readable.
    pub(crate) ids: Option<Vec<TouchedRow>>,
}

/// How far the notice reads of a single destroy follow a cascade. A deeper chain is not
/// followed: the notices stop at that level (the engine still deletes it). A bulk delete,
/// which writes what it reads, has no such limit: see [`cascade_depth`].
const MAX_CASCADE_DEPTH: usize = 8;

/// How deep the walk from `source` goes. A bulk delete (a [`CascadeRoot::Temp`]) deletes the
/// rows that it reads, so it follows every path to its end, as the engine does: a stop would
/// leave the deeper rows behind. The walk still ends: a delete never goes back into a model
/// already on its path, and a detach ends the path, so no path is longer than the number of
/// models.
fn cascade_depth(source: CascadeRoot<'_>) -> usize {
    match source {
        CascadeRoot::Filter(_) => MAX_CASCADE_DEPTH,
        CascadeRoot::Temp | CascadeRoot::Every => usize::MAX,
    }
}

/// One step of a cascade: the relation field the engine follows from the model before, the
/// model it reaches, and the columns that join the two.
#[derive(Clone)]
struct Hop {
    /// The relation field, on the model before this hop.
    field: FieldId,
    /// The model this hop reaches.
    next: ModelId,
    /// (column of `next`, column of the model before) pairs, as field indexes.
    join: Vec<(usize, usize)>,
    /// `Some(foreign-key field indexes of next)`: the engine detaches the rows (sets these to
    /// `NULL`) and goes no further. `None`: it deletes them, and follows their relations.
    detach: Option<Vec<usize>>,
}

/// Where a cascade starts: the rows of the root model that a delete removes.
#[derive(Clone, Copy)]
enum CascadeRoot<'a> {
    /// The rows that match a filter, read from the root table (a single destroy: its key).
    Filter(&'a FilterNode),
    /// The rows that a bulk delete captured in the temporary table of [`CASCADE_ROOTS`]. The
    /// write order of a bulk delete changes what a filter matches (a relation predicate reads
    /// the children that the cascade removes), so it reads the root rows once and keeps them.
    Temp,
    /// Every row of the root table (a bulk delete with no filter).
    Every,
}

/// The temporary table that holds the root rows of a bulk cascade, for the length of its
/// transaction. It has the key and the join columns of the root model.
const CASCADE_ROOTS: &str = "rush_cascade_roots";

impl SqlRenderer<'_> {
    /// Append a column list for one level of a cascade: one column bare, several as a row.
    fn push_level_columns(&mut self, level: usize, columns: &[ResolvedColumn]) -> Result<()> {
        let many = columns.len() > 1;
        if many {
            self.sql.push('(');
        }
        for (i, column) in columns.iter().enumerate() {
            if i > 0 {
                self.sql.push_str(", ");
            }
            self.push_column(level, column)?;
        }
        if many {
            self.sql.push(')');
        }
        Ok(())
    }

    /// Append the condition "a row of level `level` is reached from the root": the row's join
    /// columns are in the join columns of the level before, chosen from the rows that are
    /// reached there, down to the root. One statement for any depth, and no id travels to the
    /// application. An `IN` chain, not a correlated `EXISTS`: the database then drives the
    /// lookups from the (small) root set into the index of the child key.
    fn push_reached(
        &mut self,
        root: ModelId,
        source: CascadeRoot<'_>,
        hops: &[Hop],
        level: usize,
    ) -> Result<()> {
        let model_at = |level: usize| {
            if level == 0 {
                root
            } else {
                hops[level - 1].next
            }
        };
        if level == 0 {
            return match source {
                CascadeRoot::Filter(node) => {
                    self.sql.push('(');
                    self.render_filter(root, 0, node)?;
                    self.sql.push(')');
                    Ok(())
                }
                CascadeRoot::Temp | CascadeRoot::Every => {
                    self.sql.push_str("1 = 1");
                    Ok(())
                }
            };
        }
        let (mut here, mut before) = (Vec::new(), Vec::new());
        for (next, from) in &hops[level - 1].join {
            here.push(self.column_by_id(model_at(level), *next)?);
            before.push(self.column_by_id(model_at(level - 1), *from)?);
        }
        let table = match (level - 1, source) {
            (0, CascadeRoot::Temp) => quote_ident(CASCADE_ROOTS)?,
            (below, _) => self.table_name(model_at(below))?,
        };
        self.push_level_columns(level, &here)?;
        self.sql.push_str(" IN (SELECT ");
        self.push_level_columns(level - 1, &before)?;
        write!(self.sql, " FROM {table} AS t{} WHERE ", level - 1)
            .expect("writing to a String cannot fail");
        self.push_reached(root, source, hops, level - 1)?;
        self.sql.push(')');
        Ok(())
    }
}

/// Render the select that finds the rows of `hops.last()` reached from the root rows (`root`,
/// narrowed by `source`): `SELECT <columns> FROM <last> WHERE <reached> LIMIT <limit>`.
#[allow(clippy::too_many_arguments)]
fn render_cascade_select(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    root: ModelId,
    source: CascadeRoot<'_>,
    hops: &[Hop],
    select: &[ResolvedColumn],
    limit: usize,
) -> Result<(String, Vec<SqlValue>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    // The chain names levels `t0..t{depth}`: a relation predicate in the filter starts after.
    renderer.aliases = hops.len() + 1;
    let depth = hops.len();
    write!(renderer.sql, "SELECT ").expect("writing to a String cannot fail");
    for (i, column) in select.iter().enumerate() {
        if i > 0 {
            renderer.sql.push_str(", ");
        }
        renderer.push_column(depth, column)?;
    }
    let table = renderer.table_name(hops[depth - 1].next)?;
    write!(renderer.sql, " FROM {table} AS t{depth} WHERE ")
        .expect("writing to a String cannot fail");
    renderer.push_reached(root, source, hops, depth)?;
    write!(renderer.sql, " LIMIT {limit}").expect("writing to a String cannot fail");
    Ok((renderer.sql, renderer.params))
}

/// Render the write that a cascade makes on the rows of `hops.last()`: `DELETE FROM <last>
/// WHERE <reached>`, or, for a nullable key, `UPDATE <last> SET <key> = NULL … WHERE <reached>`.
/// The same condition as [`render_cascade_select`], so it changes the rows that the select
/// named. The target is not aliased, because `DELETE` and `UPDATE` cannot alias it on SQLite.
fn render_cascade_write(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    root: ModelId,
    hops: &[Hop],
) -> Result<String> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let depth = hops.len();
    let last = &hops[depth - 1];
    let table = renderer.table_name(last.next)?;
    renderer.target_label = Some((depth, table.clone()));
    match &last.detach {
        None => write!(renderer.sql, "DELETE FROM {table} WHERE "),
        Some(keys) => {
            write!(renderer.sql, "UPDATE {table} SET ").expect("writing to a String cannot fail");
            for (i, index) in keys.iter().enumerate() {
                let column = renderer.column_by_id(last.next, *index)?;
                let sep = if i > 0 { ", " } else { "" };
                write!(renderer.sql, "{sep}{} = NULL", quote_ident(&column.name)?)
                    .expect("writing to a String cannot fail");
            }
            write!(renderer.sql, " WHERE ")
        }
    }
    .expect("writing to a String cannot fail");
    renderer.aliases = depth + 1;
    renderer.push_reached(root, CascadeRoot::Temp, hops, depth)?;
    Ok(renderer.sql)
}

/// What deleting row `id` of `R` does to other rows, read on `exec` **before** the delete
/// (Toasty plans the cascade inside the delete, so nothing is left to read after it, and the
/// statement reports no rows). Follows the relations the way the Toasty 0.12 engine does
/// (`engine/lower/relation.rs`):
///
/// - each `#[has_many]`/`#[has_one]`: a required `belongs_to` on the child deletes the
///   children, a nullable one detaches them (the children are listed, their relations are
///   not followed);
/// - each `#[belongs_to]` whose pair is a required `has_one` (`HasOne<T>`): the parent is
///   deleted too;
/// - the engine's one guard: it does not step back over the relation it just came through.
///
/// One bounded `SELECT` per reached table (at most
/// [`MAX_BULK_IDS`](crate::changes::MAX_BULK_IDS) + 1 rows), none below a table with no row,
/// and no statement at all for a resource without relations.
///
/// Best effort, as [`read_parent_key`]: a read that fails gives a table with unknown ids (a
/// coarse notice), never an error. On PostgreSQL inside a transaction (`in_tx`) an SQL error
/// aborts the transaction, and the delete after it would fail. These reads name columns the
/// delete does not (the child key, the `#[rush(parent)]` column), so a column privilege can
/// refuse them alone. The reads therefore run under a savepoint there: a failed one rolls back
/// to it, and the delete goes on. Two more statements, only for a resource with relations.
pub(crate) async fn read_cascade<R: Resource>(
    exec: &mut dyn toasty::Executor,
    id: R::Id,
    in_tx: bool,
) -> Result<Vec<Cascaded>> {
    let Some(root) = R::rush_model_id() else {
        return Ok(Vec::new());
    };
    let Ok(key) = crate::policy::key_node::<R>(id) else {
        return Ok(Vec::new());
    };
    Ok(
        read_cascade_levels(exec, root, CascadeRoot::Filter(&key), in_tx, true)
            .await?
            .into_iter()
            .map(|(_, level)| level)
            .collect(),
    )
}

/// The most rows [`read_blockers`] counts for one table. A larger count reads as "more than".
const BLOCKER_COUNT_CAP: usize = 1000;

/// One table whose rows still name the rows that a delete would remove.
#[derive(Debug, Clone)]
pub(crate) struct Blocker {
    /// The model name of the table, as people say it ("order line").
    pub(crate) label: String,
    /// How many rows name the deleted rows (at most [`BLOCKER_COUNT_CAP`]).
    pub(crate) count: usize,
    /// Whether the message may say `count`. Not when a read rule of the blocking model hides
    /// some of its rows from some actor (`#[rush(actor)]`, a `#[policy]`, a gated parent), or
    /// when the model is not a resource: the count would tell the caller about rows that it
    /// may not read. The message then names the table only.
    pub(crate) shown: bool,
}

/// The one-hop paths from `root` to every table whose **required** foreign key names `root`
/// and that no cascade clears: the parent declares no `has_many`/`has_one` for it. The
/// database refuses to delete a parent that such a row names (`NO ACTION`), so the delete
/// would fail. A nullable key detaches, and a declared relation deletes the children first,
/// so neither blocks.
fn blocker_hops(schema: &toasty_core::Schema, root: ModelId) -> Vec<Hop> {
    let parent = schema.app.model(root).as_root_unwrap();
    let mut hops = Vec::new();
    for model in schema.app.models() {
        let app::Model::Root(child) = model else {
            continue;
        };
        for field in &child.fields {
            let FieldTy::BelongsTo(belongs_to) = &field.ty else {
                continue;
            };
            if belongs_to.target != root
                || field.nullable
                || belongs_to.foreign_key.fields.is_empty()
            {
                continue;
            }
            let cleared = parent
                .fields
                .iter()
                .any(|f| matches!(&f.ty, FieldTy::Has(has) if has.pair_id == field.id));
            if cleared {
                continue;
            }
            hops.push(Hop {
                field: field.id,
                next: child.id,
                join: belongs_to
                    .foreign_key
                    .fields
                    .iter()
                    .map(|f| (f.source.index, f.target.index))
                    .collect(),
                detach: None,
            });
        }
    }
    hops
}

/// Whether deleting rows of `root` can meet a blocking foreign key at all (see
/// [`blocker_hops`]). A model nothing requires pays no statement.
fn has_blockers(schema: &toasty_core::Schema, root: ModelId) -> bool {
    !blocker_hops(schema, root).is_empty()
}

/// Count, for every blocking table, the rows that name the root rows `source` selects. One
/// bounded `SELECT` per blocking table. Best effort: a read that fails gives no entry (the
/// delete then meets the foreign key itself, which maps to a generic conflict). On
/// PostgreSQL inside a transaction the reads run under a savepoint, as [`read_cascade`]'s.
async fn read_blockers(
    exec: &mut dyn toasty::Executor,
    root: ModelId,
    source: CascadeRoot<'_>,
    in_tx: bool,
    actor: Option<&Actor>,
) -> Vec<Blocker> {
    let backend = match exec.capability().sql {
        Some(toasty_core::driver::Dialect::Sqlite) => SqlBackend::Sqlite,
        Some(toasty_core::driver::Dialect::Postgresql) => SqlBackend::Postgres,
        _ => return Vec::new(),
    };
    let schema = exec.schema().clone();
    let hops = blocker_hops(&schema, root);
    if hops.is_empty() {
        return Vec::new();
    }
    let savepoint = in_tx && backend == SqlBackend::Postgres;
    if savepoint
        && toasty::sql::statement(format!("SAVEPOINT {CASCADE_SAVEPOINT}"))
            .exec(exec)
            .await
            .is_err()
    {
        return Vec::new();
    }
    let renderer = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let mut found = Vec::new();
    for hop in hops {
        let Ok(mut select) = renderer.primary_key_columns(hop.next) else {
            continue;
        };
        select.truncate(1);
        if select.is_empty() {
            continue;
        }
        let Ok((sql, params)) = render_cascade_select(
            &schema.app,
            &schema.db,
            &schema.mapping,
            backend,
            root,
            source,
            std::slice::from_ref(&hop),
            &select,
            BLOCKER_COUNT_CAP + 1,
        ) else {
            continue;
        };
        let hints = if backend == SqlBackend::Sqlite {
            Vec::new()
        } else {
            select
                .iter()
                .map(|c| c.decode_hint(c.kind().unwrap_or(ScalarKind::Int)))
                .collect()
        };
        match run_on(exec, sql, params, hints).await {
            Ok(rows) if !rows.is_empty() => {
                let meta = crate::resource::registered_meta(hop.next);
                let name = meta.map_or_else(
                    || schema.app.model(hop.next).name().to_string(),
                    |meta| (meta.schema)().name.to_string(),
                );
                found.push(Blocker {
                    label: humanize(&name),
                    count: rows.len(),
                    // The count is safe to show when nothing gates the reads of the table, or
                    // when the read rule of the caller matches every row of it.
                    shown: meta.is_some_and(|meta| {
                        !(meta.gates_reads)() || actor.is_some_and(|a| (meta.reads_all)(a, 0))
                    }),
                });
            }
            Ok(_) => {}
            Err(_) if savepoint => {
                let _ =
                    toasty::sql::statement(format!("ROLLBACK TO SAVEPOINT {CASCADE_SAVEPOINT}"))
                        .exec(exec)
                        .await;
            }
            Err(_) => {}
        }
    }
    if savepoint {
        let _ = toasty::sql::statement(format!("RELEASE SAVEPOINT {CASCADE_SAVEPOINT}"))
            .exec(exec)
            .await;
    }
    found
}

/// `OrderLine` as `order line`.
fn humanize(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// `order line` as `order lines`, `entry` as `entries`.
fn plural(word: &str) -> String {
    let vowel = |c: char| "aeiou".contains(c);
    if word.ends_with(['s', 'x']) || word.ends_with("ch") || word.ends_with("sh") {
        format!("{word}es")
    } else if word.ends_with('y') && !word.chars().rev().nth(1).is_some_and(vowel) {
        format!("{}ies", &word[..word.len() - 1])
    } else {
        format!("{word}s")
    }
}

/// `1 order line`, `3 order lines`, `more than 1000 order lines`; `order lines` when the count
/// is not [`shown`](Blocker::shown).
fn counted(blocker: &Blocker) -> String {
    if !blocker.shown {
        return plural(&blocker.label);
    }
    match blocker.count {
        1 => format!("1 {}", blocker.label),
        n if n > BLOCKER_COUNT_CAP => {
            format!("more than {BLOCKER_COUNT_CAP} {}", plural(&blocker.label))
        }
        n => format!("{n} {}", plural(&blocker.label)),
    }
}

/// The `409` that names what blocks a delete. A single destroy names its model, a `bulk`
/// delete says "some of these".
fn blocked_error<R: Resource>(blockers: &[Blocker], bulk: bool) -> Error {
    let name = R::resource_schema().name;
    let used = blockers.iter().map(counted).collect::<Vec<_>>().join(", ");
    if bulk {
        Error::conflict(format!(
            "Some of these {} are still used by {used}",
            plural(&humanize(name))
        ))
    } else {
        Error::conflict(format!("{name} is still used by {used}"))
    }
}

/// Refuse the delete of row `id` of `R` when a row still names it through a foreign key that
/// no cascade clears (see [`blocker_hops`]): a `409` that counts those rows by table. The
/// foreign key stays the real guard (a row that appears after this read still fails the
/// delete, with a generic conflict); this read only gives the message.
pub(crate) async fn ensure_unreferenced<R: Resource>(
    exec: &mut dyn toasty::Executor,
    id: R::Id,
    in_tx: bool,
    actor: Option<&Actor>,
) -> Result<()> {
    let Some(root) = R::rush_model_id() else {
        return Ok(());
    };
    if !has_blockers(&exec.schema().clone(), root) {
        return Ok(());
    }
    let key = crate::policy::key_node::<R>(id)?;
    let blockers = read_blockers(exec, root, CascadeRoot::Filter(&key), in_tx, actor).await;
    if blockers.is_empty() {
        Ok(())
    } else {
        Err(blocked_error::<R>(&blockers, false))
    }
}

/// The walk of [`read_cascade`], from any [`CascadeRoot`]: every path that reaches a row, with
/// what it reaches, a path always before the paths below it. With `ids` off, a path is read
/// with `LIMIT 1` only to see whether it reaches a row (the caller wants no notices).
async fn read_cascade_levels(
    exec: &mut dyn toasty::Executor,
    root: ModelId,
    source: CascadeRoot<'_>,
    in_tx: bool,
    ids: bool,
) -> Result<Vec<(Vec<Hop>, Cascaded)>> {
    let backend = match exec.capability().sql {
        Some(toasty_core::driver::Dialect::Sqlite) => SqlBackend::Sqlite,
        Some(toasty_core::driver::Dialect::Postgresql) => SqlBackend::Postgres,
        _ => return Ok(Vec::new()),
    };
    let schema = exec.schema().clone();
    let depth = cascade_depth(source);
    let mut stack: Vec<Vec<Hop>> = cascade_hops(&schema, root, &[], depth);
    if stack.is_empty() {
        return Ok(Vec::new());
    }
    let savepoint = in_tx && backend == SqlBackend::Postgres;
    if savepoint
        && toasty::sql::statement(format!("SAVEPOINT {CASCADE_SAVEPOINT}"))
            .exec(exec)
            .await
            .is_err()
    {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    while let Some(hops) = stack.pop() {
        let Some(last) = hops.last() else { continue };
        let detach = last.detach.is_some();
        let rows = read_cascade_level(exec, &schema, backend, root, source, &hops, ids).await;
        let Some((level, failed)) = rows else {
            continue;
        };
        if failed && savepoint {
            let _ = toasty::sql::statement(format!("ROLLBACK TO SAVEPOINT {CASCADE_SAVEPOINT}"))
                .exec(exec)
                .await;
        }
        if level.rows == 0 {
            continue;
        }
        if !detach {
            stack.extend(cascade_hops(&schema, root, &hops, depth));
        }
        found.push((hops, level));
    }
    if savepoint {
        let _ = toasty::sql::statement(format!("RELEASE SAVEPOINT {CASCADE_SAVEPOINT}"))
            .exec(exec)
            .await;
    }
    // A failed notice read may degrade to a summary. A failed workspace lookup
    // for a known set of audited rows must abort the write instead.
    for (path, level) in &mut found {
        if level.audited
            && let Some(rows) = &level.ids
        {
            level.workspaces = crate::audit::WorkspaceKeys::resolve(
                exec,
                path.last().map(|hop| hop.next),
                rows.iter().filter_map(|row| row.parent).collect(),
            )
            .await?;
        }
    }
    Ok(found)
}

/// The savepoint the cascade reads run under on PostgreSQL inside a transaction.
const CASCADE_SAVEPOINT: &str = "rush_cascade_read";

/// The paths one hop longer than `path` (which ends at the model the engine deletes; the root
/// when it is empty). A delete back into a model already on the path, the root included, is a
/// cycle the engine never finishes planning, so it is left out; a detach ends the path, so it
/// may go back (a tree's children). Nothing past `max_depth` hops (see [`cascade_depth`]).
fn cascade_hops(
    schema: &toasty_core::Schema,
    root: ModelId,
    path: &[Hop],
    max_depth: usize,
) -> Vec<Vec<Hop>> {
    if path.len() >= max_depth {
        return Vec::new();
    }
    let model = path.last().map_or(root, |hop| hop.next);
    let came_through = path.last().map(|hop| hop.field);
    let mut out = Vec::new();
    for field in &schema.app.model(model).as_root_unwrap().fields {
        // The engine's guard (`relation_step`): not back over the relation it came through.
        if field.pair().is_some() && field.pair() == came_through {
            continue;
        }
        let hop = match &field.ty {
            FieldTy::Has(has) => {
                let pair = schema.app.field(has.pair_id);
                let FieldTy::BelongsTo(belongs_to) = &pair.ty else {
                    continue;
                };
                let fk = &belongs_to.foreign_key.fields;
                Hop {
                    field: field.id,
                    next: has.target,
                    join: fk
                        .iter()
                        .map(|f| (f.source.index, f.target.index))
                        .collect(),
                    // The engine reads the `belongs_to` field, not the key column.
                    detach: pair
                        .nullable
                        .then(|| fk.iter().map(|f| f.source.index).collect()),
                }
            }
            FieldTy::BelongsTo(belongs_to) => {
                let Some(pair) = belongs_to.pair.map(|id| schema.app.field(id)) else {
                    continue;
                };
                if !pair.ty.is_has_one() || pair.nullable {
                    continue;
                }
                Hop {
                    field: field.id,
                    next: belongs_to.target,
                    join: belongs_to
                        .foreign_key
                        .fields
                        .iter()
                        .map(|f| (f.target.index, f.source.index))
                        .collect(),
                    detach: None,
                }
            }
            _ => continue,
        };
        if hop.detach.is_none()
            && (hop.next == root || path.iter().any(|before| before.next == hop.next))
        {
            continue;
        }
        let mut hops = path.to_vec();
        hops.push(hop);
        out.push(hops);
    }
    out
}

/// Read the rows one cascade path reaches, and whether the statement failed (the rows are
/// then unknown). `None` when the path cannot be resolved at all (nothing ran).
async fn read_cascade_level(
    exec: &mut dyn toasty::Executor,
    schema: &toasty_core::Schema,
    backend: SqlBackend,
    root: ModelId,
    source: CascadeRoot<'_>,
    hops: &[Hop],
    want_ids: bool,
) -> Option<(Cascaded, bool)> {
    let last = hops.last()?;
    let next = last.next;
    let renderer = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
    let table = schema
        .db
        .table(schema.mapping.model(next).table)
        .name
        .clone();
    let meta = crate::resource::registered_meta(next);
    let detached = last.detach.as_ref().map(|indexes| {
        let fields = &schema.app.model(next).as_root_unwrap().fields;
        let private = meta.map_or(&[][..], |m| (m.schema)().private);
        let mut names: Vec<String> = indexes
            .iter()
            .filter_map(|i| fields.get(*i)?.name.app.clone())
            .filter(|name| !private.contains(&name.as_str()))
            .collect();
        names.sort();
        names
    });
    // The key, and the parent column when there is one. A composite key has no single id to
    // name: the first key column then only proves the row exists, and the notice is coarse.
    let mut select = renderer.primary_key_columns(next).ok()?;
    let single_key = select.len() == 1;
    select.truncate(1);
    if single_key && let Some(parent) = meta.and_then(|m| (m.parent_field)()) {
        select.push(renderer.column(next, parent).ok()?);
    }
    if select.is_empty() {
        return None;
    }
    let cap = if want_ids {
        crate::changes::MAX_BULK_IDS
    } else {
        0
    };
    let mut cascaded = Cascaded {
        table,
        detached,
        soft_delete: meta.and_then(|m| (m.soft_delete_field)()),
        audited: meta.is_some_and(|m| m.audited),
        workspaces: Default::default(),
        rows: 1,
        ids: None,
    };
    let (sql, params) = render_cascade_select(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        root,
        source,
        hops,
        &select,
        cap + 1,
    )
    .ok()?;
    // As `run_bulk`: SQLite decodes a uuid by each cell's storage class, PostgreSQL by hints.
    let hints = if backend == SqlBackend::Sqlite {
        Vec::new()
    } else {
        select
            .iter()
            .map(|c| c.decode_hint(c.kind().unwrap_or(ScalarKind::Int)))
            .collect()
    };
    match run_on(exec, sql, params, hints).await {
        Ok(rows) => {
            cascaded.rows = rows.len() as u64;
            if rows.len() <= cap && single_key {
                cascaded.ids = returned_rows(rows, &select);
            }
            Some((cascaded, false))
        }
        // Unknown: report one unnamed row, so the notice goes out coarse.
        Err(_) => Some((cascaded, true)),
    }
}

/// Execute [`Query::delete_unless_last`](crate::query::Query::delete_unless_last)
/// for resource `R`. Returns `0` or `1`.
///
/// **Why this is a transaction with explicit locking, not one `DELETE` with a
/// folded-in `COUNT(*)` guard:** an earlier version of this function rendered
/// `DELETE … WHERE filters AND (SELECT COUNT(*) … ) > 1` and relied on "a
/// `DELETE` and its own `WHERE` clause run as one atomic statement" to make
/// two concurrent racing calls conflict. That claim is true but doesn't help:
/// PostgreSQL only locks the row(s) a statement *matches*, and two concurrent
/// `DELETE`s targeting two *different* sibling rows never match the same row,
/// so they never conflict, never block, and each evaluates its `COUNT(*)`
/// subquery against its own snapshot — both see two survivors, both pass,
/// both delete, and the "last factor" guard this exists to provide is a no-op
/// on PostgreSQL (SQLite's single-writer lock happened to save it there, by
/// accident of the backend rather than by anything the SQL shape guaranteed).
/// Reaching that same true conflict for real needs a lock two racing calls
/// actually contend on — which, on PostgreSQL, is only reliable via `SELECT …
/// FOR UPDATE`; there is no such thing as a `SELECT`/`DELETE` that locks rows
/// it does not touch.
///
/// The sequence, all against **one held connection and one open transaction**
/// (see [`run_on`]/[`run_statement_on`] — every statement below runs through
/// `tx`, never a fresh pooled connection):
///
/// 1. Open the transaction. On SQLite, `BEGIN IMMEDIATE` — grab the single
///    write lock up front rather than letting it defer to the first write
///    statement, so a second racing call blocks *here*, before it can slip a
///    read in between this call's reads and its eventual delete. PostgreSQL
///    keeps its (irrelevant here) default: the locking below is explicit.
/// 2. [`render_select_target`], unlocked, for `filters` — selecting both
///    `sibling_field`'s value and the row's own primary key. More than one
///    row matched is the caller's contract violation (`filters` must already
///    narrow to at most one row) — refused with an error rather than
///    silently deleting every match, which is what folding the guard into
///    the `DELETE`'s own `WHERE` clause did. Zero rows: nothing to do.
///    Exactly one row: read `sibling_field`'s value **off that row**, never a
///    caller-supplied bind — this is what keeps the guard correlated to the
///    row actually being removed. A bind the caller controls independently of
///    `filters` can name a different owner's group than the row it's
///    filtering on names; a value read back off the row cannot. The primary
///    key read here alongside it is what step 4 binds its `DELETE` to — see
///    that step for why. This step is deliberately unlocked: locking the
///    target row here, separately from step 3's sibling-group lock, is what
///    an earlier version of this function did, and it deadlocked — two
///    concurrent calls targeting two different sibling rows would each lock
///    their own target row first, then request the other's in step 3,
///    acquiring the pair of rows in opposite order, and PostgreSQL kills one
///    side with `deadlock detected`. The target row still gets locked, just
///    once, as a member of its own sibling group in step 3 (for `Require`).
/// 3. [`SiblingGuard::Waive`](crate::query::SiblingGuard::Waive): skip
///    straight to step 4 — the caller already knows, from state outside this
///    table, that emptying this group is safe, so no lock is taken at all.
///    [`SiblingGuard::Require`](crate::query::SiblingGuard::Require):
///    [`render_select_locked`], **locked** (`lock: true`), filtered on
///    `sibling_field = <the value read in step 2>`. This is the one locking
///    statement in the whole function, and the only one that needs to be:
///    both racing calls' target rows share the same `sibling_field` value
///    (they are siblings), so this lock's row set overlaps between the two
///    calls even though their `filters` name different rows — whichever the
///    database serializes second blocks here until the first commits, then
///    re-reads the post-commit row set and correctly sees one fewer survivor.
///    `render_select_locked` orders this query by the table's primary key so
///    both calls request the overlapping rows in the *same* order (belt and
///    braces determinism — see that function's doc; no deadlock has actually
///    been demonstrated without it, since two racing calls' lock sets here
///    are either identical or disjoint by construction). More than one row
///    still sharing the value: proceed. One or zero (the target row was the
///    only one, or already gone): refuse — rollback, return `Ok(0)`.
///
///    **This lock only covers rows that existed when step 3 ran.** A row a
///    concurrent `INSERT` adds *after* step 3 committed its lock read is
///    neither locked by it nor counted by it — which is exactly why step 4
///    does not trust `filters` to still name only the one row step 2 and
///    step 3 examined.
/// 4. [`render_delete_by_pk`], bound to the **primary key value step 2 read
///    off the target row** (`filters` still ANDed in for owner-scoping, but
///    the primary-key equality is what actually pins the statement to one
///    row) — then commit. Binding to the original `filters` instead, as an
///    earlier version of this function did, reopens exactly the gap this
///    whole design exists to close: `FOR UPDATE` in step 3 locks only rows
///    that existed at that point, and READ COMMITTED takes no gap/predicate
///    lock, so a row a concurrent `INSERT` commits *after* step 3 is both
///    unlocked and, if it happens to match `filters` too, swept into the
///    `DELETE` anyway — silently widening a single-row removal into a
///    multi-row one and stripping the sibling group past zero survivors. A
///    primary-key equality cannot be widened that way: it names the one row
///    identified in step 2 by identity, not by re-evaluating a predicate a
///    concurrent write can still satisfy.
pub(crate) async fn execute_delete_unless_last<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    guard: SiblingGuard,
    sibling_field: &'static str,
    seed: Option<&FilterNode>,
) -> Result<(u64, Option<TouchedRow>, Vec<Cascaded>)> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(bulk_unsupported::<R>)?;
    let schema = conn.schema();

    let mut tx = conn.begin().await?;

    // Unlocked: this only needs to enforce "at most one row" and read the
    // sibling value and primary key off it. Locking the target row *here* —
    // separately from the sibling-group lock below, and before it — is
    // exactly what produces a deadlock: two concurrent calls targeting two
    // different sibling rows would each lock their own target first, then
    // request the other's, acquiring the two rows in opposite order. The
    // target row still gets locked, just as part of the one ordered
    // sibling-group lock below (it is a member of its own sibling group by
    // definition), never twice.
    let (sql, params, kind, pk_columns) = render_select_target(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        sibling_field,
    )?;
    // On SQLite a read that touches a uuid column is decoded without hints (see
    // `group_count`); everything else keeps its typed hints.
    let infer = backend == SqlBackend::Sqlite
        && (kind == ScalarKind::Uuid || pk_columns.iter().any(|c| c.uuid.is_some()));
    let sibling_hint = column_hint(&schema, model, sibling_field, kind)?;
    let mut hints = Vec::with_capacity(1 + pk_columns.len());
    hints.push(sibling_hint.clone());
    for column in &pk_columns {
        let pk_kind = column.kind().ok_or_else(|| {
            Error::internal(format!(
                "`{}`'s primary key column `{}` has a type delete_unless_last cannot bind \
                 a DELETE to",
                R::resource_schema().name,
                column.name,
            ))
        })?;
        hints.push(column.decode_hint(pk_kind));
    }
    let sibling_hints = if infer {
        Vec::new()
    } else {
        vec![sibling_hint]
    };
    let mut targets = run_on(&mut tx, sql, params, if infer { Vec::new() } else { hints }).await?;
    if targets.len() > 1 {
        rollback(tx).await;
        return Err(Error::internal(format!(
            "delete_unless_last's filters matched {} rows on `{}` — it must narrow to at \
             most one row (typically a primary-key equality); for a bounded multi-row \
             removal, destroy_all after selecting ids with `.is_in(ids)`",
            targets.len(),
            R::resource_schema().name,
        )));
    }
    let Some(target) = targets.pop() else {
        rollback(tx).await;
        return Ok((0, None, Vec::new()));
    };
    let mut fields = match target {
        SqlValue::Record(record) => record.into_iter(),
        other => {
            rollback(tx).await;
            return Err(decode_err("a (sibling value, primary key…) row", &other));
        }
    };
    let sibling_raw = fields.next().ok_or_else(|| {
        Error::internal("delete_unless_last's target-row read returned an empty row")
    })?;
    let sibling_value = sql_value_to_filter_value(sibling_raw, kind)?;
    let mut pk_values = Vec::with_capacity(pk_columns.len());
    // The removed row's id, for its change notice: read before the key is re-bound for the
    // `DELETE` (a single-column key only; a composite key is reported as a bulk notice).
    let mut noticed_id: Option<AnyId> = None;
    let single_key = pk_columns.len() == 1;
    for column in pk_columns {
        let value = fields.next().ok_or_else(|| {
            Error::internal(format!(
                "delete_unless_last's target-row read for `{}` did not return a value for \
                 primary key column `{}`",
                R::resource_schema().name,
                column.name,
            ))
        })?;
        // A uuid key read by runtime class is re-bound by the column's storage; a cell
        // that is not a uuid (integer, garbage text) is an error, not a bound surprise.
        let value = match (column.uuid, &value) {
            (Some(storage), v) if !matches!(v, SqlValue::Null) => match Uuid::from_sql_scalar(v) {
                Ok(u) => {
                    if single_key {
                        noticed_id = Some(AnyId::Uuid(u));
                    }
                    storage.bind(u)
                }
                Err(e) => {
                    rollback(tx).await;
                    return Err(e);
                }
            },
            _ => {
                if single_key && let SqlValue::I64(n) = &value {
                    noticed_id = Some(AnyId::Int(*n));
                }
                value
            }
        };
        pk_values.push((column, value));
    }

    if guard == SiblingGuard::Require {
        let sibling_filter = FilterNode::Cmp(FilterSpec {
            field: sibling_field,
            op: FilterOp::Eq,
            value: sibling_value,
        });
        // The one locking statement: every row sharing `sibling_value`,
        // including the target row itself, locked in a deterministic
        // (primary-key) order — see `render_select_locked`'s doc for why the
        // order matters. This is what two concurrent calls actually conflict
        // on. It locks only rows that exist as of this statement — see step
        // 4 for why the eventual DELETE does not simply trust `filters` to
        // still name just the row examined here.
        // An actor-seeded query (`ActorRepo::query`) carries its owner scope in `seed`:
        // the survivor count and its locks must stay inside it, or another owner's row
        // would count as (and be locked as) a surviving sibling.
        let mut sibling_filters = vec![sibling_filter];
        sibling_filters.extend(seed.cloned());
        let (sql, params, _) = render_select_locked(
            &schema.app,
            &schema.db,
            &schema.mapping,
            backend,
            model,
            &sibling_filters,
            sibling_field,
            true,
        )?;
        let siblings = run_on(&mut tx, sql, params, sibling_hints).await?;
        if siblings.len() <= 1 {
            rollback(tx).await;
            return Ok((0, None, Vec::new()));
        }
    }

    // Bound to the primary key value read in step 2 — not a re-run of
    // `filters` — so a row a concurrent INSERT added after step 3's lock
    // (and which step 3 therefore never locked or counted) cannot be swept
    // into this DELETE even if it happens to match `filters` too. See this
    // function's doc for the full account of why that distinction matters.
    //
    let parent = if R::RUSH_AUDITED
        && R::RUSH_PARENT.is_some()
        && let Some(id) = noticed_id.and_then(|id| R::Id::try_from(id).ok())
    {
        read_parent_key::<R>(&mut tx, id, true).await
    } else {
        None
    };
    // A model with relations cascades as a single destroy does. The row is captured first
    // (its key and join columns), and the tables it reaches are read for the notices and
    // deleted or detached, leaves first. Only then does the row go: a foreign key refuses a
    // parent that a child still names. A row that the `DELETE` does not remove (a concurrent
    // write moved it) rolls back the whole transaction, cascade included.
    let first = cascade_hops(&schema, model, &[], MAX_CASCADE_DEPTH);
    let mut cascade = Vec::new();
    if !first.is_empty() {
        capture_roots(
            &mut tx,
            &schema,
            backend,
            model,
            filters,
            pk_values.clone(),
            &first,
        )
        .await?;
        let levels = read_cascade_levels(&mut tx, model, CascadeRoot::Temp, true, true).await?;
        cascade_write(&mut tx, &schema, backend, model, &levels).await?;
        cascade = levels.into_iter().map(|(_, level)| level).collect();
    }
    let (sql, params) = render_delete_by_pk(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        pk_values,
    )?;
    let affected = run_statement_on(&mut tx, sql, params).await?;
    if !first.is_empty() {
        if affected == 0 {
            rollback(tx).await;
            return Ok((0, None, Vec::new()));
        }
        drop_roots(&mut tx).await?;
    }
    tx.commit().await.map_err(map_toasty_err)?;
    Ok((
        affected,
        noticed_id.map(|id| TouchedRow { id, parent }),
        cascade,
    ))
}

/// Roll back a transaction opened by a bulk write or [`execute_delete_unless_last`], logging
/// (not propagating) a rollback failure — mirroring [`Repo::transaction`]'s own
/// rollback-on-`Err` path.
async fn rollback(tx: toasty::db::Transaction<'_>) {
    if let Err(e) = tx.rollback().await {
        tracing::error!(error = %e, "bulk write: rollback failed");
    }
}

/// Execute a bulk `UPDATE` for resource `R`; returns the rows written. With `collect`, the
/// statement `RETURNING`s the written ids (see [`Touched`]).
pub(crate) async fn execute_update_all<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    sets: &[(String, Value)],
    collect: bool,
) -> Result<Touched> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(bulk_unsupported::<R>)?;
    let schema = conn.schema();
    let columns = if collect {
        bounded_returning::<R>(conn, &schema, backend, model, filters).await?
    } else {
        Vec::new()
    };
    let (sql, params) = render_update_all(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        sets,
        R::RUSH_LOCK_VERSION,
        &columns,
    )?;
    run_bulk_on(conn.exec(), backend, sql, params, &columns).await
}

/// Lock every row of `R` that `filters` match, for the rest of the open transaction (the engine
/// of [`Query::lock_rows`](crate::Query::lock_rows)); returns how many rows it locked.
///
/// PostgreSQL runs `SELECT <key> … ORDER BY <key> FOR UPDATE`: the primary-key order is the
/// same for every caller, so two transactions that lock overlapping sets do not wait on each
/// other in a cycle. SQLite has no row locks. Its transaction already holds the write lock from
/// the first statement, so the call only counts the rows, and a transaction opened with a
/// deferred mode (`serialized` is `false`) is refused.
pub(crate) async fn execute_lock_rows<R: Resource>(
    conn: &mut Conn<'_>,
    filters: &[FilterNode],
    serialized: bool,
) -> Result<u64> {
    let backend = conn.backend()?;
    let model = R::rush_model_id().ok_or_else(bulk_unsupported::<R>)?;
    let key = R::primary_key_fields().first().copied().ok_or_else(|| {
        Error::internal(format!(
            "`{}` has no primary key to order a row lock by",
            R::resource_schema().name
        ))
    })?;
    if backend == SqlBackend::Sqlite && !serialized {
        return Err(Error::internal(format!(
            "`{}`: lock_rows needs a transaction that holds the SQLite write lock from its first \
             statement; this one was opened with a deferred mode. Open it with \
             TransactionMode::Immediate (the default) instead",
            R::resource_schema().name
        )));
    }
    let schema = conn.schema();
    let (sql, params, _kind) = render_select_locked(
        &schema.app,
        &schema.db,
        &schema.mapping,
        backend,
        model,
        filters,
        key,
        true,
    )?;
    // No hints: a uuid key on SQLite is decoded by the class of each cell (see `group_count`).
    let rows = run_on(conn.exec(), sql, params, Vec::new()).await?;
    Ok(rows.len() as u64)
}

/// Render `SELECT key, COUNT(*) … GROUP BY key ORDER BY key (NULLs last)` and
/// collect the bind parameters.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_group_count(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    key: &GroupSpec,
    key_kind: ScalarKind,
) -> Result<(String, Vec<SqlValue>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let key = key_sql(&renderer, model, key, key_kind)?;
    let table = renderer.table_name(model)?;
    write!(
        renderer.sql,
        "SELECT {key}, CAST(COUNT(*) AS BIGINT) FROM {table} AS t0"
    )
    .expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    // Deterministic cross-backend order: key ascending, the NULL group last
    // (SQLite sorts NULLs first, PostgreSQL last — the `IS NULL` prefix key
    // normalizes both).
    write!(
        renderer.sql,
        " GROUP BY {key} ORDER BY ({key} IS NULL) ASC, {key} ASC"
    )
    .expect("writing to a String cannot fail");
    Ok((renderer.sql, renderer.params))
}

/// Render `SELECT key, <aggregate> … GROUP BY key ORDER BY key (NULLs last)`. The order is the
/// one of [`render_group_count`]. A `Decimal` that SQLite keeps as `TEXT` is summed through the
/// six key chunks (see [`crate::decimal_text`]); its `MIN` and `MAX` pick the first row of each
/// group in key order with `ROW_NUMBER()`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_group_agg(
    app: &app::Schema,
    db: &db::Schema,
    mapping: &mapping::Mapping,
    backend: SqlBackend,
    model: ModelId,
    filters: &[FilterNode],
    key: &GroupSpec,
    key_kind: ScalarKind,
    func: AggFunc,
    value_column: &str,
    out: ScalarKind,
    report: bool,
) -> Result<(String, Vec<SqlValue>)> {
    let mut renderer = SqlRenderer::new(app, db, mapping, backend);
    let key = key_sql(&renderer, model, key, key_kind)?;
    let value_resolved = renderer.column(model, value_column)?;
    let kind = value_resolved.kind().ok_or_else(|| {
        Error::internal(format!(
            "`{}.{value_column}` has a column type outside the aggregate set",
            renderer.model_name(model)
        ))
    })?;
    if !agg_compatible(func, kind, out) {
        return Err(Error::internal(format!(
            "{}({}) is not supported on `{}.{value_column}` — the column's type doesn't fit the \
             aggregate (sum/avg need a numeric column; min/max numeric or text)",
            func.sql_name(),
            value_column,
            renderer.model_name(model),
        )));
    }
    let table = renderer.table_name(model)?;
    let quoted_value = quote_ident(&value_resolved.name)?;
    // Reports read counts and totals in the same statement. Fetch one
    // extra group so the caller can refuse a partial result.
    let count = if report { "COUNT(*), " } else { "" };
    let mut order = format!("ORDER BY ({key} IS NULL) ASC, {key} ASC");
    if report {
        debug_assert_eq!(func, AggFunc::Sum);
        write!(order, " LIMIT {}", crate::report::MAX_GROUPS + 1).unwrap();
    }
    if value_resolved.decimal_text {
        let col = renderer.column_text(0, &value_resolved)?;
        let keys = crate::decimal_text::key_exprs(&col);
        if matches!(func, AggFunc::Sum | AggFunc::Avg) {
            let sums: Vec<String> = keys.iter().map(|k| format!("SUM({k})")).collect();
            write!(
                renderer.sql,
                "SELECT {key}, {count}{}, COUNT({col}), SUM({}) FROM {table} AS t0",
                sums.join(", "),
                crate::decimal_text::malformed_expr(&col)
            )
            .expect("writing to a String cannot fail");
            renderer.render_where(model, filters)?;
            write!(renderer.sql, " GROUP BY {key} {order}")
                .expect("writing to a String cannot fail");
        } else {
            let dir = if func == AggFunc::Min { "ASC" } else { "DESC" };
            let ranking: Vec<String> = keys.iter().map(|k| format!("{k} {dir}")).collect();
            write!(
                renderer.sql,
                "SELECT k, v FROM (SELECT {key} AS k, {col} AS v, ROW_NUMBER() OVER \
                 (PARTITION BY {key} ORDER BY ({col} IS NULL) ASC, {}) AS rn FROM {table} AS t0",
                ranking.join(", ")
            )
            .expect("writing to a String cannot fail");
            renderer.render_where(model, filters)?;
            renderer
                .sql
                .push_str(") WHERE rn = 1 ORDER BY (k IS NULL) ASC, k ASC");
        }
        return Ok((renderer.sql, renderer.params));
    }
    let select = if pg_decimal_avg(backend, func, out) {
        format!("CAST(SUM(t0.{quoted_value}) AS TEXT), CAST(COUNT(t0.{quoted_value}) AS BIGINT)")
    } else {
        let inner = format!("{}(t0.{quoted_value})", func.sql_name());
        cast_expr(backend, &inner, out)?
    };
    write!(
        renderer.sql,
        "SELECT {key}, {count}{select} FROM {table} AS t0"
    )
    .expect("writing to a String cannot fail");
    renderer.render_where(model, filters)?;
    write!(renderer.sql, " GROUP BY {key} {order}").expect("writing to a String cannot fail");
    Ok((renderer.sql, renderer.params))
}

#[cfg(test)]
mod tests {
    //! SQL-dialect rendering tests: the exact statement and bind list for **both**
    //! backends, without a PostgreSQL server — the renderer is pure once the schema
    //! is in hand (built here by registering real models against in-memory SQLite;
    //! the schema is backend-independent, only the rendering dialect differs).

    use super::*;
    use crate::query::{FilterSpec, RelMode};
    use crate::{Repo, Resource};

    #[derive(Clone, toasty::Model, Resource)]
    struct Post {
        #[key]
        #[auto]
        id: Uuid,
        #[rush(required)]
        title: String,
        views: i64,
        rating: Option<f64>,
        #[has_many]
        comments: toasty::Deferred<Vec<Comment>>,
    }

    #[derive(Clone, toasty::Model, Resource)]
    struct Comment {
        #[key]
        #[auto]
        id: Uuid,
        #[rush(required)]
        body: String,
        #[index]
        post_id: Uuid,
        #[belongs_to(key = post_id, references = id)]
        post: toasty::Deferred<Post>,
    }

    async fn repo() -> Repo {
        Repo::builder()
            .register::<Post>()
            .register::<Comment>()
            .connect("sqlite::memory:")
            .await
            .unwrap()
    }

    fn render(
        repo: &Repo,
        backend: SqlBackend,
        filters: &[FilterNode],
        func: AggFunc,
        column: &str,
        out: ScalarKind,
    ) -> (String, Vec<SqlValue>) {
        let schema = repo.db().schema().clone();
        let model = <Post as Resource>::rush_model_id().unwrap();
        render_scalar(
            &schema.app,
            &schema.db,
            &schema.mapping,
            backend,
            model,
            filters,
            func,
            column,
            out,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn scalar_sql_per_dialect_with_parameter_placeholders() {
        let repo = repo().await;
        let filters = vec![
            FilterNode::Cmp(FilterSpec {
                field: "title",
                op: FilterOp::Like,
                value: Value::Text("A%".into()),
            }),
            FilterNode::Cmp(FilterSpec {
                field: "views",
                op: FilterOp::Ge,
                value: Value::Int(10),
            }),
        ];

        let (sql, params) = render(
            &repo,
            SqlBackend::Sqlite,
            &filters,
            AggFunc::Sum,
            "views",
            ScalarKind::Int,
        );
        assert_eq!(
            sql,
            "SELECT CAST(SUM(t0.\"views\") AS BIGINT) FROM \"posts\" AS t0 \
             WHERE (t0.\"title\" LIKE ?1) AND (t0.\"views\" >= ?2)"
        );
        assert_eq!(
            params,
            vec![SqlValue::String("A%".into()), SqlValue::I64(10)]
        );

        // Same statement on PostgreSQL: only the placeholder style changes.
        let (sql, params) = render(
            &repo,
            SqlBackend::Postgres,
            &filters,
            AggFunc::Sum,
            "views",
            ScalarKind::Int,
        );
        assert_eq!(
            sql,
            "SELECT CAST(SUM(t0.\"views\") AS BIGINT) FROM \"posts\" AS t0 \
             WHERE (t0.\"title\" LIKE $1) AND (t0.\"views\" >= $2)"
        );
        assert_eq!(
            params,
            vec![SqlValue::String("A%".into()), SqlValue::I64(10)]
        );
    }

    #[tokio::test]
    async fn like_family_sql_per_dialect() {
        let repo = repo().await;
        let node = |op| {
            vec![FilterNode::Cmp(FilterSpec {
                field: "title",
                op,
                value: Value::Text("a\\_b%".into()),
            })]
        };
        let sql_of = |backend, op| {
            render(
                &repo,
                backend,
                &node(op),
                AggFunc::Sum,
                "views",
                ScalarKind::Int,
            )
            .0
        };
        let head = "SELECT CAST(SUM(t0.\"views\") AS BIGINT) FROM \"posts\" AS t0 WHERE ";
        // Raw `like` stays raw: no ESCAPE clause, so `\` has no special meaning.
        assert_eq!(
            sql_of(SqlBackend::Sqlite, FilterOp::Like),
            format!("{head}(t0.\"title\" LIKE ?1)")
        );
        assert_eq!(
            sql_of(SqlBackend::Postgres, FilterOp::Like),
            format!("{head}(t0.\"title\" LIKE $1)")
        );
        assert_eq!(
            sql_of(SqlBackend::Sqlite, FilterOp::LikeEscaped),
            format!("{head}(t0.\"title\" LIKE ?1 ESCAPE '\\')")
        );
        assert_eq!(
            sql_of(SqlBackend::Sqlite, FilterOp::ILikeEscaped),
            format!("{head}(t0.\"title\" LIKE ?1 ESCAPE '\\')")
        );
        assert_eq!(
            sql_of(SqlBackend::Sqlite, FilterOp::ILike),
            format!("{head}(t0.\"title\" LIKE ?1)")
        );
        assert_eq!(
            sql_of(SqlBackend::Postgres, FilterOp::LikeEscaped),
            format!("{head}(t0.\"title\" LIKE $1 ESCAPE E'\\\\')")
        );
        assert_eq!(
            sql_of(SqlBackend::Postgres, FilterOp::ILikeEscaped),
            format!("{head}(t0.\"title\" ILIKE $1 ESCAPE E'\\\\')")
        );
        assert_eq!(
            sql_of(SqlBackend::Postgres, FilterOp::ILike),
            format!("{head}(t0.\"title\" ILIKE $1)")
        );
    }

    #[tokio::test]
    async fn float_casts_use_each_backends_spelling() {
        let repo = repo().await;
        let (sql, _) = render(
            &repo,
            SqlBackend::Sqlite,
            &[],
            AggFunc::Avg,
            "views",
            ScalarKind::Float,
        );
        assert_eq!(
            sql,
            "SELECT CAST(AVG(t0.\"views\") AS REAL) FROM \"posts\" AS t0"
        );

        let (sql, _) = render(
            &repo,
            SqlBackend::Postgres,
            &[],
            AggFunc::Avg,
            "views",
            ScalarKind::Float,
        );
        assert_eq!(
            sql,
            "SELECT CAST(AVG(t0.\"views\") AS DOUBLE PRECISION) FROM \"posts\" AS t0"
        );
    }

    #[tokio::test]
    async fn text_min_renders_without_a_cast() {
        let repo = repo().await;
        let (sql, _) = render(
            &repo,
            SqlBackend::Postgres,
            &[],
            AggFunc::Min,
            "title",
            ScalarKind::Text,
        );
        assert_eq!(sql, "SELECT MIN(t0.\"title\") FROM \"posts\" AS t0");
    }

    #[tokio::test]
    async fn null_in_and_combinators_render_inline_sql_only_for_structure() {
        let repo = repo().await;
        // IS NULL takes no parameter; IN takes one per candidate; OR groups nest.
        let filters = vec![FilterNode::Any(vec![
            FilterNode::Null {
                field: "rating",
                not: false,
            },
            FilterNode::All(vec![
                FilterNode::InList {
                    field: "views",
                    values: vec![Value::Int(1), Value::Int(2)],
                    not: false,
                },
                FilterNode::Null {
                    field: "rating",
                    not: true,
                },
            ]),
        ])];
        let (sql, params) = render(
            &repo,
            SqlBackend::Postgres,
            &filters,
            AggFunc::Max,
            "views",
            ScalarKind::Int,
        );
        assert_eq!(
            sql,
            "SELECT CAST(MAX(t0.\"views\") AS BIGINT) FROM \"posts\" AS t0 WHERE \
             (((t0.\"rating\" IS NULL) OR (((t0.\"views\" IN ($1, $2)) AND \
             (t0.\"rating\" IS NOT NULL)))))"
        );
        assert_eq!(params, vec![SqlValue::I64(1), SqlValue::I64(2)]);
    }

    #[tokio::test]
    async fn relation_predicates_render_as_correlated_exists() {
        let repo = repo().await;
        let filters = vec![FilterNode::Rel {
            relation: "comments",
            mode: RelMode::Any,
            node: Box::new(FilterNode::Cmp(FilterSpec {
                field: "body",
                op: FilterOp::Like,
                value: Value::Text("%spam%".into()),
            })),
        }];
        let (sql, params) = render(
            &repo,
            SqlBackend::Postgres,
            &filters,
            AggFunc::Sum,
            "views",
            ScalarKind::Int,
        );
        assert_eq!(
            sql,
            "SELECT CAST(SUM(t0.\"views\") AS BIGINT) FROM \"posts\" AS t0 WHERE \
             (EXISTS (SELECT 1 FROM \"comments\" AS t1 WHERE t1.\"post_id\" = t0.\"id\" \
             AND (t1.\"body\" LIKE $1)))"
        );
        assert_eq!(params, vec![SqlValue::String("%spam%".into())]);

        // `.none` is the NOT EXISTS direction — NULL-safe by construction.
        let filters = vec![FilterNode::Rel {
            relation: "comments",
            mode: RelMode::None,
            node: Box::new(FilterNode::Cmp(FilterSpec {
                field: "body",
                op: FilterOp::Like,
                value: Value::Text("%spam%".into()),
            })),
        }];
        let (sql, _) = render(
            &repo,
            SqlBackend::Sqlite,
            &filters,
            AggFunc::Sum,
            "views",
            ScalarKind::Int,
        );
        assert_eq!(
            sql,
            "SELECT CAST(SUM(t0.\"views\") AS BIGINT) FROM \"posts\" AS t0 WHERE \
             (NOT EXISTS (SELECT 1 FROM \"comments\" AS t1 WHERE t1.\"post_id\" = t0.\"id\" \
             AND (t1.\"body\" LIKE ?1)))"
        );
    }

    #[tokio::test]
    async fn group_count_orders_keys_with_the_null_group_last() {
        let repo = repo().await;
        let schema = repo.db().schema().clone();
        let model = <Post as Resource>::rush_model_id().unwrap();
        let (sql, params) = render_group_count(
            &schema.app,
            &schema.db,
            &schema.mapping,
            SqlBackend::Postgres,
            model,
            &[FilterNode::Cmp(FilterSpec {
                field: "views",
                op: FilterOp::Gt,
                value: Value::Int(0),
            })],
            &GroupSpec::Column("title"),
            ScalarKind::Text,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT t0.\"title\", CAST(COUNT(*) AS BIGINT) FROM \"posts\" AS t0 \
             WHERE (t0.\"views\" > $1) GROUP BY t0.\"title\" \
             ORDER BY (t0.\"title\" IS NULL) ASC, t0.\"title\" ASC"
        );
        assert_eq!(params, vec![SqlValue::I64(0)]);
    }

    #[tokio::test]
    async fn a_local_day_key_renders_per_dialect_and_only_on_an_integer_column() {
        let repo = repo().await;
        let schema = repo.db().schema().clone();
        let model = <Post as Resource>::rush_model_id().unwrap();
        let day = |column: &'static str| GroupSpec::LocalDay {
            column,
            tz: onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap(),
        };
        let render = |backend, key: &GroupSpec, kind| {
            render_group_count(
                &schema.app,
                &schema.db,
                &schema.mapping,
                backend,
                model,
                &[],
                key,
                kind,
            )
        };
        let (pg, _) = render(SqlBackend::Postgres, &day("views"), ScalarKind::Text).unwrap();
        assert!(
            pg.contains(
                "to_char(to_timestamp(t0.\"views\") AT TIME ZONE 'Europe/Warsaw', 'YYYY-MM-DD')"
            ),
            "{pg}"
        );
        let (lite, _) = render(SqlBackend::Sqlite, &day("views"), ScalarKind::Text).unwrap();
        assert!(
            lite.contains("date(t0.\"views\" + (CASE WHEN t0.\"views\" < "),
            "{lite}"
        );
        assert!(lite.contains("'unixepoch')"), "{lite}");
        // UTC has no clock change: a constant offset, no CASE.
        let utc = GroupSpec::LocalDay {
            column: "views",
            tz: onrush_core::time::TimeZone::utc(),
        };
        let (lite, _) = render(SqlBackend::Sqlite, &utc, ScalarKind::Text).unwrap();
        assert!(
            lite.contains("date(t0.\"views\" + 0, 'unixepoch')"),
            "{lite}"
        );
        // A text column is no epoch-second column.
        assert!(render(SqlBackend::Sqlite, &day("title"), ScalarKind::Text).is_err());
    }

    #[tokio::test]
    async fn values_never_reach_the_sql_string() {
        let repo = repo().await;
        // The classic injection probe arrives as a *value*; the statement must carry
        // only a placeholder, with the probe in the bind list.
        let probe = "x'; DROP TABLE posts; --";
        let filters = vec![FilterNode::Cmp(FilterSpec {
            field: "title",
            op: FilterOp::Eq,
            value: Value::Text(probe.into()),
        })];
        for backend in [SqlBackend::Sqlite, SqlBackend::Postgres] {
            let (sql, params) = render(
                &repo,
                backend,
                &filters,
                AggFunc::Min,
                "views",
                ScalarKind::Int,
            );
            assert!(!sql.contains("DROP"), "value leaked into SQL: {sql}");
            assert_eq!(params, vec![SqlValue::String(probe.into())]);
        }
    }

    #[tokio::test]
    async fn type_and_name_misuse_is_rejected_at_render_time() {
        let repo = repo().await;
        let schema = repo.db().schema().clone();
        let model = <Post as Resource>::rush_model_id().unwrap();
        let render = |func: AggFunc, column: &str, out: ScalarKind| {
            render_scalar(
                &schema.app,
                &schema.db,
                &schema.mapping,
                SqlBackend::Sqlite,
                model,
                &[],
                func,
                column,
                out,
            )
        };
        // SUM over text, AVG over text, MIN claiming the wrong output type,
        // unknown column: all loud errors (a hand-built FieldRef can lie; the
        // schema cannot).
        assert!(render(AggFunc::Sum, "title", ScalarKind::Int).is_err());
        assert!(render(AggFunc::Avg, "title", ScalarKind::Float).is_err());
        assert!(render(AggFunc::Min, "views", ScalarKind::Text).is_err());
        assert!(render(AggFunc::Max, "nope", ScalarKind::Int).is_err());
    }

    #[test]
    fn decode_covers_the_scalar_set() {
        assert_eq!(i64::from_sql_scalar(&SqlValue::I64(7)).unwrap(), 7);
        assert_eq!(f64::from_sql_scalar(&SqlValue::F64(1.5)).unwrap(), 1.5);
        assert_eq!(
            String::from_sql_scalar(&SqlValue::String("x".into())).unwrap(),
            "x"
        );
        assert!(bool::from_sql_scalar(&SqlValue::Bool(true)).unwrap());
        assert!(bool::from_sql_scalar(&SqlValue::I64(1)).unwrap());
        assert_eq!(
            Option::<i64>::from_sql_scalar(&SqlValue::Null).unwrap(),
            None
        );
        assert_eq!(
            Option::<i64>::from_sql_scalar(&SqlValue::I64(3)).unwrap(),
            Some(3)
        );
        // Mismatches are loud, not defaulted.
        assert!(i64::from_sql_scalar(&SqlValue::String("7".into())).is_err());
        assert!(String::from_sql_scalar(&SqlValue::I64(7)).is_err());
    }

    #[test]
    fn uuid_binds_and_decodes_by_storage() {
        let u = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);
        assert_eq!(
            UuidStorage::Blob.bind(u),
            SqlValue::Bytes(u.as_bytes().to_vec())
        );
        assert_eq!(UuidStorage::Native.bind(u), SqlValue::Uuid(u));
        assert_eq!(UuidStorage::Text.bind(u), SqlValue::String(u.to_string()));
        assert_eq!(UuidStorage::Blob.decode_hint(), SqlType::Bytes);
        assert_eq!(UuidStorage::Native.decode_hint(), SqlType::Bytes);
        assert_eq!(UuidStorage::Text.decode_hint(), SqlType::Bytes);
        // All three storages decode to the same uuid; anything else is an error.
        for raw in [
            SqlValue::Bytes(u.as_bytes().to_vec()),
            SqlValue::Uuid(u),
            SqlValue::String(u.to_string()),
        ] {
            assert_eq!(Uuid::from_sql_scalar(&raw).unwrap(), u);
        }
        assert!(Uuid::from_sql_scalar(&SqlValue::Bytes(vec![1, 2])).is_err());
        assert!(Uuid::from_sql_scalar(&SqlValue::String("nope".into())).is_err());
        assert!(Uuid::from_sql_scalar(&SqlValue::I64(1)).is_err());
        assert_eq!(
            Option::<Uuid>::from_sql_scalar(&SqlValue::Null).unwrap(),
            None
        );
    }

    /// The i64 SQL of the bulk writes and the `delete_unless_last` statements, pinned for
    /// both dialects: adding uuid support must not move a byte of what an `i64` app sends.
    #[tokio::test]
    async fn i64_bulk_write_and_delete_unless_last_sql_is_pinned() {
        // The subject is the `i64` key, so this test keeps its own `i64` models (the
        // module's `Post`/`Comment` are `Uuid`-keyed since U1b).
        #[derive(Clone, toasty::Model, Resource)]
        struct Post {
            #[key]
            #[auto]
            id: i64,
            #[has_many]
            comments: toasty::Deferred<Vec<Comment>>,
        }

        #[derive(Clone, toasty::Model, Resource)]
        struct Comment {
            #[key]
            #[auto]
            id: i64,
            #[rush(required)]
            body: String,
            #[index]
            post_id: i64,
            #[belongs_to(key = post_id, references = id)]
            post: toasty::Deferred<Post>,
        }

        // Bare toasty `Db`, not `Repo::builder().connect`: this test only needs the schema.
        let mut models = toasty::schema::ModelSet::default();
        <Post as toasty::schema::Model>::register(&mut models);
        <Comment as toasty::schema::Model>::register(&mut models);
        let mut builder = toasty::Db::builder();
        builder.models(models);
        let db = builder.connect("sqlite::memory:").await.unwrap();
        let schema = db.schema().clone();
        let model = <Comment as Resource>::rush_model_id().unwrap();
        let cmp = |field: &'static str, value: i64| {
            FilterNode::Cmp(FilterSpec {
                field,
                op: FilterOp::Eq,
                value: Value::Int(value),
            })
        };
        let filters = vec![cmp("post_id", 3), cmp("id", 9)];
        let sets = vec![
            ("post_id".to_string(), Value::Int(5)),
            ("body".to_string(), Value::Text("t".into())),
        ];
        let mut got = Vec::new();
        for backend in [SqlBackend::Sqlite, SqlBackend::Postgres] {
            let (a, m, mp) = (&schema.app, &schema.db, &schema.mapping);
            got.push(format!(
                "{:?}",
                render_update_all(a, m, mp, backend, model, &filters, &sets, None, &[]).unwrap()
            ));
            got.push(format!(
                "{:?}",
                render_delete_all(a, m, mp, backend, model, &filters, &[]).unwrap()
            ));
            let target =
                render_select_target(a, m, mp, backend, model, &filters, "post_id").unwrap();
            got.push(format!("{:?} {:?} {:?}", target.0, target.1, target.2));
            for lock in [true, false] {
                let r = render_select_locked(a, m, mp, backend, model, &filters, "post_id", lock)
                    .unwrap();
                got.push(format!("{:?} {:?} {:?}", r.0, r.1, r.2));
            }
            let pk: Vec<_> = target
                .3
                .into_iter()
                .map(|c| (c, SqlValue::I64(9)))
                .collect();
            got.push(format!(
                "{:?}",
                render_delete_by_pk(a, m, mp, backend, model, &filters, pk).unwrap()
            ));
        }
        let expected: Vec<&str> = vec![
            r#"("UPDATE \"comments\" SET \"post_id\" = ?1, \"body\" = ?2 WHERE (\"comments\".\"post_id\" = ?3) AND (\"comments\".\"id\" = ?4)", [I64(5), String("t"), I64(3), I64(9)])"#,
            r#"("DELETE FROM \"comments\" WHERE (\"comments\".\"post_id\" = ?1) AND (\"comments\".\"id\" = ?2)", [I64(3), I64(9)])"#,
            r#""SELECT \"post_id\", \"id\" FROM \"comments\" WHERE (\"comments\".\"post_id\" = ?1) AND (\"comments\".\"id\" = ?2)" [I64(3), I64(9)] Int"#,
            r#""SELECT \"post_id\" FROM \"comments\" WHERE (\"comments\".\"post_id\" = ?1) AND (\"comments\".\"id\" = ?2) ORDER BY \"id\"" [I64(3), I64(9)] Int"#,
            r#""SELECT \"post_id\" FROM \"comments\" WHERE (\"comments\".\"post_id\" = ?1) AND (\"comments\".\"id\" = ?2)" [I64(3), I64(9)] Int"#,
            r#"("DELETE FROM \"comments\" WHERE (\"comments\".\"post_id\" = ?1) AND (\"comments\".\"id\" = ?2) AND (\"comments\".\"id\" = ?3)", [I64(3), I64(9), I64(9)])"#,
            r#"("UPDATE \"comments\" SET \"post_id\" = $1, \"body\" = $2 WHERE (\"comments\".\"post_id\" = $3) AND (\"comments\".\"id\" = $4)", [I64(5), String("t"), I64(3), I64(9)])"#,
            r#"("DELETE FROM \"comments\" WHERE (\"comments\".\"post_id\" = $1) AND (\"comments\".\"id\" = $2)", [I64(3), I64(9)])"#,
            r#""SELECT \"post_id\", \"id\" FROM \"comments\" WHERE (\"comments\".\"post_id\" = $1) AND (\"comments\".\"id\" = $2)" [I64(3), I64(9)] Int"#,
            r#""SELECT \"post_id\" FROM \"comments\" WHERE (\"comments\".\"post_id\" = $1) AND (\"comments\".\"id\" = $2) ORDER BY \"id\" FOR UPDATE" [I64(3), I64(9)] Int"#,
            r#""SELECT \"post_id\" FROM \"comments\" WHERE (\"comments\".\"post_id\" = $1) AND (\"comments\".\"id\" = $2)" [I64(3), I64(9)] Int"#,
            r#"("DELETE FROM \"comments\" WHERE (\"comments\".\"post_id\" = $1) AND (\"comments\".\"id\" = $2) AND (\"comments\".\"id\" = $3)", [I64(3), I64(9), I64(9)])"#,
        ];
        assert_eq!(got, expected);
    }
}

/// Why a row is locked: the wording of [`RowLocker::lock_row`]'s refusals.
#[derive(Clone, Copy)]
pub(crate) enum LockFor {
    /// A hooked update's stored-row read.
    Hook,
    /// A typed action's read-compute-write.
    Action,
    /// An audited update's read of the before values.
    Audit,
    /// An explicit `TxRepo::lock_row` or `fetch_locked` call.
    Explicit,
    /// The parent or the row of a write that an `#[invariant]` judges.
    Invariant,
}

/// Locks one row by primary key inside an open transaction, for the validation hook's
/// stored-row read and a typed action's read of the record it computes from. Carries the schema and backend so a [`TxRepo`](crate::TxRepo) (which
/// holds no `Repo`) can render the statement.
#[derive(Clone)]
pub(crate) struct RowLocker {
    schema: std::sync::Arc<toasty_core::Schema>,
    /// The backend, or the unsupported scheme's name: a hooked update on a backend that
    /// can neither lock a row nor be known to serialize writers is refused, not run
    /// unlocked.
    backend: std::result::Result<SqlBackend, String>,
    /// Whether the transaction holds SQLite's write lock from its first statement
    /// (`BEGIN IMMEDIATE`/`EXCLUSIVE`). Irrelevant off SQLite.
    writer_serialized: bool,
}

impl RowLocker {
    /// The backend of the repo that opened the transaction.
    pub(crate) fn backend(&self) -> std::result::Result<SqlBackend, String> {
        self.backend.clone()
    }

    /// Whether the transaction holds the SQLite write lock from its first statement.
    pub(crate) fn writer_serialized(&self) -> bool {
        self.writer_serialized
    }

    pub(crate) fn for_repo(repo: &Repo, writer_serialized: bool) -> Self {
        Self {
            schema: repo.db().schema().clone(),
            backend: repo.sql_backend(),
            writer_serialized,
        }
    }

    /// Take the transaction-scoped advisory lock named `key` (`pg_advisory_xact_lock`), for an
    /// aggregate `#[invariant]` with a `scope` (ADR 0060). It is held to the commit or the
    /// rollback. SQLite needs none: the write lock of the transaction serializes writers (a
    /// deferred transaction is refused, as in [`lock_row`](Self::lock_row)).
    pub(crate) async fn lock_scope(
        &self,
        exec: &mut dyn toasty::Executor,
        key: &str,
    ) -> Result<()> {
        let backend = match &self.backend {
            Ok(backend) => *backend,
            Err(scheme) => {
                return Err(Error::internal(format!(
                    "an aggregate `#[invariant]` with a `scope` must lock under the `{scheme}`                      backend, which is not supported (supported: sqlite, postgres)"
                )));
            }
        };
        if backend == SqlBackend::Sqlite {
            if self.writer_serialized {
                return Ok(());
            }
            return Err(Error::internal(
                "an aggregate `#[invariant]` must run in one serialized step; this transaction                  was opened with a deferred SQLite mode, which does not hold the write lock.                  Open it with TransactionMode::Immediate (the default) instead",
            ));
        }
        run_on(
            exec,
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))::text".to_string(),
            vec![SqlValue::String(key.to_string())],
            Vec::new(),
        )
        .await?;
        Ok(())
    }

    /// `SELECT id FROM t WHERE id = $1 FOR UPDATE` on PostgreSQL. SQLite has no row
    /// locks: the enclosing transaction's `BEGIN IMMEDIATE` is the serialization, so a
    /// transaction opened with a deferred mode is refused rather than run unserialized.
    pub(crate) async fn lock_row<R: Resource>(
        &self,
        exec: &mut dyn toasty::Executor,
        id: R::Id,
        why: LockFor,
    ) -> Result<()> {
        let subject = match why {
            LockFor::Hook => "has a validation hook, so its update",
            LockFor::Action => "is the target of a typed action, which",
            LockFor::Audit => "is `#[rush(audited)]`, so its update reads the before values and",
            LockFor::Explicit => "is locked by `lock_row` or `fetch_locked`, which",
            LockFor::Invariant => "is judged by an `#[invariant]`, which",
        };
        let backend = match &self.backend {
            Ok(backend) => *backend,
            Err(scheme) => {
                return Err(Error::internal(format!(
                    "`{}` {subject} must read the stored row under a lock, and the `{scheme}` \
                     backend is not supported (supported: sqlite, postgres)",
                    R::resource_schema().name
                )));
            }
        };
        if backend == SqlBackend::Sqlite {
            if self.writer_serialized {
                return Ok(());
            }
            return Err(Error::internal(format!(
                "`{}` {subject} must read the stored row and write it in one serialized step; \
                 this transaction was opened with a deferred SQLite mode, which does not hold \
                 the write lock. Open it with TransactionMode::Immediate (the default) instead",
                R::resource_schema().name
            )));
        }
        let model = R::rush_model_id().ok_or_else(bulk_unsupported::<R>)?;
        let filters = [FilterNode::Cmp(crate::query::FilterSpec {
            field: "id",
            op: crate::query::FilterOp::Eq,
            value: id.into(),
        })];
        let (sql, params, _kind) = render_select_locked(
            &self.schema.app,
            &self.schema.db,
            &self.schema.mapping,
            backend,
            model,
            &filters,
            "id",
            true,
        )?;
        run_on(exec, sql, params, Vec::new()).await?;
        Ok(())
    }
}
