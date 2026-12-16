//! Copy a whole database into another one: SQLite to PostgreSQL, PostgreSQL to SQLite, or one
//! backend to another database of the same kind (ADR 0037).
//!
//! The CLI is `rush db copy --from <url> --to <url>`. The library function is
//! [`copy_database`]. An app calls it from its own binary (it needs the models), or from a test.
//!
//! ```no_run
//! // no_run: it needs a PostgreSQL server and a SQLite file.
//! # async fn demo() -> onrush_core::Result<()> {
//! use onrush_orm::copy::{CopyOptions, copy_database};
//! use onrush_orm::Repo;
//!
//! let source = Repo::builder().register_all().connect("sqlite:app.db").await?;
//! let target = Repo::builder()
//!     .register_all()
//!     .connect("postgres://app@localhost/app")
//!     .await?;
//! let report = copy_database(&source, &target, CopyOptions::new()).await?;
//! println!("{report}");
//! # Ok(())
//! # }
//! ```
//!
//! # What it copies
//!
//! - **Every registered model table**, with its rows exactly: keys, uuids, `Decimal` text,
//!   `datetime` seconds and `NULL`s. This includes the tables that onrush owns and that a
//!   registered model brings: `onrush_audit` (an audited resource) and `rush_sequences` (a
//!   `#[rush(sequence)]` column).
//! - **`onrush_jobs`**, when the source has it. The target must have it too. An app with
//!   migrations has the table from them (`rush db baseline` and `rush db diff` write it when the
//!   `jobs` feature is on), so `rush db migrate` on the target is enough. An app without
//!   migrations boots the target app once. To leave the table out, use
//!   [`CopyOptions::skip_table`]. A job that was `running` stays
//!   `running`. The reaper of the target gives it back after the visibility timeout, and the
//!   job runs again (at least once, as after a crash).
//! - **Any other table** that you name with [`CopyOptions::table`]. Its columns must be
//!   `integer`, `boolean`, `real`, `text`, `blob`, `uuid` or `numeric` types. A table with a
//!   primary key of one column is read in windows of that key. Any other table is read in a
//!   slower order of all its columns.
//!
//! # What it does not copy
//!
//! - **Sessions.** They live in a signed cookie. There is no table.
//! - **`schema_migrations`.** The ledger belongs to the database. The target has its own: migrate
//!   it to the same version before the copy.
//! - **`onrush_idempotency_keys`.** The keys expire after 24 hours, and the outcome of a request
//!   that was in flight cannot move to another database. Name the table with
//!   [`CopyOptions::table`] to copy it anyway.
//! - **`onrush_id_map` and `onrush_id_migration`** (the SQLite uuid migrator) and any table that
//!   no model declares.
//!
//! [`CopyReport::not_copied`] lists the tables of the source that the run left out.
//!
//! # How it works
//!
//! 1. **Preflight.** Both repos must pass [`Repo::check_schema`], and must declare the same
//!    tables, the same columns and the same kinds of value. A mismatch is refused. The target
//!    must be empty, unless you ask for [`CopyOptions::truncate`]: then the copy empties the
//!    copied tables first, in the same transaction. `truncate` with a source that has no rows
//!    is refused (a swapped source and target). Two repos that reach one database are refused:
//!    the check asks the connections (the SQLite file, a PostgreSQL advisory lock), not the
//!    URLs, and no message prints a URL.
//! 2. **Read.** One read transaction on the source gives a snapshot: the whole copy sees one
//!    state of the source, even when a writer is active. Stop the app that writes to it anyway: a
//!    row that it writes after the snapshot is not in the copy. A table is read in windows of
//!    [`CopyOptions::batch_rows`] rows by key, so no table is ever loaded whole.
//! 3. **Write.** One transaction on the target holds every table, so a failure leaves the target
//!    as it was. Tables go in foreign-key order. On a SQLite target the keys are off during the
//!    copy and `PRAGMA foreign_key_check` runs before the commit. On a PostgreSQL target a
//!    table that references itself (or a cycle of tables) goes in key order, one `INSERT` for
//!    each window (a wide table splits a window at 20 000 values). PostgreSQL checks a key at the end of each `INSERT`. So a tree whose parents
//!    are older than their children copies, and so does a reference inside one window. A row
//!    that references a row of a later window breaks the key and rolls the copy back.
//! 4. **Counters.** On PostgreSQL, every integer column with a sequence or identity moves to the
//!    largest copied value (`setval`). Without it, the next `INSERT` of an audit row fails with
//!    `Key (id)=(1) already exists`. `rush_sequences` is a plain table: its rows are copied, so
//!    the numbers of a `#[rush(sequence)]` column go on where they stopped.
//! 5. **Check.** For each table, the rows read, the rows counted in the snapshot and the rows
//!    counted in the target must be equal. A difference rolls the whole copy back.
//!
//! Value types map between backends like this: a uuid is 16 bytes on SQLite and a native `uuid`
//! on PostgreSQL; a `Decimal` is `TEXT` on SQLite and `numeric` on PostgreSQL (the text is copied
//! as it is, so `19.90` stays `19.90`); a `bool` is `0`/`1` on SQLite.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use toasty::schema::db;
use toasty::stmt::{Type as StmtType, Value};

use onrush_core::uuid::Uuid;
use onrush_core::{Error, Result};

use crate::repo::{Repo, SqlBackend};

/// The default number of rows that one window reads.
pub const DEFAULT_BATCH_ROWS: usize = 1000;
/// The most bind parameters that one `INSERT` uses. PostgreSQL allows 65535 and SQLite 32766.
const MAX_BINDS: usize = 20_000;
/// Tables that onrush owns and that the copy takes when the source has them.
const DEFAULT_EXTRA_TABLES: [&str; 1] = ["onrush_jobs"];

/// What one table copy did. [`CopyOptions::on_progress`] receives one for each table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCopy {
    /// The table name.
    pub table: String,
    /// The rows that the source snapshot holds, and that the target holds after the copy.
    pub rows: u64,
}

/// A counter that the copy moved on a PostgreSQL target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterFix {
    /// The table.
    pub table: String,
    /// The integer column that has the sequence.
    pub column: String,
    /// The largest value of the column. The next value is one more.
    pub value: i64,
}

/// What [`copy_database`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Each copied table with its row count, in the order of the copy.
    pub tables: Vec<TableCopy>,
    /// The counters that the copy moved (PostgreSQL target).
    pub counters: Vec<CounterFix>,
    /// Tables of the source that the copy left out (the ledger, expiring keys, unknown tables).
    pub not_copied: Vec<String>,
    /// The tables of the target that `truncate` emptied, with the rows that each held before.
    pub emptied: Vec<TableCopy>,
}

impl CopyReport {
    /// The number of rows in all copied tables.
    pub fn total_rows(&self) -> u64 {
        self.tables.iter().map(|t| t.rows).sum()
    }
}

impl fmt::Display for CopyReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for t in &self.emptied {
            writeln!(f, "emptied {}: {} rows", t.table, t.rows)?;
        }
        for t in &self.tables {
            writeln!(f, "copied {}: {} rows", t.table, t.rows)?;
        }
        for c in &self.counters {
            writeln!(f, "counter {}.{} now at {}", c.table, c.column, c.value)?;
        }
        if !self.not_copied.is_empty() {
            writeln!(f, "not copied: {}", self.not_copied.join(", "))?;
        }
        write!(
            f,
            "done: {} tables, {} rows",
            self.tables.len(),
            self.total_rows()
        )
    }
}

/// A bind value with the storage type that a `NULL` of it needs (toasty cannot infer one).
type Bind = (Value, db::Type);

fn text(s: impl Into<String>) -> Bind {
    (Value::String(s.into()), db::Type::Text)
}

fn bind_all<S>(
    statement: S,
    binds: Vec<Bind>,
    bind: impl Fn(S, Value) -> S,
    bind_typed: impl Fn(S, Value, db::Type) -> S,
) -> S {
    binds.into_iter().fold(statement, |s, (v, ty)| {
        if matches!(v, Value::Null) {
            bind_typed(s, v, ty)
        } else {
            bind(s, v)
        }
    })
}

type Progress = Arc<dyn Fn(&TableCopy) + Send + Sync>;

/// Options for [`copy_database`].
#[derive(Clone)]
pub struct CopyOptions {
    truncate: bool,
    batch_rows: usize,
    tables: Vec<String>,
    skip: Vec<String>,
    progress: Option<Progress>,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CopyOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopyOptions")
            .field("truncate", &self.truncate)
            .field("batch_rows", &self.batch_rows)
            .field("tables", &self.tables)
            .field("skip", &self.skip)
            .finish_non_exhaustive()
    }
}

impl CopyOptions {
    /// The defaults: refuse a target that has rows, and read windows of
    /// [`DEFAULT_BATCH_ROWS`] rows.
    pub fn new() -> Self {
        Self {
            truncate: false,
            batch_rows: DEFAULT_BATCH_ROWS,
            tables: Vec::new(),
            skip: Vec::new(),
            progress: None,
        }
    }

    /// Delete the rows of every copied table in the target first (in the same transaction as the
    /// copy). Without it, a target with rows is refused.
    pub fn truncate(mut self, yes: bool) -> Self {
        self.truncate = yes;
        self
    }

    /// The rows that one window reads. At least 1.
    pub fn batch_rows(mut self, rows: usize) -> Self {
        self.batch_rows = rows.max(1);
        self
    }

    /// Also copy a table that no model declares. Both databases must have it, with the same
    /// columns.
    pub fn table(mut self, name: impl Into<String>) -> Self {
        self.tables.push(name.into());
        self
    }

    /// Leave a table out: a model table, or a default one such as `onrush_jobs`. A model table
    /// that you skip must have no rows that another table references.
    pub fn skip_table(mut self, name: impl Into<String>) -> Self {
        self.skip.push(name.into());
        self
    }

    /// Call `f` after each table is copied and counted.
    pub fn on_progress(mut self, f: impl Fn(&TableCopy) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }
}

/// The logical kind of a column. The two backends store it differently, and the copy converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    Int,
    Float,
    Text,
    Bytes,
    /// 16 bytes on SQLite, a native uuid on PostgreSQL.
    Uuid,
    /// `TEXT` on SQLite, `numeric` on PostgreSQL.
    Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Col {
    name: String,
    kind: Kind,
}

#[derive(Debug, Clone)]
struct Plan {
    name: String,
    cols: Vec<Col>,
    /// The single key column, when the table has one.
    key: Option<String>,
}

impl Plan {
    /// The same columns and kinds, whatever the order.
    fn same_shape(&self, other: &Plan) -> bool {
        let shape = |p: &Plan| -> BTreeMap<String, Kind> {
            p.cols.iter().map(|c| (c.name.clone(), c.kind)).collect()
        };
        shape(self) == shape(other)
    }
}

/// One value, as read from one backend and written to the other.
#[derive(Debug, Clone, PartialEq)]
enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    Uuid(Uuid),
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn unsupported(table: &str, column: &str, what: impl fmt::Debug) -> Error {
    crate::migrations::refuse(format!(
        "cannot copy column `{table}.{column}` of type {what:?}: `rush db copy` handles booleans, \
         integers, floats, text, bytes, uuids and decimals"
    ))
}

/// The kind of a model column from its storage type and its model type.
fn model_kind(db_: &toasty::Db, table: &str, column: &db::Column) -> Result<Kind> {
    let uuid_field = crate::aggregate::is_uuid_model_column(db_, table, &column.name);
    let decimal_field = crate::aggregate::is_decimal_model_column(db_, table, &column.name);
    Ok(match &column.storage_ty {
        db::Type::Boolean => Kind::Bool,
        db::Type::Integer(_) | db::Type::UnsignedInteger(_) => Kind::Int,
        db::Type::Float(_) => Kind::Float,
        // A uuid field with `#[column(type = text)]` stores hyphenated text on both backends.
        db::Type::Text | db::Type::VarChar(_) if decimal_field => Kind::Decimal,
        db::Type::Text | db::Type::VarChar(_) => Kind::Text,
        db::Type::Numeric(None) => Kind::Decimal,
        db::Type::Uuid => Kind::Uuid,
        db::Type::Blob | db::Type::Binary(_) if uuid_field => Kind::Uuid,
        db::Type::Blob | db::Type::Binary(_) => Kind::Bytes,
        other => return Err(unsupported(table, &column.name, other)),
    })
}

/// The copy plan of every model table of `repo`, by table name.
fn model_plans(repo: &Repo) -> Result<BTreeMap<String, Plan>> {
    let mut plans = BTreeMap::new();
    for table in &repo.db().schema().db.tables {
        let mut cols = Vec::new();
        for column in &table.columns {
            cols.push(Col {
                name: column.name.clone(),
                kind: model_kind(repo.db(), &table.name, column)?,
            });
        }
        let key_cols: Vec<&db::Column> = table.primary_key_columns().collect();
        let key = match key_cols.as_slice() {
            [one] => Some(one.name.clone()),
            _ => None,
        };
        plans.insert(
            table.name.clone(),
            Plan {
                name: table.name.clone(),
                cols,
                key,
            },
        );
    }
    Ok(plans)
}

fn kind_of_live(table: &str, column: &str, ty: &str) -> Result<Kind> {
    let ty = ty.to_ascii_lowercase();
    Ok(match ty.as_str() {
        "integer" | "int" | "bigint" | "smallint" | "tinyint" | "mediumint" | "int2" | "int4"
        | "int8" => Kind::Int,
        "boolean" | "bool" => Kind::Bool,
        "real" | "double" | "double precision" | "float" | "float4" | "float8" => Kind::Float,
        "text" | "character varying" | "character" | "varchar" | "char" | "bpchar" | "clob" => {
            Kind::Text
        }
        "blob" | "bytea" => Kind::Bytes,
        "uuid" => Kind::Uuid,
        "numeric" | "decimal" => Kind::Decimal,
        _ if ty.starts_with("varchar(") || ty.starts_with("char(") => Kind::Text,
        _ => return Err(unsupported(table, column, ty)),
    })
}

/// The plan of a table that no model declares, from the live catalog. `None` when the database
/// has no such table.
async fn live_plan(repo: &Repo, backend: SqlBackend, name: &str) -> Result<Option<Plan>> {
    let catalog = repo.live_catalog().await?;
    if !catalog.tables.contains(name) {
        return Ok(None);
    }
    let mut link = Link::new(repo.connection().await?);
    // The third column is the place of the column in the primary key (0: not in it).
    let sql = match backend {
        SqlBackend::Sqlite => "SELECT name, type, pk FROM pragma_table_info(?1)".to_string(),
        SqlBackend::Postgres => "SELECT c.column_name::text, c.data_type::text, \
             (SELECT COUNT(*) FROM information_schema.table_constraints tc \
              JOIN information_schema.key_column_usage k \
                ON k.constraint_name = tc.constraint_name \
               AND k.table_schema = tc.table_schema AND k.table_name = tc.table_name \
              WHERE tc.constraint_type = 'PRIMARY KEY' AND tc.table_schema = c.table_schema \
                AND tc.table_name = c.table_name AND k.column_name = c.column_name)::bigint \
             FROM information_schema.columns c \
             WHERE c.table_schema = current_schema() AND c.table_name = $1 \
             ORDER BY c.ordinal_position"
            .to_string(),
    };
    let rows = link
        .query(
            sql,
            vec![text(name)],
            vec![StmtType::String, StmtType::String, StmtType::I64],
        )
        .await?;
    let mut cols = Vec::new();
    let mut key_cols = Vec::new();
    for row in rows {
        let mut fields = record(row).into_iter();
        let (Some(Value::String(column)), Some(Value::String(ty)), pk) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if matches!(pk, Some(Value::I64(n)) if n > 0) {
            key_cols.push(column.clone());
        }
        let kind = kind_of_live(name, &column, &ty)?;
        cols.push(Col { name: column, kind });
    }
    // Only a single-column primary key is unique: a window `WHERE key > last` over another
    // column would skip rows that share a value.
    let key = match key_cols.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    };
    Ok(Some(Plan {
        name: name.to_string(),
        cols,
        key,
    }))
}

fn record(row: Value) -> Vec<Value> {
    match row {
        Value::Record(r) => r.into_iter().collect(),
        other => vec![other],
    }
}

// ---------------------------------------------------------------------------
// One database connection whose statements cannot panic the caller
// ---------------------------------------------------------------------------

/// A held connection. Toasty's SQLite driver panics inside its own task on a type it cannot
/// decode. Each call runs in a spawned task, so a panic becomes an error with a message.
struct Link {
    conn: Option<toasty::db::Connection>,
}

impl Link {
    fn new(conn: toasty::db::Connection) -> Self {
        Self { conn: Some(conn) }
    }

    async fn statement(&mut self, sql: String, binds: Vec<Bind>) -> Result<u64> {
        let conn = self.take()?;
        let shown = sql.clone();
        let task = tokio::spawn(async move {
            let mut conn = conn;
            let result = bind_all(
                toasty::sql::statement(sql),
                binds,
                |s, v| s.bind(v),
                |s, v, ty| s.bind_typed(v, ty),
            )
            .exec(&mut conn)
            .await;
            (conn, result)
        });
        self.finish(task.await, &shown)
    }

    async fn query(
        &mut self,
        sql: String,
        binds: Vec<Bind>,
        types: Vec<StmtType>,
    ) -> Result<Vec<Value>> {
        let conn = self.take()?;
        let shown = sql.clone();
        let task = tokio::spawn(async move {
            let mut conn = conn;
            let result = bind_all(
                toasty::sql::query(sql),
                binds,
                |s, v| s.bind(v),
                |s, v, ty| s.bind_typed(v, ty),
            )
            .column_types(types)
            .exec(&mut conn)
            .await;
            (conn, result)
        });
        self.finish(task.await, &shown)
    }

    fn take(&mut self) -> Result<toasty::db::Connection> {
        self.conn
            .take()
            .ok_or_else(|| Error::internal("the database connection was lost during the copy"))
    }

    fn finish<T>(
        &mut self,
        joined: std::result::Result<
            (
                toasty::db::Connection,
                std::result::Result<T, toasty::Error>,
            ),
            tokio::task::JoinError,
        >,
        sql: &str,
    ) -> Result<T> {
        match joined {
            Ok((conn, result)) => {
                self.conn = Some(conn);
                result.map_err(|e| crate::migrations::refuse(format!("`{sql}` failed: {e}")))
            }
            Err(join) => {
                let detail = if join.is_panic() {
                    let panic = join.into_panic();
                    panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "the database driver panicked".to_string())
                } else {
                    join.to_string()
                };
                // A panic or a cancelled task is a bug, not a refusal: keep the label.
                Err(Error::internal(format!("`{sql}` failed: {detail}")))
            }
        }
    }

    async fn count(&mut self, table: &str) -> Result<u64> {
        let rows = self
            .query(
                format!("SELECT COUNT(*) FROM {}", quote(table)),
                Vec::new(),
                vec![StmtType::I64],
            )
            .await?;
        match rows.into_iter().next().map(record).as_deref() {
            Some([Value::I64(n)]) => Ok((*n).max(0) as u64),
            other => Err(Error::internal(format!(
                "`SELECT COUNT(*) FROM {table}` returned {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// The `SELECT` expression of a column. PostgreSQL gets casts so the driver reads one type.
fn select_expr(backend: SqlBackend, col: &Col) -> String {
    let q = quote(&col.name);
    match (backend, col.kind) {
        (SqlBackend::Postgres, Kind::Int) => format!("{q}::bigint"),
        (SqlBackend::Postgres, Kind::Float) => format!("{q}::float8"),
        (SqlBackend::Postgres, Kind::Uuid | Kind::Decimal) => format!("{q}::text"),
        _ => q,
    }
}

/// The type that the driver decodes the selected expression as.
fn read_type(backend: SqlBackend, kind: Kind) -> StmtType {
    match (backend, kind) {
        (SqlBackend::Sqlite, Kind::Bool) | (_, Kind::Int) => StmtType::I64,
        (SqlBackend::Postgres, Kind::Bool) => StmtType::Bool,
        (_, Kind::Float) => StmtType::F64,
        (_, Kind::Text | Kind::Decimal) => StmtType::String,
        (_, Kind::Bytes) => StmtType::Bytes,
        (SqlBackend::Sqlite, Kind::Uuid) => StmtType::Bytes,
        (SqlBackend::Postgres, Kind::Uuid) => StmtType::String,
    }
}

fn decode(table: &str, col: &Col, value: Value) -> Result<Cell> {
    let bad = |value: &Value| {
        Error::internal(format!(
            "`{table}.{}` holds {value:?}, which is not a {:?} value",
            col.name, col.kind
        ))
    };
    Ok(match (col.kind, value) {
        (_, Value::Null) => Cell::Null,
        (Kind::Bool, Value::Bool(b)) => Cell::Bool(b),
        (Kind::Bool, Value::I64(n)) => Cell::Bool(n != 0),
        (Kind::Int, Value::I64(n)) => Cell::Int(n),
        (Kind::Float, Value::F64(n)) => Cell::Float(n),
        (Kind::Text | Kind::Decimal, Value::String(s)) => Cell::Text(s),
        (Kind::Bytes, Value::Bytes(b)) => Cell::Bytes(b),
        (Kind::Uuid, Value::Uuid(u)) => Cell::Uuid(u),
        (Kind::Uuid, Value::Bytes(b)) => {
            Cell::Uuid(Uuid::from_slice(&b).map_err(|_| bad(&Value::Bytes(b.clone())))?)
        }
        (Kind::Uuid, Value::String(s)) => {
            Cell::Uuid(s.parse().map_err(|_| bad(&Value::String(s.clone())))?)
        }
        (_, other) => return Err(bad(&other)),
    })
}

fn encode(backend: SqlBackend, kind: Kind, cell: &Cell) -> Bind {
    (encode_value(backend, cell), storage_type(backend, kind))
}

/// The storage type of a column of `kind`, for a typed `NULL`.
fn storage_type(backend: SqlBackend, kind: Kind) -> db::Type {
    match (backend, kind) {
        (_, Kind::Bool) => db::Type::Boolean,
        (_, Kind::Int) => db::Type::Integer(8),
        (_, Kind::Float) => db::Type::Float(8),
        (_, Kind::Text | Kind::Decimal) => db::Type::Text,
        (_, Kind::Bytes) => db::Type::Blob,
        (SqlBackend::Sqlite, Kind::Uuid) => db::Type::Blob,
        (SqlBackend::Postgres, Kind::Uuid) => db::Type::Uuid,
    }
}

fn encode_value(backend: SqlBackend, cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Bool(b) => Value::Bool(*b),
        Cell::Int(n) => Value::I64(*n),
        Cell::Float(n) => Value::F64(*n),
        Cell::Text(s) => Value::String(s.clone()),
        Cell::Bytes(b) => Value::Bytes(b.clone()),
        Cell::Uuid(u) => match backend {
            // toasty-driver-sqlite cannot bind a `Value::Uuid`.
            SqlBackend::Sqlite => Value::Bytes(u.as_bytes().to_vec()),
            SqlBackend::Postgres => Value::Uuid(*u),
        },
    }
}

/// The placeholder `n` (1-based) for a value of `kind`. PostgreSQL needs the cast: it types the
/// parameter, and a `NULL` has no other type.
fn placeholder(backend: SqlBackend, kind: Kind, n: usize) -> String {
    match backend {
        SqlBackend::Sqlite => format!("?{n}"),
        SqlBackend::Postgres => {
            let cast = match kind {
                Kind::Bool => "boolean",
                Kind::Int => "bigint",
                Kind::Float => "float8",
                Kind::Text => "text",
                Kind::Bytes => "bytea",
                Kind::Uuid => "uuid",
                Kind::Decimal => "text::numeric",
            };
            format!("${n}::{cast}")
        }
    }
}

// ---------------------------------------------------------------------------
// Ordering
// ---------------------------------------------------------------------------

/// The tables in an order where a parent comes before its children. `cyclic` holds the tables
/// that no order can place: a cycle, or a key to the table itself.
fn order_tables(target: &Repo, names: &BTreeSet<String>) -> (Vec<String>, BTreeSet<String>) {
    let mut parents: BTreeMap<String, BTreeSet<String>> =
        names.iter().map(|n| (n.clone(), BTreeSet::new())).collect();
    let mut cyclic = BTreeSet::new();
    for key in crate::foreign_keys::declared(target.db()) {
        if !names.contains(&key.table) || !names.contains(&key.parent) {
            continue;
        }
        if key.table == key.parent {
            cyclic.insert(key.table.clone());
            continue;
        }
        parents
            .entry(key.table.clone())
            .or_default()
            .insert(key.parent.clone());
    }
    let mut ordered = Vec::new();
    let mut placed = BTreeSet::new();
    loop {
        let ready: Vec<String> = parents
            .iter()
            .filter(|(n, ps)| !placed.contains(*n) && ps.iter().all(|p| placed.contains(p)))
            .map(|(n, _)| n.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for n in ready {
            placed.insert(n.clone());
            ordered.push(n);
        }
    }
    for n in names {
        if !placed.contains(n) {
            cyclic.insert(n.clone());
            ordered.push(n.clone());
        }
    }
    (ordered, cyclic)
}

// ---------------------------------------------------------------------------
// The copy
// ---------------------------------------------------------------------------

/// Copy every table of `source` into `target`. See the [module guide](self).
///
/// Both repos must register the same models and have their schema already (`sync_schema` or
/// `rush db migrate`). The call refuses a target that has rows, unless
/// [`CopyOptions::truncate`] is on. The copy is one transaction on the target: it commits
/// whole or not at all.
pub async fn copy_database(
    source: &Repo,
    target: &Repo,
    options: CopyOptions,
) -> Result<CopyReport> {
    let sb = source
        .sql_backend()
        .map_err(|s| crate::migrations::refuse(format!("`rush db copy` does not support `{s}`")))?;
    let tb = target
        .sql_backend()
        .map_err(|s| crate::migrations::refuse(format!("`rush db copy` does not support `{s}`")))?;
    source.check_schema().await.map_err(|e| {
        crate::migrations::refuse(format!(
            "the source database does not match the models: {}",
            e.cli_line()
        ))
    })?;
    target.check_schema().await.map_err(|e| {
        crate::migrations::refuse(format!(
            "the target database does not match the models: {}",
            e.cli_line()
        ))
    })?;

    let src_plans = model_plans(source)?;
    let dst_plans = model_plans(target)?;
    check_same_models(&src_plans, &dst_plans)?;

    let skip: BTreeSet<&str> = options.skip.iter().map(String::as_str).collect();
    for name in &options.skip {
        if !src_plans.contains_key(name)
            && !DEFAULT_EXTRA_TABLES.contains(&name.as_str())
            && !options.tables.contains(name)
        {
            return Err(crate::migrations::refuse(format!(
                "`skip_table(\"{name}\")` names no table that the copy would take"
            )));
        }
    }

    // The tables that no model declares: the defaults when the source has them, and the named.
    let mut plans: BTreeMap<String, Plan> = src_plans
        .into_iter()
        .filter(|(n, _)| !skip.contains(n.as_str()))
        .collect();
    let model_names: BTreeSet<String> = plans.keys().cloned().collect();
    let mut extras: Vec<String> = Vec::new();
    for (name, named) in DEFAULT_EXTRA_TABLES
        .iter()
        .map(|n| (n.to_string(), false))
        .chain(options.tables.iter().map(|n| (n.clone(), true)))
    {
        if skip.contains(name.as_str()) || extras.contains(&name) || model_names.contains(&name) {
            continue;
        }
        let Some(from) = live_plan(source, sb, &name).await? else {
            if named {
                return Err(crate::migrations::refuse(format!(
                    "the source database has no table `{name}`"
                )));
            }
            continue;
        };
        let Some(to) = live_plan(target, tb, &name).await? else {
            return Err(crate::migrations::refuse(format!(
                "the target database has no table `{name}`. If the app uses migrations, run \
                 `rush db migrate` on the target: a baseline of this version holds the table \
                 (an older baseline needs `rush db diff` first). Otherwise boot the target app \
                 once so that it creates the table. To leave the table out, use `--skip {name}`"
            )));
        };
        if !from.same_shape(&to) {
            return Err(crate::migrations::refuse(format!(
                "the table `{name}` has other columns in the source than in the target"
            )));
        }
        plans.insert(name.clone(), from);
        extras.push(name);
    }

    // A table in `cyclic` references itself or is in a cycle. Its rows go in key order. That
    // works on PostgreSQL when each row references an older one (a tree whose parents were
    // made first) or a row of its own window; otherwise the key breaks, and the copy rolls back
    // with a hint.
    let (mut order, cyclic) = order_tables(target, &model_names);
    order.extend(extras.iter().cloned());

    let not_copied = {
        let live = source.live_catalog().await?;
        live.tables
            .iter()
            .filter(|t| !plans.contains_key(*t) && !t.starts_with("sqlite_"))
            .cloned()
            .collect::<Vec<_>>()
    };

    let mut src = Link::new(source.connection().await?);
    let mut dst = Link::new(target.connection().await?);
    // Asked of the two connections, not of the URLs: `sqlite:app.db` and `sqlite:./app.db`, or
    // `localhost` and `127.0.0.1`, name one database. The message prints no URL (a password).
    if same_database(&mut src, &mut dst, sb, tb).await? {
        return Err(crate::migrations::refuse(
            "the source and the target are the same database. Check `--from` and `--to`",
        ));
    }

    let fk_off = tb == SqlBackend::Sqlite;
    let outcome = run(
        &mut src, &mut dst, sb, tb, &plans, &order, &cyclic, fk_off, &options,
    )
    .await;
    // Close both transactions and restore the pragma, whatever happened.
    let _ = src.statement("ROLLBACK".to_string(), Vec::new()).await;
    if outcome.is_err() {
        let _ = dst.statement("ROLLBACK".to_string(), Vec::new()).await;
    }
    if fk_off {
        let _ = dst
            .statement("PRAGMA foreign_keys = ON".to_string(), Vec::new())
            .await;
    }
    let (tables, counters, emptied) = outcome?;
    Ok(CopyReport {
        tables,
        counters,
        not_copied,
        emptied,
    })
}

/// Whether the two connections reach one database. SQLite: the same file (after symbolic
/// links). PostgreSQL: an advisory lock that the target holds is not free for the source. An
/// advisory lock belongs to one database of the server, so two databases on one server differ.
async fn same_database(
    src: &mut Link,
    dst: &mut Link,
    sb: SqlBackend,
    tb: SqlBackend,
) -> Result<bool> {
    if sb != tb {
        return Ok(false);
    }
    match sb {
        SqlBackend::Sqlite => {
            let (a, b) = (sqlite_main_file(src).await?, sqlite_main_file(dst).await?);
            Ok(matches!((a, b), (Some(a), Some(b)) if a == b))
        }
        SqlBackend::Postgres => {
            let key = Uuid::new_v4().as_u64_pair().0 as i64;
            let lock = || {
                (
                    "SELECT pg_try_advisory_lock($1::bigint)".to_string(),
                    vec![(Value::I64(key), db::Type::Integer(8))],
                )
            };
            let unlock = || {
                (
                    "SELECT pg_advisory_unlock($1::bigint)".to_string(),
                    vec![(Value::I64(key), db::Type::Integer(8))],
                )
            };
            let (sql, binds) = lock();
            let held = first_bool(dst.query(sql, binds, vec![StmtType::Bool]).await?);
            if !held {
                // Another session holds this random key: no answer, so no refusal.
                return Ok(false);
            }
            let (sql, binds) = lock();
            let free_for_source = first_bool(src.query(sql, binds, vec![StmtType::Bool]).await?);
            let (sql, binds) = unlock();
            dst.query(sql, binds, vec![StmtType::Bool]).await?;
            if free_for_source {
                let (sql, binds) = unlock();
                src.query(sql, binds, vec![StmtType::Bool]).await?;
            }
            Ok(!free_for_source)
        }
    }
}

fn first_bool(rows: Vec<Value>) -> bool {
    matches!(
        rows.into_iter().next().map(record).as_deref(),
        Some([Value::Bool(true)])
    )
}

/// The file of the `main` database of a SQLite connection. `None` in memory.
async fn sqlite_main_file(link: &mut Link) -> Result<Option<std::path::PathBuf>> {
    let rows = link
        .query(
            "SELECT file FROM pragma_database_list WHERE name = 'main'".to_string(),
            Vec::new(),
            vec![StmtType::String],
        )
        .await?;
    let file = match rows.into_iter().next().map(record).as_deref() {
        Some([Value::String(f)]) if !f.is_empty() => std::path::PathBuf::from(f),
        _ => return Ok(None),
    };
    Ok(Some(std::fs::canonicalize(&file).unwrap_or(file)))
}

fn check_same_models(
    source: &BTreeMap<String, Plan>,
    target: &BTreeMap<String, Plan>,
) -> Result<()> {
    let src: BTreeSet<&String> = source.keys().collect();
    let dst: BTreeSet<&String> = target.keys().collect();
    if src != dst {
        let only = |a: &BTreeSet<&String>, b: &BTreeSet<&String>| {
            a.difference(b)
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(crate::migrations::refuse(format!(
            "the two repos register different models (only in the source: [{}]; only in the \
             target: [{}]). Build both with the same `register_all()`",
            only(&src, &dst),
            only(&dst, &src)
        )));
    }
    for (name, plan) in source {
        if !plan.same_shape(&target[name]) {
            return Err(crate::migrations::refuse(format!(
                "the table `{name}` has other columns or column kinds in the two repos"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run(
    src: &mut Link,
    dst: &mut Link,
    sb: SqlBackend,
    tb: SqlBackend,
    plans: &BTreeMap<String, Plan>,
    order: &[String],
    cyclic: &BTreeSet<String>,
    fk_off: bool,
    options: &CopyOptions,
) -> Result<(Vec<TableCopy>, Vec<CounterFix>, Vec<TableCopy>)> {
    // The source: one read transaction for the whole copy, so every table is one snapshot.
    let begin = match sb {
        SqlBackend::Sqlite => "BEGIN",
        SqlBackend::Postgres => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
    };
    src.statement(begin.to_string(), Vec::new()).await?;
    let mut expected = BTreeMap::new();
    for name in order {
        expected.insert(name.clone(), src.count(name).await?);
    }

    // The target: the keys off (SQLite, outside a transaction), then one transaction.
    if fk_off {
        dst.statement("PRAGMA foreign_keys = OFF".to_string(), Vec::new())
            .await?;
    }
    dst.statement("BEGIN".to_string(), Vec::new()).await?;

    let mut filled = Vec::new();
    for name in order {
        let n = dst.count(name).await?;
        if n > 0 {
            filled.push(TableCopy {
                table: name.clone(),
                rows: n,
            });
        }
    }
    if !filled.is_empty() {
        let list = filled
            .iter()
            .map(|t| format!("{} ({} rows)", t.table, t.rows))
            .collect::<Vec<_>>()
            .join(", ");
        if !options.truncate {
            return Err(crate::migrations::refuse(format!(
                "the target database already has rows: {list}. Copy into an empty database, or \
                 empty these tables first with `--truncate`"
            )));
        }
        // `--from` and `--to` swapped: the empty new database would wipe the full one.
        if expected.values().all(|n| *n == 0) {
            return Err(crate::migrations::refuse(format!(
                "the source database has no rows, and `--truncate` would empty the target: \
                 {list}. Check that `--from` names the database with the data. Nothing was \
                 changed"
            )));
        }
        for name in order.iter().rev() {
            dst.statement(format!("DELETE FROM {}", quote(name)), Vec::new())
                .await?;
        }
    }

    let mut done = Vec::new();
    for name in order {
        let plan = &plans[name];
        let copied = copy_table(src, dst, sb, tb, plan, options.batch_rows)
            .await
            .map_err(|e| {
                if cyclic.contains(name) && !fk_off {
                    crate::migrations::refuse(format!(
                        "{e}. The table `{name}` references itself or is in a cycle of tables. \
                         PostgreSQL checks a foreign key at the end of each `INSERT`, and the \
                         rows go in key order, one window at a time: a row cannot reference a \
                         row of a later window. Use a larger `--batch`, copy into SQLite, or \
                         drop the key for the copy. Nothing was committed"
                    ))
                } else {
                    e
                }
            })?;
        let in_target = dst.count(name).await?;
        let in_source = expected[name];
        if copied != in_source || in_target != in_source {
            return Err(crate::migrations::refuse(format!(
                "the row count of `{name}` differs: the source snapshot has {in_source}, the \
                 copy read {copied}, the target has {in_target}. Nothing was committed"
            )));
        }
        let line = TableCopy {
            table: name.clone(),
            rows: in_target,
        };
        if let Some(progress) = &options.progress {
            progress(&line);
        }
        done.push(line);
    }

    let counters = if tb == SqlBackend::Postgres {
        fix_counters(dst, order, plans).await?
    } else {
        Vec::new()
    };

    if fk_off {
        let broken = dst
            .query(
                "SELECT \"table\" || ' -> ' || \"parent\" FROM pragma_foreign_key_check LIMIT 5"
                    .to_string(),
                Vec::new(),
                vec![StmtType::String],
            )
            .await?;
        if !broken.is_empty() {
            let found: Vec<String> = broken
                .into_iter()
                .filter_map(|r| match record(r).into_iter().next() {
                    Some(Value::String(s)) => Some(s),
                    _ => None,
                })
                .collect();
            return Err(crate::migrations::refuse(format!(
                "the copied rows break a foreign key (child -> parent): {}. Nothing was committed",
                found.join("; ")
            )));
        }
    }
    dst.statement("COMMIT".to_string(), Vec::new()).await?;
    Ok((done, counters, filled))
}

/// Copy the rows of one table, in windows. Returns the number of rows read.
async fn copy_table(
    src: &mut Link,
    dst: &mut Link,
    sb: SqlBackend,
    tb: SqlBackend,
    plan: &Plan,
    batch: usize,
) -> Result<u64> {
    let select_list = plan
        .cols
        .iter()
        .map(|c| select_expr(sb, c))
        .collect::<Vec<_>>()
        .join(", ");
    let types: Vec<StmtType> = plan.cols.iter().map(|c| read_type(sb, c.kind)).collect();
    let key_index = plan
        .key
        .as_ref()
        .and_then(|k| plan.cols.iter().position(|c| &c.name == k));
    let mut after: Option<Cell> = None;
    let mut offset: u64 = 0;
    let mut total: u64 = 0;
    loop {
        let (sql, binds) = match key_index {
            Some(i) => {
                let key = &plan.cols[i];
                let q = quote(&key.name);
                match &after {
                    Some(cell) => (
                        format!(
                            "SELECT {select_list} FROM {t} WHERE {q} > {ph} ORDER BY {q} LIMIT {batch}",
                            t = quote(&plan.name),
                            ph = placeholder(sb, key.kind, 1),
                        ),
                        vec![encode(sb, key.kind, cell)],
                    ),
                    None => (
                        format!(
                            "SELECT {select_list} FROM {t} ORDER BY {q} LIMIT {batch}",
                            t = quote(&plan.name)
                        ),
                        Vec::new(),
                    ),
                }
            }
            None => {
                let positions = (1..=plan.cols.len())
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    format!(
                        "SELECT {select_list} FROM {t} ORDER BY {positions} LIMIT {batch} OFFSET {offset}",
                        t = quote(&plan.name)
                    ),
                    Vec::new(),
                )
            }
        };
        let rows = src.query(sql, binds, types.clone()).await?;
        if rows.is_empty() {
            break;
        }
        let mut cells: Vec<Vec<Cell>> = Vec::with_capacity(rows.len());
        for row in rows {
            let values = record(row);
            if values.len() != plan.cols.len() {
                return Err(Error::internal(format!(
                    "`{}` returned {} columns, expected {}",
                    plan.name,
                    values.len(),
                    plan.cols.len()
                )));
            }
            let mut out = Vec::with_capacity(values.len());
            for (col, value) in plan.cols.iter().zip(values) {
                out.push(decode(&plan.name, col, value)?);
            }
            cells.push(out);
        }
        let read = cells.len();
        if let Some(i) = key_index {
            after = cells.last().map(|r| r[i].clone());
        }
        offset += read as u64;
        total += read as u64;
        insert_rows(dst, tb, plan, &cells).await?;
        if read < batch {
            break;
        }
    }
    Ok(total)
}

async fn insert_rows(
    dst: &mut Link,
    tb: SqlBackend,
    plan: &Plan,
    rows: &[Vec<Cell>],
) -> Result<()> {
    let width = plan.cols.len().max(1);
    let per_statement = (MAX_BINDS / width).max(1);
    let names = plan
        .cols
        .iter()
        .map(|c| quote(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    for chunk in rows.chunks(per_statement) {
        let mut binds = Vec::with_capacity(chunk.len() * width);
        let mut groups = Vec::with_capacity(chunk.len());
        for row in chunk {
            let mut marks = Vec::with_capacity(width);
            for (col, cell) in plan.cols.iter().zip(row) {
                binds.push(encode(tb, col.kind, cell));
                marks.push(placeholder(tb, col.kind, binds.len()));
            }
            groups.push(format!("({})", marks.join(", ")));
        }
        let sql = format!(
            "INSERT INTO {} ({names}) VALUES {}",
            quote(&plan.name),
            groups.join(", ")
        );
        dst.statement(sql, binds).await?;
    }
    Ok(())
}

/// PostgreSQL only: move each sequence or identity of an integer column to the largest copied
/// value, so the next `INSERT` does not take a key that the copy already holds.
async fn fix_counters(
    dst: &mut Link,
    order: &[String],
    plans: &BTreeMap<String, Plan>,
) -> Result<Vec<CounterFix>> {
    let mut fixed = Vec::new();
    for name in order {
        for col in plans[name].cols.iter().filter(|c| c.kind == Kind::Int) {
            let rows = dst
                .query(
                    "SELECT pg_get_serial_sequence($1::text, $2::text)".to_string(),
                    vec![text(quote(name)), text(col.name.clone())],
                    vec![StmtType::String],
                )
                .await?;
            let Some(Value::String(sequence)) = rows
                .into_iter()
                .next()
                .and_then(|r| record(r).into_iter().next())
            else {
                continue;
            };
            let max = dst
                .query(
                    format!(
                        "SELECT MAX({})::bigint FROM {}",
                        quote(&col.name),
                        quote(name)
                    ),
                    Vec::new(),
                    vec![StmtType::I64],
                )
                .await?
                .into_iter()
                .next()
                .and_then(|r| record(r).into_iter().next());
            let max = match max {
                Some(Value::I64(n)) => Some(n),
                _ => None,
            };
            // With no rows, the next value is 1: `setval(seq, 1, false)`.
            dst.query(
                "SELECT setval($1::text::regclass, $2::bigint, $3::boolean)".to_string(),
                vec![
                    text(sequence),
                    (Value::I64(max.unwrap_or(1)), db::Type::Integer(8)),
                    (Value::Bool(max.is_some()), db::Type::Boolean),
                ],
                vec![StmtType::I64],
            )
            .await?;
            if let Some(value) = max {
                fixed.push(CounterFix {
                    table: name.clone(),
                    column: col.name.clone(),
                    value,
                });
            }
        }
    }
    Ok(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_follow_the_backend() {
        assert_eq!(placeholder(SqlBackend::Sqlite, Kind::Uuid, 3), "?3");
        assert_eq!(placeholder(SqlBackend::Postgres, Kind::Uuid, 3), "$3::uuid");
        assert_eq!(
            placeholder(SqlBackend::Postgres, Kind::Decimal, 1),
            "$1::text::numeric"
        );
    }

    #[test]
    fn a_uuid_encodes_for_each_backend() {
        let u = Uuid::from_u128(9);
        let cell = Cell::Uuid(u);
        assert_eq!(
            encode_value(SqlBackend::Sqlite, &cell),
            Value::Bytes(u.as_bytes().to_vec())
        );
        assert_eq!(encode_value(SqlBackend::Postgres, &cell), Value::Uuid(u));
    }

    #[test]
    fn a_uuid_decodes_from_bytes_or_text() {
        let u = Uuid::from_u128(9);
        let col = Col {
            name: "id".into(),
            kind: Kind::Uuid,
        };
        let from_bytes = decode("t", &col, Value::Bytes(u.as_bytes().to_vec())).unwrap();
        let from_text = decode("t", &col, Value::String(u.to_string())).unwrap();
        assert_eq!(from_bytes, Cell::Uuid(u));
        assert_eq!(from_text, Cell::Uuid(u));
        assert!(decode("t", &col, Value::Bytes(vec![1, 2])).is_err());
    }

    #[test]
    fn live_types_map_to_kinds() {
        assert_eq!(kind_of_live("t", "c", "BIGINT").unwrap(), Kind::Int);
        assert_eq!(kind_of_live("t", "c", "text").unwrap(), Kind::Text);
        assert!(kind_of_live("t", "c", "interval").is_err());
    }
}
