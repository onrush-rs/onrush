//! Offline migrator: an existing SQLite app's `i64` record keys become uuid v7.
//!
//! onrush 0.18 to 0.23 refused `#[auto] i64` keys on SQLite at
//! [`RepoBuilder::connect`](crate::RepoBuilder::connect) (toasty#1200), so those apps moved to
//! uuid keys. Toasty 0.12 fixed the 4-byte storage and onrush 0.24 accepts the keys again. The
//! migrator stays for an app that wants uuid keys anyway. [`to_uuid`] moves the **data**: it reads the
//! app's old database file (opened read-only, never written), mints a uuid v7 for every row of
//! every model table, rewrites every reference through the mapping, verifies the result, and
//! only then puts the new file in place.
//!
//! It is a library function the app calls from its own binary (the CLI cannot see an app's
//! models):
//!
//! ```ignore
//! // `ignore`: needs the app's own `Repo`, models and an existing old database, so it cannot run
//! // as a doctest; `tests/migrate_ids.rs` runs the same calls.
//! let report = onrush::orm::migrate_ids::to_uuid(
//!     Repo::builder().register_all(),
//!     Path::new("app.db"),
//!     Path::new("app.uuid.db"),
//!     Options::new()
//!         .user_model::<User>()
//!         .reference::<Passkey, User>("user_id")
//!         .skip_table("schema_migrations")
//!         .copy_table("onrush_jobs"),
//! ).await?;
//! println!("{report}");
//! ```
//!
//! [`check`] runs the same preflight and plan and writes nothing.
//!
//! # What it does
//!
//! 1. **Preflight** (read only): the old file passes `integrity_check`; its schema matches the
//!    new models; every `INTEGER` column that becomes a uuid is declared (a `belongs_to`, an
//!    `#[rush(actor)]` owner, a [`reference`](Options::reference) or a
//!    [`rewrite`](Options::rewrite)); every non-model table is [copied](Options::copy_table)
//!    or [skipped](Options::skip_table); no reference is an orphan unless a policy says what to
//!    do with it.
//! 2. **Build**, in files next to `new_db`: a consistent snapshot of the old file
//!    (`VACUUM INTO`), the new schema, then one transaction that mints the ids into
//!    `onrush_id_map`, resolves orphans, runs the [rewrite hooks](Options::rewrite) and copies
//!    every table.
//! 3. **Verification** before the commit: row counts, every reference resolves, and a content
//!    check (each table mapped back to old ids, `EXCEPT` the old table, both ways, with only
//!    the declared changes applied). Values are compared as raw bytes (`COLLATE BINARY`) with
//!    their storage class (`typeof`), so a `NOCASE` column or a numeric affinity hides nothing.
//!    Copied tables are recounted and compared with the snapshot the same way, and in
//!    [`Destination::Prepared`] the prepared file's schema objects must be byte-identical, its
//!    other tables (the `schema_migrations` ledger among them) unchanged, and the migrator's own
//!    tables the only additions.
//! 4. The work file is put in place: [`Destination::Create`] gives it the old file's permissions
//!    and, on unix, its owner and group, then hard-links it to `new_db` (which fails if anything is
//!    there, so a file that appeared since the preflight is never overwritten); the snapshot and
//!    work files are `0600` until then, because the new file holds the same secrets as the old
//!    one. [`Destination::Prepared`] renames it over the prepared file, keeping that
//!    file's permissions and, on unix, its owner and group. Any failure deletes the work files;
//!    the old file was never written.
//!
//! # Triggers do not fire during the copy
//!
//! The copy is verbatim. The triggers of a prepared file are set aside before the copy and
//! re-created from their exact `sqlite_master` SQL after it; a copied table's indexes and
//! triggers are created after its rows are in. A table that a trigger maintains (an FTS index,
//! say) is therefore not copied: skip it with [`skip_table`](Options::skip_table) and rebuild it
//! after the migration. A virtual table (FTS5, R-Tree) and its shadow tables are refused by
//! `copy_table`, because their rows are not the table's content.
//!
//! A copied table keeps its row ids (an explicit `rowid` in the copy and in the content check),
//! so a table with no `INTEGER PRIMARY KEY` is not renumbered; a `WITHOUT ROWID` table has none
//! and is copied by its key.
//!
//! # The old file and its side files
//!
//! The old file is never written. A closed WAL-mode file with no `-wal` frames and no `-shm`
//! beside it is read `immutable=1`, so nothing appears next to it. Anything else (a `-shm`, or
//! a `-wal` with frames) is read through a normal read-only connection so the frames are seen.
//! A crashed app leaves a `-wal` with frames and no `-shm`: SQLite itself creates the `-shm`
//! there to read it; the main file and the `-wal` stay as they were. `VACUUM INTO` takes the
//! snapshot in a single read transaction.
//!
//! The new database keeps two tables beside the app's own: `onrush_id_map` (old integer id to
//! uuid, per table, with `UNIQUE (new_id)` for the reverse lookup) and `onrush_id_migration`
//! (a stamp: `migrated_at`, `source_sha256`, `onrush_version` and the app's own keys).
//!
//! # Ids
//!
//! Every id is a v7. Its timestamp is the row's time column ([`Options::time_column`], else the
//! `#[rush(created_at)]` column, else the previous row's), clamped to the run's start, and never
//! below the previous row's, with the per-millisecond counter breaking ties. So uuid order
//! equals old-id order and rows created after the cutover sort after every migrated row. A time
//! column holding epoch milliseconds is refused (its largest value is above `1e11`), and so is a
//! [`seed`](Options::seed) time in the future.
//!
//! Views of the old file are not carried over: each is refused until it is named with
//! [`skip_table`](Options::skip_table), so it is recreated deliberately after the move.
//!
//! PostgreSQL databases are not migrated by this module.
//!
//! After the move, the app answers old references from the new file at runtime: [`legacy_id`]
//! (an old integer id to the row's uuid, through `onrush_id_map`) and [`stamp`] (a value of
//! `onrush_id_migration`, such as `migrated_at`). Both answer `None` on a database that was never
//! migrated, so the same code runs in a fresh app; `Conn::legacy_id_for` and
//! `tokens::verify_any_or_legacy` build on `legacy_id`.
//!
//! `Options::__before_verify_sql` is `#[doc(hidden)]` and exists only so the verification tests can
//! corrupt a copy; it is not part of the API.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use toasty::schema::app::{FieldTy, Model as AppModel, ModelId};
use toasty::schema::mapping;
use toasty::stmt::Type as StmtType;

use onrush_core::uuid::{self, Uuid};
use onrush_core::{Error, Result};

use crate::repo::{Repo, RepoBuilder};
use crate::resource::RegisteredMeta;
use crate::value::Value;

mod legacy;
pub use legacy::{legacy_id, stamp};

/// The reserved keys of `onrush_id_migration`.
const RESERVED_STAMP_KEYS: [&str; 3] = ["migrated_at", "source_sha256", "onrush_version"];
/// `onrush_jobs` states that still hold work (onrush-jobs `schema.rs`).
const LIVE_JOB_STATES: &str = "'available', 'scheduled', 'retryable', 'running'";
/// Orphan ids listed per column in a refusal.
const ORPHAN_SAMPLE: usize = 20;
/// Offending rows named in a content-check refusal.
const DIFF_SAMPLE: usize = 5;
/// The largest epoch-seconds value a time column may hold (year 5138); above it the column
/// holds milliseconds.
const MAX_EPOCH_SECS: i64 = 100_000_000_000;
/// How far ahead of the clock a seed's `minted_at` may be.
const SEED_SLACK: Duration = Duration::from_secs(60);

// ───────────────────────────── options ─────────────────────────────

/// Who builds the destination schema (see [`Options::destination`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Destination {
    /// The migrator builds `new_db` with the model tables of `sync_schema()`, the schema a
    /// fresh app on `sync_schema` boots on. The tables of the extensions are not made: the
    /// next boot of the app makes them. `new_db` must not exist. The default.
    #[default]
    Create,
    /// The app built `new_db` with its own migrations (`db migrate`), so it carries their DDL
    /// (including `DEFAULT` clauses) and a `schema_migrations` ledger. The migrator only fills
    /// it: every model table must exist and be empty, with the registry's columns, and no
    /// `-wal` or `-shm` file may sit beside it. Its triggers do not fire during the copy (they are
    /// set aside and re-created afterwards); the run proves the file is otherwise unchanged.
    Prepared,
}

/// What to do with a reference whose parent row does not exist (see [`Options::on_orphan`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Orphans {
    /// Refuse the run, listing the column, the count and the first old ids. The default.
    #[default]
    Refuse,
    /// Set the column to `NULL`. The column must be nullable.
    SetNull,
    /// Drop the row (and, transitively, rows that referenced it under a policy that allows it).
    DropRow,
}

/// A row hook: returns one [`Value`] per declared column, in order. See [`Options::rewrite`].
pub type RewriteHook = Arc<dyn Fn(&OldRow, &IdMaps) -> Result<Vec<Value>> + Send + Sync>;

/// The choices of a run. Every choice is explicit; nothing is guessed.
///
/// A per-column option names the model and one of its columns (the database column name,
/// which is the field name). A column may be a [`reference`](Self::reference) or a
/// [`rewrite`](Self::rewrite) column, not both.
#[derive(Clone, Default)]
pub struct Options {
    destination: Destination,
    user_model: Option<ModelId>,
    references: Vec<(ModelId, String, ModelId)>,
    zero_is_null: Vec<(ModelId, String)>,
    on_orphan: Option<Orphans>,
    orphans: Vec<(ModelId, String, Orphans)>,
    time_columns: Vec<(ModelId, String)>,
    rewrites: Vec<(ModelId, Vec<String>, RewriteHook)>,
    drop_rows: Vec<ModelId>,
    copy_tables: Vec<String>,
    skip_tables: Vec<String>,
    copy_live_jobs: bool,
    seed: Option<([u8; 32], SystemTime)>,
    stamps: Vec<(String, String)>,
    before_verify: Vec<String>,
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("destination", &self.destination)
            .field("references", &self.references.len())
            .field("rewrites", &self.rewrites.len())
            .field("copy_tables", &self.copy_tables)
            .field("skip_tables", &self.skip_tables)
            .finish_non_exhaustive()
    }
}

impl Options {
    /// Options with every default: [`Destination::Create`], orphans refused, nothing copied.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pick who builds the destination schema. See [`Destination`].
    pub fn destination(mut self, destination: Destination) -> Self {
        self.destination = destination;
        self
    }

    /// The model `#[rush(actor)]` owner columns point at. Required when any model has an
    /// actor column that becomes a uuid.
    pub fn user_model<U: toasty::schema::Model>(mut self) -> Self {
        self.user_model = Some(U::id());
        self
    }

    /// Declare an id column that has no `belongs_to`: `column` of `M` holds `T`'s ids (the
    /// generated auth tables' `user_id`, API-token rows, a plain `FOREIGN_KEYS` list).
    /// Nullability comes from the new model (`Option<Uuid>`).
    pub fn reference<M: toasty::schema::Model, T: toasty::schema::Model>(
        mut self,
        column: &str,
    ) -> Self {
        self.references.push((M::id(), column.to_owned(), T::id()));
        self
    }

    /// `column` of `M` is a reference whose old value `0` means "none": it becomes `NULL` and
    /// is not an orphan. The new column must be nullable.
    pub fn zero_is_null<M: toasty::schema::Model>(mut self, column: &str) -> Self {
        self.zero_is_null.push((M::id(), column.to_owned()));
        self
    }

    /// The orphan policy of every reference not named by [`orphans`](Self::orphans).
    /// [`Orphans::Refuse`] unless set.
    pub fn on_orphan(mut self, policy: Orphans) -> Self {
        self.on_orphan = Some(policy);
        self
    }

    /// The orphan policy of one reference, so nulling one column's orphans never nulls
    /// another's silently. [`Orphans::SetNull`] is refused for a `NOT NULL` column.
    pub fn orphans<M: toasty::schema::Model>(mut self, column: &str, policy: Orphans) -> Self {
        self.orphans.push((M::id(), column.to_owned(), policy));
        self
    }

    /// Where `M`'s v7 timestamps come from: an integer column of epoch seconds. Without it the
    /// model's `#[rush(created_at)]` column is used; with neither, the table mints from the run's
    /// start in old-id order.
    pub fn time_column<M: toasty::schema::Model>(mut self, column: &str) -> Self {
        self.time_columns.push((M::id(), column.to_owned()));
        self
    }

    /// A row hook for `columns` of `M`: columns whose value embeds ids, or whose
    /// `INTEGER` to uuid target is not in this registry. The hook returns one
    /// [`Value`] per declared column, in order, each checked against its new column's type. An
    /// `Err` aborts the run, naming the table, the old id and the message.
    ///
    /// Hooks run inside the run, before verification, with the complete map of this run. Their
    /// columns are left out of the content check.
    pub fn rewrite<M: toasty::schema::Model>(
        mut self,
        columns: &[&str],
        hook: impl Fn(&OldRow, &IdMaps) -> Result<Vec<Value>> + Send + Sync + 'static,
    ) -> Self {
        self.rewrites.push((
            M::id(),
            columns.iter().map(|c| (*c).to_owned()).collect(),
            Arc::new(hook),
        ));
        self
    }

    /// `M`'s rows are not copied (rate-limit buckets, grants). The new table is created empty and
    /// no ids are minted for it. A reference *into* it is refused.
    pub fn drop_rows<M: toasty::schema::Model>(mut self) -> Self {
        self.drop_rows.push(M::id());
        self
    }

    /// Copy the non-model table `name` as it is (its DDL from the old `sqlite_master`, its rows
    /// verbatim; its indexes and triggers are created after the rows, so no trigger fires).
    /// Typically `onrush_jobs`. Row ids are kept. A virtual table (FTS5, R-Tree) or one of its
    /// shadow tables is refused: [`skip_table`](Self::skip_table) them and rebuild the index
    /// after the move.
    pub fn copy_table(mut self, name: &str) -> Self {
        self.copy_tables.push(name.to_owned());
        self
    }

    /// Do not copy the non-model table or view `name` (`schema_migrations`, replication side
    /// tables such as Litestream's `_litestream_seq` and `_litestream_lock`). A view of the old
    /// file is refused until it is named here: recreate it after the move. A name the old file
    /// lacks is not an error (the [`Report`] lists it as skipped, absent), so a rehearsal on a copy
    /// without the replication tables uses the same options as the real run.
    pub fn skip_table(mut self, name: &str) -> Self {
        self.skip_tables.push(name.to_owned());
        self
    }

    /// Allow copying `onrush_jobs` rows in a live state whose `args` are not `null` or `{}`.
    /// Their arguments may hold old integer ids, and a job whose args no longer deserialize fails
    /// permanently.
    pub fn copy_live_jobs(mut self) -> Self {
        self.copy_live_jobs = true;
        self
    }

    /// Deterministic minting for rehearsals: the random part of each id is
    /// `HMAC-SHA256(key, table || old_id)`, and `minted_at` replaces the clock: it caps the ids'
    /// timestamps, and it is the stamp's `migrated_at` (the seed's time, not the wall clock's).
    /// A `minted_at` later than now (plus 60 seconds of slack) is refused, because rows created
    /// after the cutover must sort after every migrated row. Keep the key secret, like
    /// `secret_key_base`.
    pub fn seed(mut self, key: [u8; 32], minted_at: SystemTime) -> Self {
        self.seed = Some((key, minted_at));
        self
    }

    /// An app row in `onrush_id_migration` (for example the app's tool version). The keys
    /// `migrated_at`, `source_sha256` and `onrush_version` are reserved.
    pub fn stamp(mut self, key: &str, value: &str) -> Self {
        self.stamps.push((key.to_owned(), value.to_owned()));
        self
    }

    /// Test seam: run raw SQL on the work file after the copy and before verification, to inject
    /// a corrupted copy and prove the verification refuses it. Not part of the API.
    #[doc(hidden)]
    pub fn __before_verify_sql(mut self, sql: impl Into<String>) -> Self {
        self.before_verify.push(sql.into());
        self
    }
}

// ───────────────────────── hook vocabulary ─────────────────────────

/// One stored value of an old row, with its SQLite storage class.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    /// `NULL`.
    Null,
    /// `INTEGER`.
    Int(i64),
    /// `REAL`.
    Real(f64),
    /// `TEXT`.
    Text(String),
    /// `BLOB`.
    Blob(Vec<u8>),
}

/// An old row, as a [`rewrite`](Options::rewrite) hook sees it.
#[derive(Debug, Clone)]
pub struct OldRow {
    table: String,
    old_id: i64,
    new_id: Uuid,
    cells: HashMap<String, Cell>,
}

impl OldRow {
    /// The table this row is in.
    pub fn table(&self) -> &str {
        &self.table
    }

    /// The row's old integer id.
    pub fn old_id(&self) -> i64 {
        self.old_id
    }

    /// The uuid minted for this row.
    pub fn new_id(&self) -> Uuid {
        self.new_id
    }

    /// Any old column's stored value; `None` when the old table has no such column.
    pub fn cell(&self, column: &str) -> Option<&Cell> {
        self.cells.get(column)
    }

    /// An old `INTEGER` column. `Ok(None)` for `NULL`; an error for a missing column or any
    /// other storage class.
    pub fn int(&self, column: &str) -> Result<Option<i64>> {
        match self.cell(column) {
            Some(Cell::Int(n)) => Ok(Some(*n)),
            Some(Cell::Null) => Ok(None),
            Some(other) => Err(Error::internal(format!(
                "`{}.{column}` holds {other:?}, not an integer",
                self.table
            ))),
            None => Err(Error::internal(format!(
                "`{}` has no old column `{column}`",
                self.table
            ))),
        }
    }

    /// An old `TEXT` column. `Ok(None)` for `NULL`; an error for a missing column or any other
    /// storage class.
    pub fn text(&self, column: &str) -> Result<Option<String>> {
        match self.cell(column) {
            Some(Cell::Text(s)) => Ok(Some(s.clone())),
            Some(Cell::Null) => Ok(None),
            Some(other) => Err(Error::internal(format!(
                "`{}.{column}` holds {other:?}, not text",
                self.table
            ))),
            None => Err(Error::internal(format!(
                "`{}` has no old column `{column}`",
                self.table
            ))),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct MapData(HashMap<String, HashMap<i64, Uuid>>);

impl MapData {
    fn new_id(&self, table: &str, old: i64) -> Option<Uuid> {
        self.0.get(table).and_then(|t| t.get(&old)).copied()
    }
}

/// This run's id map, complete before any hook runs. Another database's map comes in through
/// the hook's closure, with [`IdMap::open`].
#[derive(Debug, Clone, Default)]
pub struct IdMaps(MapData);

impl IdMaps {
    /// The uuid minted for `table`'s row `old`, if that row was migrated.
    pub fn new_id(&self, table: &str, old: i64) -> Option<Uuid> {
        self.0.new_id(table, old)
    }
}

/// A read-only handle on another migrated file's `onrush_id_map`, loaded into memory (one
/// entry per migrated row). Usable from a hook, and outside a run, for an operator tool that
/// translates old ids.
#[derive(Debug, Clone)]
pub struct IdMap(MapData);

impl IdMap {
    /// Open `path` read-only and load its map. Refuses a file without `onrush_id_map`.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = open_readonly(path)?;
        if !table_exists(&conn, "main", "onrush_id_map")? {
            return Err(Error::internal(format!(
                "`{}` has no `onrush_id_map`: it was not migrated by `migrate_ids::to_uuid`",
                path.display()
            )));
        }
        Ok(Self(load_map(&conn, "main")?))
    }

    /// The uuid minted for `table`'s row `old`, if that row was migrated.
    pub fn new_id(&self, table: &str, old: i64) -> Option<Uuid> {
        self.0.new_id(table, old)
    }

    /// The number of mapped rows over all tables.
    pub fn len(&self) -> usize {
        self.0.0.values().map(HashMap::len).sum()
    }

    /// `true` when the map holds no rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn load_map(conn: &Connection, schema: &str) -> Result<MapData> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT table_name, old_id, new_id FROM {schema}.onrush_id_map"
        ))
        .map_err(db("read onrush_id_map"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })
        .map_err(db("read onrush_id_map"))?;
    let mut map = MapData::default();
    for row in rows {
        let (table, old, bytes) = row.map_err(db("read onrush_id_map"))?;
        let id = Uuid::from_slice(&bytes).map_err(|_| {
            Error::internal(format!(
                "onrush_id_map holds a new_id of {} bytes for `{table}` {old}",
                bytes.len()
            ))
        })?;
        map.0.entry(table).or_default().insert(old, id);
    }
    Ok(map)
}

// ───────────────────────────── report ─────────────────────────────

/// What a run did (or, for [`check`], would do). Its `Display` is a summary for the app's logs.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Report {
    /// Which destination mode ran.
    pub destination: Destination,
    /// `true` for [`check`]: nothing was written.
    pub dry_run: bool,
    /// Per model table, in table-name order.
    pub tables: Vec<TableReport>,
    /// Per reference column, in table, column order.
    pub references: Vec<ReferenceReport>,
    /// Rows whose column was set to `NULL` under [`Orphans::SetNull`].
    pub orphans_nulled: Vec<OrphanEntry>,
    /// Rows dropped under [`Orphans::DropRow`] (a cascade names the column that dropped it).
    pub orphans_dropped: Vec<OrphanEntry>,
    /// Model tables whose rows were not copied ([`Options::drop_rows`]).
    pub dropped_tables: Vec<String>,
    /// Model tables the old database lacked, created empty.
    pub created_tables: Vec<String>,
    /// Non-model tables copied as they were, with their row counts.
    pub copied_tables: Vec<(String, u64)>,
    /// Non-model tables and views skipped.
    pub skipped_tables: Vec<String>,
    /// Names given to [`Options::skip_table`] that the old database lacks (nothing to skip).
    pub skipped_absent: Vec<String>,
    /// Live `onrush_jobs` rows that carry arguments (copied only with `copy_live_jobs`).
    pub live_jobs: u64,
    /// The stamp rows written to `onrush_id_migration`.
    pub stamp: Vec<(String, String)>,
    /// The checks that passed before the commit.
    pub verification: Vec<String>,
    /// Wall-clock time of the run.
    pub elapsed: Duration,
}

/// One model table in a [`Report`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct TableReport {
    /// The table name.
    pub name: String,
    /// Rows in the old table.
    pub rows: u64,
    /// Ids minted (rows that survived orphan handling; 0 for a dropped table).
    pub minted: u64,
    /// Rows the table's [`rewrite`](Options::rewrite) hook changed, when it has one.
    pub hook_changed: Option<u64>,
}

/// One reference column in a [`Report`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ReferenceReport {
    /// The table holding the column.
    pub table: String,
    /// The column.
    pub column: String,
    /// The parent table.
    pub target: String,
    /// The orphan policy in force.
    pub policy: Orphans,
    /// Old values that were the `0` sentinel (always 0 without `zero_is_null`).
    pub zeros: u64,
    /// Old values with no parent row (before the policy).
    pub orphans: u64,
    /// Non-NULL references written (0 for [`check`]).
    pub rewritten: u64,
}

/// A row named in a [`Report`]'s orphan lists.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OrphanEntry {
    /// The table.
    pub table: String,
    /// The column whose policy applied.
    pub column: String,
    /// The row's old id.
    pub old_id: i64,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "migrate_ids ({:?}{}): {} model tables in {:.2?}",
            self.destination,
            if self.dry_run { ", dry run" } else { "" },
            self.tables.len(),
            self.elapsed
        )?;
        for t in &self.tables {
            write!(f, "  {}: {} rows, {} ids minted", t.name, t.rows, t.minted)?;
            if let Some(n) = t.hook_changed {
                write!(f, ", hook changed {n}")?;
            }
            writeln!(f)?;
        }
        for r in &self.references {
            writeln!(
                f,
                "  {}.{} -> {}: {} rewritten, {} zero, {} orphan ({:?})",
                r.table, r.column, r.target, r.rewritten, r.zeros, r.orphans, r.policy
            )?;
        }
        if !self.orphans_nulled.is_empty() {
            writeln!(f, "  orphans set to NULL: {}", self.orphans_nulled.len())?;
        }
        if !self.orphans_dropped.is_empty() {
            writeln!(
                f,
                "  rows dropped as orphans: {}",
                self.orphans_dropped.len()
            )?;
        }
        if !self.dropped_tables.is_empty() {
            writeln!(f, "  rows not copied: {}", self.dropped_tables.join(", "))?;
        }
        if !self.created_tables.is_empty() {
            writeln!(f, "  created empty: {}", self.created_tables.join(", "))?;
        }
        for (t, n) in &self.copied_tables {
            writeln!(f, "  copied table {t}: {n} rows")?;
        }
        if !self.skipped_tables.is_empty() {
            writeln!(f, "  skipped tables: {}", self.skipped_tables.join(", "))?;
        }
        if !self.skipped_absent.is_empty() {
            writeln!(f, "  skipped (absent): {}", self.skipped_absent.join(", "))?;
        }
        if self.live_jobs > 0 {
            writeln!(f, "  live jobs with arguments: {}", self.live_jobs)?;
        }
        for (k, v) in &self.stamp {
            writeln!(f, "  stamp {k} = {v}")?;
        }
        for v in &self.verification {
            writeln!(f, "  verified: {v}")?;
        }
        Ok(())
    }
}

// ─────────────────────────── minting (pure) ───────────────────────────

/// Per-table v7 minting: uuid order equals old-id order (RFC 9562 method 1: a 12 bit counter
/// in `rand_a` orders ids within one millisecond).
#[derive(Debug, Clone)]
pub(crate) struct Minter {
    minted_at_ms: u64,
    prev_ms: Option<u64>,
    counter: u16,
}

impl Minter {
    pub(crate) fn new(minted_at_ms: u64) -> Self {
        Self {
            minted_at_ms,
            prev_ms: None,
            counter: 0,
        }
    }

    /// The next id. `time_secs` is the row's time column; `random` fills the id below the
    /// counter.
    pub(crate) fn next(&mut self, time_secs: Option<i64>, random: [u8; 10]) -> Uuid {
        let candidate = match time_secs {
            Some(secs) if secs > 0 => (secs as u64).saturating_mul(1000).min(self.minted_at_ms),
            _ => self.prev_ms.unwrap_or(self.minted_at_ms),
        };
        let mut ms = candidate.max(self.prev_ms.unwrap_or(0));
        if Some(ms) == self.prev_ms {
            self.counter += 1;
            if self.counter >= 4096 {
                ms += 1;
                self.counter = 0;
            }
        } else {
            self.counter = 0;
        }
        self.prev_ms = Some(ms);
        let mut bytes = random;
        bytes[0] = (self.counter >> 8) as u8;
        bytes[1] = (self.counter & 0xff) as u8;
        uuid::Builder::from_unix_timestamp_millis(ms, &bytes).into_uuid()
    }
}

fn seeded_random(key: &[u8; 32], table: &str, old_id: i64) -> [u8; 10] {
    let mut msg = Vec::with_capacity(table.len() + 9);
    msg.extend_from_slice(table.as_bytes());
    msg.push(0);
    msg.extend_from_slice(&old_id.to_be_bytes());
    let mac = onrush_core::sign_hmac_sha256(key, &msg);
    let mut out = [0u8; 10];
    out.copy_from_slice(&mac[..10]);
    out
}

fn os_random() -> [u8; 10] {
    let v4 = Uuid::new_v4();
    let mut out = [0u8; 10];
    out.copy_from_slice(&v4.as_bytes()[..10]);
    out
}

// ──────────────────────── schema introspection ────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Uuid,
    Text,
    Int,
    Float,
    Bool,
    Other,
}

#[derive(Debug, Clone)]
struct ColInfo {
    name: String,
    nullable: bool,
    kind: Kind,
    text_storage: bool,
    /// The new column is a BLOB (a uuid on SQLite, or raw bytes).
    blob_storage: bool,
    pk: bool,
}

#[derive(Debug, Clone)]
struct TableInfo {
    model: ModelId,
    name: String,
    model_name: String,
    cols: Vec<ColInfo>,
    /// `belongs_to` foreign keys: (column, target model).
    fks: Vec<(String, ModelId)>,
    owner_col: Option<String>,
    created_col: Option<String>,
}

#[derive(Debug, Clone)]
struct SchemaInfo {
    tables: Vec<TableInfo>,
}

impl SchemaInfo {
    fn by_model(&self, id: ModelId) -> Option<&TableInfo> {
        self.tables.iter().find(|t| t.model == id)
    }

    fn by_name(&self, name: &str) -> Option<&TableInfo> {
        self.tables.iter().find(|t| t.name == name)
    }
}

fn kind_of(ty: &StmtType) -> Kind {
    match ty {
        StmtType::Uuid => Kind::Uuid,
        StmtType::String => Kind::Text,
        StmtType::Bool => Kind::Bool,
        StmtType::F32 | StmtType::F64 => Kind::Float,
        StmtType::I8
        | StmtType::I16
        | StmtType::I32
        | StmtType::I64
        | StmtType::U8
        | StmtType::U16
        | StmtType::U32
        | StmtType::U64 => Kind::Int,
        _ => Kind::Other,
    }
}

/// Read the registry's tables from a throwaway in-memory connection (U1's refusal and the
/// other connect-time checks run here, before anything is written).
async fn introspect(models: RepoBuilder) -> Result<SchemaInfo> {
    let repo = models.connect("sqlite::memory:").await?;
    let schema = repo.db().schema();
    let metas: Vec<(ModelId, Option<&'static str>, Option<&'static str>)> =
        inventory::iter::<RegisteredMeta>
            .into_iter()
            .map(|m| ((m.model_id)(), (m.owner_field)(), (m.created_at_field)()))
            .collect();
    let mut tables = Vec::new();
    for model in schema.app.models() {
        let AppModel::Root(root) = model else {
            continue;
        };
        let mapped = schema.mapping.model(root.id);
        let table = schema.db.table(mapped.table);
        let mut column_of_field: HashMap<usize, String> = HashMap::new();
        // The app-level type of each column's field: on SQLite a uuid column is `Bytes`.
        let mut field_ty: HashMap<String, StmtType> = HashMap::new();
        let mut fks = Vec::new();
        for field in &root.fields {
            if let Some(p) = mapped
                .fields
                .get(field.id.index)
                .and_then(mapping::Field::as_primitive)
            {
                let name = schema.db.column(p.column).name.clone();
                if let FieldTy::Primitive(prim) = &field.ty {
                    field_ty.insert(name.clone(), prim.ty.clone());
                }
                column_of_field.insert(field.id.index, name);
            }
        }
        let key_cols: HashSet<String> = root
            .primary_key
            .fields
            .iter()
            .filter_map(|f| column_of_field.get(&f.index).cloned())
            .collect();
        for field in &root.fields {
            if let FieldTy::BelongsTo(bt) = &field.ty {
                for pair in &bt.foreign_key.fields {
                    if let Some(col) = column_of_field.get(&pair.source.index) {
                        fks.push((col.clone(), bt.target));
                    }
                }
            }
        }
        let meta = metas.iter().find(|m| m.0 == root.id);
        let column_name = |field_name: &str| {
            root.field_by_name(field_name)
                .and_then(|f| column_of_field.get(&f.id.index).cloned())
                .unwrap_or_else(|| field_name.to_owned())
        };
        let cols = table
            .columns
            .iter()
            .map(|c| ColInfo {
                name: c.name.clone(),
                nullable: c.nullable,
                kind: kind_of(field_ty.get(&c.name).unwrap_or(&c.ty)),
                text_storage: matches!(
                    c.storage_ty,
                    toasty::schema::db::Type::Text | toasty::schema::db::Type::VarChar(_)
                ),
                blob_storage: matches!(
                    c.storage_ty,
                    toasty::schema::db::Type::Blob | toasty::schema::db::Type::Binary(_)
                ),
                pk: key_cols.contains(&c.name),
            })
            .collect();
        tables.push(TableInfo {
            model: root.id,
            name: table.name.clone(),
            model_name: root.name.upper_camel_case(),
            cols,
            fks,
            owner_col: meta.and_then(|m| m.1).map(&column_name),
            created_col: meta.and_then(|m| m.2).map(&column_name),
        });
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(SchemaInfo { tables })
}

// ───────────────────────────── helpers ─────────────────────────────

fn db(ctx: &str) -> impl Fn(rusqlite::Error) -> Error + '_ {
    move |e| Error::internal(format!("migrate_ids: {ctx}: {e}"))
}

fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// SQL turning a uuid BLOB expression into the hyphenated text `UuidStorage::Text` stores.
fn uuid_text_sql(x: &str) -> String {
    format!(
        "CASE WHEN {x} IS NULL THEN NULL ELSE lower(substr(hex({x}),1,8)||'-'||substr(hex({x}),9,4)\
         ||'-'||substr(hex({x}),13,4)||'-'||substr(hex({x}),17,4)||'-'||substr(hex({x}),21)) END"
    )
}

/// SQL turning a stored uuid column (BLOB, or hyphenated text) into a BLOB.
fn uuid_blob_sql(x: &str, text_storage: bool) -> String {
    if text_storage {
        format!("unhex(replace({x}, '-', ''))")
    } else {
        x.to_owned()
    }
}

fn table_exists(conn: &Connection, schema: &str, name: &str) -> Result<bool> {
    conn.query_row(
        &format!("SELECT count(*) FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1"),
        [name],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(db("read sqlite_master"))
}

fn list_tables(conn: &Connection, schema: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT name FROM {schema}.sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name"
        ))
        .map_err(db("list tables"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(db("list tables"))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db("list tables"))
}

fn list_views(conn: &Connection, schema: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT name FROM {schema}.sqlite_master WHERE type = 'view' ORDER BY name"
        ))
        .map_err(db("list views"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(db("list views"))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db("list views"))
}

#[derive(Debug, Clone)]
struct OldCol {
    name: String,
    decl: String,
    pk: bool,
}

impl OldCol {
    /// SQLite's integer affinity rule: the declared type contains "INT".
    fn is_integer(&self) -> bool {
        self.decl.to_ascii_uppercase().contains("INT")
    }
}

fn table_info(conn: &Connection, schema: &str, table: &str) -> Result<Vec<OldCol>> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA {schema}.table_info({})", q(table)))
        .map_err(db("read table_info"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(OldCol {
                name: r.get::<_, String>(1)?,
                decl: r.get::<_, String>(2)?,
                pk: r.get::<_, i64>(5)? > 0,
            })
        })
        .map_err(db("read table_info"))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db("read table_info"))
}

/// What `PRAGMA table_list` says of one table.
struct TableKind {
    /// `table`, `view`, `shadow` (a virtual table's backing table) or `virtual`.
    kind: String,
    without_rowid: bool,
}

fn table_kinds(conn: &Connection, schema: &str) -> Result<HashMap<String, TableKind>> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA {schema}.table_list"))
        .map_err(db("table_list"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>("name")?,
                TableKind {
                    kind: r.get::<_, String>("type")?,
                    without_rowid: r.get::<_, i64>("wr")? != 0,
                },
            ))
        })
        .map_err(db("table_list"))?
        .collect::<std::result::Result<HashMap<_, _>, _>>()
        .map_err(db("table_list"))?;
    Ok(rows)
}

/// The module of a `CREATE VIRTUAL TABLE ... USING module(...)` statement.
fn virtual_module(conn: &Connection, schema: &str, table: &str) -> String {
    let sql: Option<String> = conn
        .query_row(
            &format!("SELECT sql FROM {schema}.sqlite_master WHERE name = ?1"),
            [table],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    sql.and_then(|s| {
        let at = s.to_ascii_lowercase().find(" using ")?;
        let rest = s[at + 7..].trim_start();
        let end = rest
            .find(|c: char| c == '(' || c.is_whitespace())
            .unwrap_or(rest.len());
        Some(rest[..end].to_owned())
    })
    .unwrap_or_else(|| "?".into())
}

/// Why `name` cannot be copied or skipped like an ordinary table, if it is a virtual table or
/// one of its shadow tables.
fn virtual_problem(
    conn: &Connection,
    kinds: &HashMap<String, TableKind>,
    name: &str,
) -> Option<String> {
    let kind = kinds.get(name)?;
    let (virtual_name, what) = match kind.kind.as_str() {
        "virtual" => (name.to_owned(), None),
        "shadow" => {
            let parent = kinds
                .iter()
                .filter(|(n, k)| k.kind == "virtual" && name.starts_with(&format!("{n}_")))
                .map(|(n, _)| n.clone())
                .max_by_key(String::len)?;
            (parent.clone(), Some(parent))
        }
        _ => return None,
    };
    let module = virtual_module(conn, "main", &virtual_name);
    let subject = match what {
        None => format!("virtual table `{name}` ({module})"),
        Some(parent) => {
            format!("`{name}` is a shadow table of the virtual table `{parent}` ({module}); it")
        }
    };
    Some(format!(
        "{subject} cannot be copied; skip it and its shadow tables with skip_table and rebuild \
         it after the move"
    ))
}

fn count(conn: &Connection, sql: &str) -> Result<u64> {
    conn.query_row(sql, [], |r| r.get::<_, i64>(0))
        .map(|n| n as u64)
        .map_err(|e| Error::internal(format!("migrate_ids: `{sql}`: {e}")))
}

fn pragma_check(conn: &Connection, schema: &str, what: &str) -> Result<()> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA {schema}.integrity_check"))
        .map_err(db("integrity_check"))?;
    let lines: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(db("integrity_check"))?
        .collect::<std::result::Result<_, _>>()
        .map_err(db("integrity_check"))?;
    if lines != ["ok"] {
        return Err(Error::internal(format!(
            "{what}: PRAGMA integrity_check is not `ok`: {}",
            lines.iter().take(5).cloned().collect::<Vec<_>>().join("; ")
        )));
    }
    let mut stmt = conn
        .prepare(&format!("PRAGMA {schema}.foreign_key_check"))
        .map_err(db("foreign_key_check"))?;
    let violations = stmt
        .query_map([], |r| {
            Ok(format!(
                "{} row {:?} -> {}",
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?
            ))
        })
        .map_err(db("foreign_key_check"))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db("foreign_key_check"))?;
    if !violations.is_empty() {
        return Err(Error::internal(format!(
            "{what}: PRAGMA foreign_key_check reports {} violation(s), first: {}",
            violations.len(),
            violations[0]
        )));
    }
    Ok(())
}

/// Create `path`, empty and failing if it exists, readable by its owner alone: the snapshot and
/// the work file hold password hashes and TOTP secrets, and SQLite gives its journal files the
/// mode of the main file.
fn create_private(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .map(drop)
        .map_err(|e| Error::internal(format!("migrate_ids: create `{}`: {e}", path.display())))
}

/// Give `file` the permissions and, on unix, the owner and group of `from`.
fn adopt_permissions(file: &Path, from: &Path, what: &str) -> Result<()> {
    let meta = std::fs::metadata(from).map_err(|e| {
        Error::internal(format!(
            "migrate_ids: read the {what} `{}`: {e}",
            from.display()
        ))
    })?;
    std::fs::set_permissions(file, meta.permissions())
        .map_err(|e| Error::internal(format!("migrate_ids: copy the {what}'s permissions: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let made = std::fs::metadata(file)
            .map_err(|e| Error::internal(format!("migrate_ids: read the work file: {e}")))?;
        if (made.uid(), made.gid()) != (meta.uid(), meta.gid()) {
            std::os::unix::fs::chown(file, Some(meta.uid()), Some(meta.gid())).map_err(|e| {
                Error::internal(format!(
                    "migrate_ids: keep the {what}'s owner and group: {e} (run the migration \
                     as that file's owner or as root)"
                ))
            })?;
        }
    }
    Ok(())
}

fn side_path(base: &Path, suffix: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn snapshot_path(new_db: &Path) -> PathBuf {
    side_path(new_db, ".onrush-snapshot")
}

fn work_path(new_db: &Path) -> PathBuf {
    side_path(new_db, ".onrush-migrating")
}

fn lock_path(new_db: &Path) -> PathBuf {
    side_path(new_db, ".onrush-lock")
}

/// Refuse while another run (or a crashed one) holds the claim on this `new_db`.
fn check_no_lock(new_db: &Path) -> Result<()> {
    let lock = lock_path(new_db);
    if lock.exists() {
        return Err(Error::internal(format!(
            "migrate_ids: `{}` exists: another migration of `{}` is running, or a crashed run left it; wait for the other run, or delete the file if none is running, and run again",
            lock.display(),
            new_db.display()
        )));
    }
    Ok(())
}

/// The claim on a `new_db` for one run: created exclusively (`O_EXCL`), removed on drop. Only
/// its holder creates or deletes the snapshot and work files, so a second run can neither
/// share nor remove them.
struct RunLock {
    path: PathBuf,
}

impl RunLock {
    fn acquire(new_db: &Path) -> Result<Self> {
        let path = lock_path(new_db);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok(Self { path }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                check_no_lock(new_db)?;
                Err(Error::internal(
                    "migrate_ids: lost the race for the run lock",
                ))
            }
            Err(e) => Err(Error::internal(format!(
                "migrate_ids: create the run lock `{}`: {e}",
                path.display()
            ))),
        }
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Which file is at `path` (device and inode); `None` where that is not available or the file is
/// gone.
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The work file is still the very file that was built and verified.
fn check_work_identity(work: &Path, expected: Option<(u64, u64)>) -> Result<()> {
    if expected.is_some() && file_identity(work) != expected {
        return Err(Error::internal(format!(
            "migrate_ids: the work file `{}` was removed or replaced during the run; nothing was installed",
            work.display()
        )));
    }
    Ok(())
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| Error::internal(format!("migrate_ids: read `{}`: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| Error::internal(format!("migrate_ids: read `{}`: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Open the old file read-only (`SQLITE_OPEN_READ_ONLY`). `query_only` is set too, except for the
/// snapshot, whose `VACUUM INTO` it would refuse (the READ_ONLY flag already forbids any write
/// to the old file).
fn open_old(path: &Path, query_only: bool) -> Result<Connection> {
    let conn = open_readonly(path)?;
    if query_only {
        conn.execute_batch("PRAGMA query_only = 1")
            .map_err(db("set query_only"))?;
    }
    Ok(conn)
}

/// A `file:` URI for `path` with the given query.
fn file_uri(path: &Path, query: &str) -> String {
    format!(
        "file:{}?{query}",
        path.display()
            .to_string()
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23")
    )
}

/// Open a file with `immutable=1`: SQLite takes no lock and creates no side file.
fn open_immutable(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        file_uri(path, "immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db(&format!("open `{}` read-only", path.display())))
}

/// `true` when the file's header says it is in WAL mode (format version bytes 18 and 19 are 2).
fn header_says_wal(path: &Path) -> bool {
    let mut head = [0u8; 20];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && head[18] == 2
        && head[19] == 2
}

/// `true` when `path` + `suffix` is absent or empty.
fn side_absent_or_empty(path: &Path, suffix: &str) -> bool {
    std::fs::metadata(side_path(path, suffix))
        .ok()
        .is_none_or(|m| m.len() == 0)
}

/// `true` when reading `path` can be done `immutable=1`: it is a WAL-mode file with no `-wal`
/// frames and no `-shm` index beside it. A `-shm` means a WAL connection may be attached, and
/// `immutable=1` would then read a stale picture of the file without taking any lock.
fn can_read_immutable(path: &Path) -> bool {
    // SQLite keeps `-wal`/`-shm` beside a symlink's target, not beside the link.
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let path = resolved.as_path();
    header_says_wal(path)
        && side_absent_or_empty(path, "-wal")
        && side_absent_or_empty(path, "-shm")
}

/// The URI an `ATTACH` (or an open) of the old file uses, with the same policy as
/// [`open_readonly`].
fn readonly_uri(path: &Path) -> String {
    if can_read_immutable(path) {
        file_uri(path, "immutable=1")
    } else {
        file_uri(path, "mode=ro")
    }
}

/// Open a file read-only without leaving anything beside it. SQLite 3.22+ creates `-wal` and
/// `-shm` for a read-only reader of a WAL-mode file, which a closed real app database would
/// gain. When the header says WAL and neither a `-wal` with frames nor a `-shm` sits beside
/// the file, no connection is attached (the app must be stopped), so the file is read
/// `immutable=1`. Otherwise it is opened normally read-only: that sees the frames of a `-wal`
/// and takes the WAL read lock a live writer needs honoured. (A `-wal` with frames and no `-shm`
/// is a crashed app's: SQLite itself creates the `-shm` to read it, and recovers the frames
/// into its view without writing the main file or the `-wal`.)
fn open_readonly(path: &Path) -> Result<Connection> {
    if can_read_immutable(path) {
        return open_immutable(path);
    }
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db(&format!("open `{}` read-only", path.display())))
}

/// A prepared destination holds no `-wal` (the app closed it), so `immutable=1` reads it
/// without creating any side file.
fn open_prepared(path: &Path) -> Result<Connection> {
    open_immutable(path)
}

// ───────────────────────────── the plan ─────────────────────────────

#[derive(Clone)]
enum Role {
    Key,
    Ref(RefPlan),
    Rewrite,
    Verbatim,
}

#[derive(Clone)]
struct RefPlan {
    parent: String,
    zero_null: bool,
    policy: Orphans,
    /// The policy was named for this column (`orphans`), not inherited from `on_orphan`.
    explicit: bool,
    zeros: u64,
    orphans: u64,
}

#[derive(Clone)]
struct ColPlan {
    name: String,
    nullable: bool,
    kind: Kind,
    text_storage: bool,
    role: Role,
}

#[derive(Clone)]
struct TablePlan {
    name: String,
    old_exists: bool,
    old_rows: u64,
    drop_rows: bool,
    time_col: Option<String>,
    cols: Vec<ColPlan>,
    /// Hook columns (indexes into `cols`) and the hook.
    hook: Option<(Vec<usize>, RewriteHook)>,
}

impl TablePlan {
    fn key(&self) -> Result<&ColPlan> {
        self.cols
            .iter()
            .find(|c| matches!(c.role, Role::Key))
            .ok_or_else(|| {
                Error::internal(format!(
                    "migrate_ids: the plan of `{}` has no key",
                    self.name
                ))
            })
    }
}

struct Plan {
    tables: Vec<TablePlan>,
    copy: Vec<String>,
    skip: Vec<String>,
    /// `skip_table` names the old database lacks.
    skip_absent: Vec<String>,
    live_jobs: u64,
}

fn join_problems(problems: Vec<String>) -> Error {
    Error::internal(format!(
        "migrate_ids refuses this run:\n  - {}",
        problems.join("\n  - ")
    ))
}

/// Validate the options against the registry and the old/prepared files, and plan the run.
/// Reads only.
fn analyze(
    info: &SchemaInfo,
    o: &Options,
    old: &Connection,
    prepared: Option<&Connection>,
) -> Result<Plan> {
    let mut problems: Vec<String> = Vec::new();
    let model_table = |id: ModelId| info.by_model(id);

    // Option sanity: reserved/duplicate stamp keys, copy/skip overlap.
    if let Some((_, at)) = &o.seed
        && *at > SystemTime::now() + SEED_SLACK
    {
        problems.push(
            "seed: `minted_at` is in the future; rows created after the cutover must sort after \
             every migrated row, so it may be at most now"
                .into(),
        );
    }
    let mut seen_stamps = HashSet::new();
    for (k, _) in &o.stamps {
        if RESERVED_STAMP_KEYS.contains(&k.as_str()) {
            problems.push(format!("stamp key `{k}` is reserved"));
        } else if !seen_stamps.insert(k.as_str()) {
            problems.push(format!("stamp key `{k}` is given twice"));
        }
    }
    for t in &o.copy_tables {
        if o.skip_tables.contains(t) {
            problems.push(format!("table `{t}` is both copy_table and skip_table"));
        }
        if info.by_name(t).is_some() {
            problems.push(format!(
                "`{t}` is a model table; copy_table is for other tables"
            ));
        }
    }
    for t in &o.skip_tables {
        if info.by_name(t).is_some() {
            problems.push(format!(
                "`{t}` is a model table; skip_table is for other tables"
            ));
        }
    }

    // Resolve per-column options to tables.
    struct Resolved<'a> {
        table: &'a TableInfo,
        column: &'a str,
    }
    fn resolve<'a>(
        info: &'a SchemaInfo,
        what: &str,
        model: ModelId,
        column: &'a str,
        problems: &mut Vec<String>,
    ) -> Option<Resolved<'a>> {
        let Some(table) = info.by_model(model) else {
            problems.push(format!(
                "{what}(\"{column}\"): that model is not in this registry"
            ));
            return None;
        };
        if !table.cols.iter().any(|c| c.name == column) {
            problems.push(format!(
                "{what}: `{}` has no column `{column}` (`{}`)",
                table.model_name, table.name
            ));
            return None;
        }
        Some(Resolved { table, column })
    }

    let mut explicit_refs: HashMap<(String, String), String> = HashMap::new();
    for (m, col, target) in &o.references {
        let Some(r) = resolve(info, "reference", *m, col, &mut problems) else {
            continue;
        };
        let Some(parent) = model_table(*target) else {
            problems.push(format!(
                "reference::<{}, _>(\"{col}\"): the target model is not in this registry",
                r.table.model_name
            ));
            continue;
        };
        let key = (r.table.name.clone(), r.column.to_owned());
        if let Some(prev) = explicit_refs.get(&key) {
            if prev != &parent.name {
                problems.push(format!(
                    "reference: `{}.{col}` is declared twice with different targets (`{prev}` and `{}`)",
                    r.table.name, parent.name
                ));
            }
            continue;
        }
        explicit_refs.insert(key, parent.name.clone());
    }
    let mut zero_cols: HashSet<(String, String)> = HashSet::new();
    for (m, col) in &o.zero_is_null {
        if let Some(r) = resolve(info, "zero_is_null", *m, col, &mut problems) {
            zero_cols.insert((r.table.name.clone(), r.column.to_owned()));
        }
    }
    let mut policies: HashMap<(String, String), Orphans> = HashMap::new();
    for (m, col, p) in &o.orphans {
        if let Some(r) = resolve(info, "orphans", *m, col, &mut problems) {
            policies.insert((r.table.name.clone(), r.column.to_owned()), *p);
        }
    }
    let mut time_cols: HashMap<String, String> = HashMap::new();
    for (m, col) in &o.time_columns {
        if let Some(r) = resolve(info, "time_column", *m, col, &mut problems) {
            time_cols.insert(r.table.name.clone(), r.column.to_owned());
        }
    }
    let mut dropped: HashSet<String> = HashSet::new();
    for m in &o.drop_rows {
        match model_table(*m) {
            Some(t) => {
                dropped.insert(t.name.clone());
            }
            None => problems.push("drop_rows: that model is not in this registry".into()),
        }
    }
    let mut rewrites: HashMap<String, (Vec<String>, RewriteHook)> = HashMap::new();
    for (m, cols, hook) in &o.rewrites {
        let Some(table) = model_table(*m) else {
            problems.push("rewrite: that model is not in this registry".into());
            continue;
        };
        if rewrites.contains_key(&table.name) {
            problems.push(format!(
                "rewrite::<{}> is declared twice; list every column in one call",
                table.model_name
            ));
            continue;
        }
        let mut ok = true;
        for c in cols {
            if !table.cols.iter().any(|x| &x.name == c) {
                problems.push(format!(
                    "rewrite: `{}` has no column `{c}` (`{}`)",
                    table.model_name, table.name
                ));
                ok = false;
            }
        }
        if ok {
            rewrites.insert(table.name.clone(), (cols.clone(), hook.clone()));
        }
    }
    let user_table = o.user_model.and_then(model_table);
    if o.user_model.is_some() && user_table.is_none() {
        problems.push("user_model: that model is not in this registry".into());
    }

    // Prepared destination: the file must hold exactly the registry's empty tables.
    if let Some(prep) = prepared {
        if table_exists(prep, "main", "onrush_id_map")? {
            problems.push("the prepared file already has `onrush_id_map`".into());
        }
        for t in &info.tables {
            let live = table_info(prep, "main", &t.name)?;
            if live.is_empty() {
                problems.push(format!(
                    "the prepared file has no table `{}` (model `{}`)",
                    t.name, t.model_name
                ));
                continue;
            }
            let live_names: BTreeSet<&str> = live.iter().map(|c| c.name.as_str()).collect();
            let want: BTreeSet<&str> = t.cols.iter().map(|c| c.name.as_str()).collect();
            if live_names != want {
                let missing: Vec<&&str> = want.difference(&live_names).collect();
                let extra: Vec<&&str> = live_names.difference(&want).collect();
                problems.push(format!(
                    "the prepared table `{}` does not match model `{}` (missing columns {missing:?}, unexpected {extra:?})",
                    t.name, t.model_name
                ));
            }
            let rows = count(prep, &format!("SELECT count(*) FROM main.{}", q(&t.name)))?;
            if rows > 0 {
                problems.push(format!(
                    "the prepared table `{}` holds {rows} row(s); it must be empty",
                    t.name
                ));
            }
        }
        for t in &o.copy_tables {
            if table_exists(prep, "main", t)? {
                problems.push(format!(
                    "copy_table(\"{t}\"): the prepared file already has that table (its own \
                     tables, such as the ledger, stay as they are; use skip_table)"
                ));
            }
        }
    }

    // Plan every model table.
    let old_tables: HashSet<String> = list_tables(old, "main")?.into_iter().collect();
    let mut tables: Vec<TablePlan> = Vec::new();
    for t in &info.tables {
        let key_cols: Vec<&ColInfo> = t.cols.iter().filter(|c| c.pk).collect();
        let old_exists = old_tables.contains(&t.name);
        let is_dropped = dropped.contains(&t.name);
        let mut plan = TablePlan {
            name: t.name.clone(),
            old_exists,
            old_rows: 0,
            drop_rows: is_dropped,
            time_col: None,
            cols: Vec::new(),
            hook: None,
        };

        // The key.
        let key = match key_cols.as_slice() {
            [k] if k.name == "id" && k.kind == Kind::Uuid => *k,
            _ => {
                problems.push(format!(
                    "model `{}` (`{}`): only a single uuid key named `id` can be migrated",
                    t.model_name, t.name
                ));
                tables.push(plan);
                continue;
            }
        };
        let old_cols = if old_exists {
            table_info(old, "main", &t.name)?
        } else {
            Vec::new()
        };

        // Column set comparison, both ways: columns are only converted, never added or dropped.
        if old_exists && !is_dropped {
            let have: BTreeSet<&str> = old_cols.iter().map(|c| c.name.as_str()).collect();
            let want: BTreeSet<&str> = t.cols.iter().map(|c| c.name.as_str()).collect();
            for missing in want.difference(&have) {
                problems.push(format!(
                    "`{}.{missing}` exists in model `{}` but not in the old table (columns are only \
                     converted, never added: change the schema in its own migration first)",
                    t.name, t.model_name
                ));
            }
            for extra in have.difference(&want) {
                problems.push(format!(
                    "`{}.{extra}` exists in the old table but not in model `{}` (columns are only \
                     converted, never dropped)",
                    t.name, t.model_name
                ));
            }
        }

        if old_exists {
            plan.old_rows = count(old, &format!("SELECT count(*) FROM main.{}", q(&t.name)))?;
        }
        let old_col = |name: &str| old_cols.iter().find(|c| c.name == name);

        if old_exists && !is_dropped {
            match old_col("id") {
                Some(c) if c.pk && c.is_integer() => {}
                Some(c) if c.decl.to_ascii_uppercase().contains("BLOB") => problems.push(format!(
                    "`{}.id` is already a BLOB: this database looks migrated already",
                    t.name
                )),
                Some(c) => problems.push(format!(
                    "`{}.id` is `{}`, not an INTEGER primary key",
                    t.name, c.decl
                )),
                None => {}
            }
        }

        // Time source.
        if !is_dropped && old_exists {
            let chosen = time_cols
                .get(&t.name)
                .cloned()
                .or_else(|| t.created_col.clone());
            if let Some(tc) = chosen {
                match old_col(&tc) {
                    Some(c) if c.is_integer() => plan.time_col = Some(tc),
                    Some(c) => problems.push(format!(
                        "time column `{}.{tc}` is `{}`; it must be an INTEGER of epoch seconds",
                        t.name, c.decl
                    )),
                    None => {} // already reported as a missing column
                }
            }
        }

        // Columns.
        let hook_cols: Vec<String> = rewrites
            .get(&t.name)
            .map(|(c, _)| c.clone())
            .unwrap_or_default();
        for c in &t.cols {
            let mut role = Role::Verbatim;
            if c.name == key.name {
                role = Role::Key;
            } else if !is_dropped && old_exists {
                let model_ref: Option<(String, &'static str)> =
                    if let Some((_, target)) = t.fks.iter().find(|(col, _)| col == &c.name) {
                        model_table(*target).map(|p| (p.name.clone(), "belongs_to"))
                    } else if t.owner_col.as_deref() == Some(c.name.as_str()) {
                        user_table.map(|u| (u.name.clone(), "actor"))
                    } else {
                        None
                    };
                let declared_ref: Option<(String, &'static str)> = match explicit_refs
                    .get(&(t.name.clone(), c.name.clone()))
                {
                    Some(p) => {
                        if let Some((mp, kind)) = model_ref.as_ref().filter(|(mp, _)| mp != p) {
                            problems.push(format!(
                                "reference: `{}.{}` is a {kind} column pointing at `{mp}`; \
                                 `reference` may only declare an undeclared id column (it names `{p}`)",
                                t.name, c.name
                            ));
                        }
                        Some((p.clone(), "reference"))
                    }
                    None => model_ref,
                };
                let is_rewrite = hook_cols.contains(&c.name);
                let converts =
                    c.kind == Kind::Uuid && old_col(&c.name).is_some_and(|o| o.is_integer());
                if is_rewrite && declared_ref.is_some() {
                    problems.push(format!(
                        "`{}.{}` is both a reference ({}) and a rewrite column; a column is one or the other",
                        t.name,
                        c.name,
                        declared_ref.as_ref().map_or("", |d| d.1)
                    ));
                } else if is_rewrite {
                    role = Role::Rewrite;
                } else if converts {
                    match declared_ref {
                        Some((parent, _)) => {
                            let key = (t.name.clone(), c.name.clone());
                            role = Role::Ref(RefPlan {
                                parent,
                                zero_null: zero_cols.contains(&key),
                                policy: policies
                                    .get(&key)
                                    .copied()
                                    .or(o.on_orphan)
                                    .unwrap_or(Orphans::Refuse),
                                explicit: policies.contains_key(&key),
                                zeros: 0,
                                orphans: 0,
                            });
                        }
                        None => {
                            let hint = if t.owner_col.as_deref() == Some(c.name.as_str()) {
                                format!(
                                    "call `user_model::<U>()` for the actor column `{}.{}`",
                                    t.name, c.name
                                )
                            } else {
                                format!(
                                    "add `reference::<{}, T>(\"{}\")` (the model it points at) or \
                                     `rewrite::<{}>(&[\"{}\"], hook)`",
                                    t.model_name, c.name, t.model_name, c.name
                                )
                            };
                            problems.push(format!(
                                "`{}.{}` changes from INTEGER to a uuid but is not declared: {hint}",
                                t.name, c.name
                            ));
                        }
                    }
                } else if let Some((_, how)) = declared_ref
                    && how != "belongs_to"
                    && how != "actor"
                {
                    problems.push(format!(
                        "`{}.{}` is declared with `reference` but is not an INTEGER column that becomes a uuid",
                        t.name, c.name
                    ));
                }
                if matches!(role, Role::Verbatim)
                    && t.fks.iter().any(|(col, _)| col == &c.name)
                    && old_col(&c.name).is_some_and(|o| o.is_integer())
                {
                    problems.push(format!(
                        "`{}.{}` is a foreign key but its model column is not a uuid; migrate_ids moves uuid keys only",
                        t.name, c.name
                    ));
                }
            }
            // A column inside an embedded struct is not resolved to its app type here, so an
            // INTEGER that became a uuid there would be copied verbatim into the BLOB column.
            if matches!(role, Role::Verbatim)
                && !is_dropped
                && old_exists
                && c.kind == Kind::Other
                && c.blob_storage
                && old_col(&c.name).is_some_and(|o| o.is_integer())
            {
                problems.push(format!(
                    "`{}.{}` is an INTEGER in the old table but a BLOB in the new one (an embedded \
                     uuid?): migrate_ids cannot convert it, move it to a model field and declare it \
                     with `reference` or `rewrite`",
                    t.name, c.name
                ));
            }
            plan.cols.push(ColPlan {
                name: c.name.clone(),
                nullable: c.nullable,
                kind: c.kind,
                text_storage: c.text_storage,
                role,
            });
        }

        // zero_is_null / policy checks on references.
        for cp in &plan.cols {
            let key = (t.name.clone(), cp.name.clone());
            match &cp.role {
                Role::Ref(r) => {
                    if r.zero_null && !cp.nullable {
                        problems.push(format!(
                            "zero_is_null on `{}.{}`: the new column is NOT NULL",
                            t.name, cp.name
                        ));
                    }
                    if r.policy == Orphans::SetNull && r.explicit && !cp.nullable {
                        problems.push(format!(
                            "SetNull on `{}.{}`: the column is NOT NULL",
                            t.name, cp.name
                        ));
                    }
                    if dropped.contains(&r.parent) {
                        problems.push(format!(
                            "`{}.{}` references `{}`, whose rows are not copied (drop_rows)",
                            t.name, cp.name, r.parent
                        ));
                    }
                }
                _ => {
                    if zero_cols.contains(&key) {
                        problems.push(format!(
                            "zero_is_null on `{}.{}`: it is not a reference column",
                            t.name, cp.name
                        ));
                    }
                    if policies.contains_key(&key) && !is_dropped && old_exists {
                        problems.push(format!(
                            "orphans on `{}.{}`: it is not a reference column",
                            t.name, cp.name
                        ));
                    }
                }
            }
        }
        if let Some((cols, hook)) = rewrites.get(&t.name) {
            if is_dropped {
                problems.push(format!(
                    "`{}` has both drop_rows and rewrite; its rows are not copied",
                    t.name
                ));
            } else {
                let idx: Vec<usize> = cols
                    .iter()
                    .filter_map(|c| plan.cols.iter().position(|p| &p.name == c))
                    .collect();
                for &i in &idx {
                    let c = &plan.cols[i];
                    if matches!(c.role, Role::Key) {
                        problems.push(format!(
                            "`{}.{}` is the key and cannot be rewritten",
                            t.name, c.name
                        ));
                    }
                    if c.kind == Kind::Other {
                        problems.push(format!(
                            "rewrite column `{}.{}` has a type hooks cannot produce",
                            t.name, c.name
                        ));
                    }
                }
                plan.hook = Some((idx, hook.clone()));
            }
        }
        tables.push(plan);
    }

    // Non-model tables.
    let model_names: HashSet<&str> = info.tables.iter().map(|t| t.name.as_str()).collect();
    let old_kinds = table_kinds(old, "main")?;
    let old_views: HashSet<String> = list_views(old, "main")?.into_iter().collect();
    let mut copy = Vec::new();
    let mut skip = Vec::new();
    let mut skip_absent = Vec::new();
    let mut unlisted = Vec::new();
    for name in &old_tables {
        if model_names.contains(name.as_str()) {
            continue;
        }
        if name == "onrush_id_map" || name == "onrush_id_migration" {
            problems.push(format!(
                "the old database already has `{name}`: it was migrated by `migrate_ids` already"
            ));
        } else if o.copy_tables.contains(name) {
            if let Some(p) = virtual_problem(old, &old_kinds, name) {
                problems.push(p);
            }
            copy.push(name.clone());
        } else if o.skip_tables.contains(name) {
            skip.push(name.clone());
        } else {
            unlisted.push(name.clone());
        }
    }
    copy.sort();
    skip.sort();
    unlisted.sort();
    for name in &unlisted {
        if let Some(p) = virtual_problem(old, &old_kinds, name) {
            problems.push(p);
            continue;
        }
        problems.push(format!(
            "the old database has the table `{name}`, which is not a model: add \
             `copy_table(\"{name}\")` or `skip_table(\"{name}\")` so no data is dropped silently"
        ));
    }
    let mut views: Vec<&String> = old_views.iter().collect();
    views.sort();
    for name in views {
        if o.skip_tables.contains(name) {
            skip.push(name.clone());
        } else if !o.copy_tables.contains(name) {
            problems.push(format!(
                "the old database has the view `{name}`, which is not carried over: recreate it \
                 after the move and name it with `skip_table(\"{name}\")` so it is not lost silently"
            ));
        }
    }
    skip.sort();
    for name in &o.copy_tables {
        if old_views.contains(name) {
            problems.push(format!(
                "copy_table(\"{name}\"): `{name}` is a view, not a table; recreate it after the \
                 move and name it with `skip_table(\"{name}\")`"
            ));
        } else if !old_tables.contains(name) && !model_names.contains(name.as_str()) {
            problems.push(format!(
                "copy_table(\"{name}\"): the old database has no such table"
            ));
        }
    }
    for name in &o.skip_tables {
        if !old_tables.contains(name)
            && !old_views.contains(name)
            && !model_names.contains(name.as_str())
            && !skip_absent.contains(name)
        {
            skip_absent.push(name.clone());
        }
    }
    skip_absent.sort();

    if !problems.is_empty() {
        return Err(join_problems(problems));
    }

    // Data checks: reference types, orphans, zeros (old file only).
    let live: HashMap<String, bool> = tables
        .iter()
        .map(|t| (t.name.clone(), t.old_exists && !t.drop_rows))
        .collect();
    let mut orphan_problems = Vec::new();
    for t in &tables {
        let Some(tc) = &t.time_col else { continue };
        let max: Option<i64> = old
            .query_row(
                &format!(
                    "SELECT max(CASE WHEN typeof({0}) = 'integer' THEN {0} END) FROM main.{1}",
                    q(tc),
                    q(&t.name)
                ),
                [],
                |r| r.get(0),
            )
            .map_err(db("read the time column"))?;
        if let Some(max) = max
            && max > MAX_EPOCH_SECS
        {
            orphan_problems.push(format!(
                "time column `{}.{tc}` holds {max}, above {MAX_EPOCH_SECS}: it looks like epoch \
                 milliseconds, but time_column takes epoch seconds",
                t.name
            ));
        }
    }
    for t in &mut tables {
        if !t.old_exists || t.drop_rows {
            continue;
        }
        let tname = t.name.clone();
        for c in &mut t.cols {
            let Role::Ref(r) = &mut c.role else { continue };
            let col = q(&c.name);
            let tq = q(&tname);
            let bad_types = count(
                old,
                &format!(
                    "SELECT count(*) FROM main.{tq} WHERE typeof({col}) NOT IN ('integer', 'null')"
                ),
            )?;
            if bad_types > 0 {
                orphan_problems.push(format!(
                    "`{tname}.{}` holds {bad_types} value(s) that are neither INTEGER nor NULL",
                    c.name
                ));
                continue;
            }
            if r.zero_null {
                r.zeros = count(
                    old,
                    &format!("SELECT count(*) FROM main.{tq} WHERE {col} = 0"),
                )?;
            }
            let zero_clause = if r.zero_null {
                format!(" AND c.{col} <> 0")
            } else {
                String::new()
            };
            let orphan_where = if live.get(&r.parent).copied().unwrap_or(false) {
                format!(
                    "c.{col} IS NOT NULL{zero_clause} AND NOT EXISTS \
                     (SELECT 1 FROM main.{} p WHERE p.id = c.{col})",
                    q(&r.parent)
                )
            } else {
                format!("c.{col} IS NOT NULL{zero_clause}")
            };
            r.orphans = count(
                old,
                &format!("SELECT count(*) FROM main.{tq} c WHERE {orphan_where}"),
            )?;
            if r.orphans > 0 && r.policy == Orphans::SetNull && !c.nullable {
                orphan_problems.push(format!(
                    "`{tname}.{}` has {} orphan(s) and the policy is SetNull, but the column is NOT NULL",
                    c.name, r.orphans
                ));
            }
            if r.orphans > 0 && r.policy == Orphans::Refuse {
                let mut stmt = old
                    .prepare(&format!(
                        "SELECT c.id FROM main.{tq} c WHERE {orphan_where} ORDER BY c.id LIMIT {ORPHAN_SAMPLE}"
                    ))
                    .map_err(db("list orphans"))?;
                let ids: Vec<i64> = stmt
                    .query_map([], |row| row.get::<_, i64>(0))
                    .map_err(db("list orphans"))?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(db("list orphans"))?;
                orphan_problems.push(format!(
                    "`{tname}.{}` has {} orphan(s) (no `{}` row); first old ids: {ids:?}. Fix the \
                     data, or choose `on_orphan`/`orphans::<M>(\"{}\", SetNull | DropRow)`",
                    c.name, r.orphans, r.parent, c.name
                ));
            }
        }
    }
    if !orphan_problems.is_empty() {
        return Err(join_problems(orphan_problems));
    }

    // Live jobs.
    let mut live_jobs = 0;
    if copy.iter().any(|t| t == "onrush_jobs") {
        live_jobs = count(
            old,
            &format!(
                "SELECT count(*) FROM main.onrush_jobs WHERE state IN ({LIVE_JOB_STATES}) \
                 AND args NOT IN ('null', '{{}}')"
            ),
        )?;
        if live_jobs > 0 && !o.copy_live_jobs {
            return Err(join_problems(vec![format!(
                "onrush_jobs holds {live_jobs} live job(s) with arguments that may carry old integer ids; \
                 drain the queue, or call `copy_live_jobs()` to copy them as they are"
            )]));
        }
    }

    Ok(Plan {
        tables,
        copy,
        skip,
        skip_absent,
        live_jobs,
    })
}

fn report_from_plan(plan: &Plan, o: &Options, dry_run: bool) -> Report {
    let mut report = Report {
        destination: o.destination,
        dry_run,
        live_jobs: plan.live_jobs,
        skipped_tables: plan.skip.clone(),
        skipped_absent: plan.skip_absent.clone(),
        ..Report::default()
    };
    for t in &plan.tables {
        report.tables.push(TableReport {
            name: t.name.clone(),
            rows: t.old_rows,
            minted: 0,
            hook_changed: None,
        });
        if t.drop_rows {
            report.dropped_tables.push(t.name.clone());
        } else if !t.old_exists {
            report.created_tables.push(t.name.clone());
        }
        for c in &t.cols {
            if let Role::Ref(r) = &c.role {
                report.references.push(ReferenceReport {
                    table: t.name.clone(),
                    column: c.name.clone(),
                    target: r.parent.clone(),
                    policy: r.policy,
                    zeros: r.zeros,
                    orphans: r.orphans,
                    rewritten: 0,
                });
            }
        }
    }
    report
}

// ─────────────────────── paths and file preflight ───────────────────────

fn canonical_target(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let name = path.file_name().map(PathBuf::from).unwrap_or_default();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent
        .canonicalize()
        .map(|p| p.join(&name))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// `path` made absolute with a canonical parent directory (the file itself is not resolved, so a
/// symlink at `new_db` stays what the `Prepared` rename replaces).
fn absolute_target(path: &Path) -> PathBuf {
    let name = path.file_name().map(PathBuf::from).unwrap_or_default();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = parent.canonicalize().unwrap_or_else(|_| {
        if parent.is_absolute() {
            parent.to_path_buf()
        } else {
            std::env::current_dir().map_or_else(|_| parent.to_path_buf(), |d| d.join(parent))
        }
    });
    parent.join(name)
}

/// Refuse a path that a `sqlite:` connection URL cannot carry unchanged. Toasty parses its
/// URL: a `?` ends the path, a `%XX` is decoded, so such a path would open a different file,
/// which could be `old_db`. `#` and control characters are refused with them.
fn check_url_safe(what: &str, path: &Path) -> Result<()> {
    let Some(text) = path.to_str() else {
        return Err(Error::internal(format!(
            "migrate_ids: the {what} path `{}` is not valid UTF-8; the new schema is created \
             through a `sqlite:` URL, which cannot carry it",
            path.display()
        )));
    };
    if let Some(c) = text
        .chars()
        .find(|c| matches!(c, '?' | '#' | '%') || c.is_control())
    {
        return Err(Error::internal(format!(
            "migrate_ids: the {what} path `{}` contains `{}`; the new schema is created through \
             a `sqlite:` URL in which that character is special, so another file could be \
             opened. Use a path without `?`, `#`, `%` or control characters (the directories \
             above it included)",
            path.display(),
            c.escape_default()
        )));
    }
    Ok(())
}

/// The `sqlite:` URL for `work`, after asking toasty's own parser which file it names: it must
/// be exactly `work`, and never `old_db`.
fn toasty_url_for(work: &Path, old_db: &Path) -> Result<String> {
    check_url_safe("work file", work)?;
    let url = format!("sqlite:{}", work.display());
    check_url_names(&url, work, old_db)?;
    Ok(url)
}

/// Ask toasty's own URL parser which file `url` opens; it must be exactly `work` and not `old_db`.
fn check_url_names(url: &str, work: &Path, old_db: &Path) -> Result<()> {
    let parsed = toasty_core::driver::ConnectionUrl::parse(url)
        .and_then(|u| u.file_path())
        .map_err(|e| {
            Error::internal(format!(
                "migrate_ids: toasty cannot parse the work file's URL `{url}`: {e}"
            ))
        })?;
    if parsed != work || canonical_target(&parsed) == canonical_target(old_db) {
        return Err(Error::internal(format!(
            "migrate_ids: toasty would open `{}` for the URL `{url}` instead of the work file \
             `{}`; refusing so no other file (the old database least of all) is written",
            parsed.display(),
            work.display()
        )));
    }
    Ok(())
}

/// Side files of an earlier file at `new_db`'s path. SQLite replays a `-wal` or a hot
/// `-journal` onto whatever main file it opens next to them, so one left beside the verified
/// file would change it on the app's first open.
fn check_no_side_files(new_db: &Path) -> Result<()> {
    let resolved = new_db
        .canonicalize()
        .unwrap_or_else(|_| new_db.to_path_buf());
    for suffix in ["-wal", "-shm", "-journal"] {
        let side = [side_path(new_db, suffix), side_path(&resolved, suffix)]
            .into_iter()
            .find(|p| p.exists())
            .unwrap_or_else(|| side_path(new_db, suffix));
        if side.exists() {
            return Err(Error::internal(format!(
                "migrate_ids: `{}` sits beside `{}`: it belongs to an earlier file at that path \
                 (or to the app's open connection) and SQLite would replay it onto the migrated \
                 file; close the app, delete the stale file and run again",
                side.display(),
                new_db.display()
            )));
        }
    }
    Ok(())
}

/// The file-level refusals, before any database is opened beyond what they need.
fn check_files(old_db: &Path, new_db: &Path, dest: Destination) -> Result<()> {
    check_url_safe("new_db", new_db)?;
    check_url_safe("work file", &work_path(new_db))?;
    check_url_safe("snapshot", &snapshot_path(new_db))?;
    check_url_safe("lock", &lock_path(new_db))?;
    if !old_db.is_file() {
        return Err(Error::internal(format!(
            "migrate_ids: the old database `{}` does not exist",
            old_db.display()
        )));
    }
    if canonical_target(old_db) == canonical_target(new_db) {
        return Err(Error::internal(
            "migrate_ids: `new_db` is `old_db`; the old database is never written, so the \
             migrated file must be a different path",
        ));
    }
    match dest {
        Destination::Create => {
            if new_db.exists() {
                return Err(Error::internal(format!(
                    "migrate_ids: `{}` already exists; Destination::Create never overwrites a file \
                     (remove it, or use Destination::Prepared for a file the app prepared)",
                    new_db.display()
                )));
            }
        }
        Destination::Prepared => {
            if std::fs::symlink_metadata(new_db).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(Error::internal(format!(
                    "migrate_ids: Destination::Prepared: `{}` is a symbolic link; the migrated file \
                     would replace the link and leave the file it points to unmigrated. Pass the \
                     path of the file itself",
                    new_db.display()
                )));
            }
            if !new_db.is_file() {
                return Err(Error::internal(format!(
                    "migrate_ids: Destination::Prepared needs `{}` to exist: build it with the \
                     app's own migrations first",
                    new_db.display()
                )));
            }
        }
    }
    check_no_side_files(new_db)?;
    let work = work_path(new_db);
    for leftover in [
        snapshot_path(new_db),
        work.clone(),
        side_path(&work, "-wal"),
        side_path(&work, "-shm"),
        side_path(&work, "-journal"),
        side_path(&snapshot_path(new_db), "-journal"),
        side_path(&snapshot_path(new_db), "-wal"),
        side_path(&snapshot_path(new_db), "-shm"),
    ] {
        if leftover.exists() {
            return Err(Error::internal(format!(
                "migrate_ids: `{}` is left over from a crashed run; delete it and run again",
                leftover.display()
            )));
        }
    }
    Ok(())
}

fn preflight_sync(info: &SchemaInfo, o: &Options, old_db: &Path, new_db: &Path) -> Result<Plan> {
    check_no_lock(new_db)?;
    check_files(old_db, new_db, o.destination)?;
    let old = open_old(old_db, true)?;
    pragma_check(&old, "main", "the old database")?;
    let prepared = match o.destination {
        Destination::Prepared => Some(open_prepared(new_db)?),
        Destination::Create => None,
    };
    let plan = analyze(info, o, &old, prepared.as_ref())?;
    // The same orphan fixpoint the build runs, over a throwaway map: a refusal that only the
    // cascade of a `DropRow` produces is found here too, so `check` never passes where
    // `to_uuid` refuses.
    dry_run_orphans(&plan, old_db)?;
    Ok(plan)
}

/// [`resolve_orphans`] on a private temporary database holding placeholder ids, with the old
/// file attached read-only. Writes nothing next to the databases.
fn dry_run_orphans(plan: &Plan, old_db: &Path) -> Result<()> {
    let conn = Connection::open("").map_err(db("open a scratch database"))?;
    conn.execute("ATTACH DATABASE ?1 AS old", [readonly_uri(old_db)])
        .map_err(db("attach the old database"))?;
    conn.execute_batch(
        "CREATE TABLE main.onrush_id_map (\
           table_name TEXT NOT NULL, old_id INTEGER NOT NULL, new_id BLOB NOT NULL, \
           PRIMARY KEY (table_name, old_id));\
         CREATE TEMP TABLE onrush_nulled (table_name TEXT NOT NULL, col TEXT NOT NULL, \
           old_id INTEGER NOT NULL, PRIMARY KEY (table_name, col, old_id));",
    )
    .map_err(db("create the scratch map"))?;
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        conn.execute(
            &format!(
                "INSERT INTO main.onrush_id_map (table_name, old_id, new_id) \
                 SELECT {name}, id, {name} || ':' || id FROM old.{table}",
                name = lit(&t.name),
                table = q(&t.name)
            ),
            [],
        )
        .map_err(db("fill the scratch map"))?;
    }
    resolve_orphans(&conn, plan, &mut RunOutcome::default())
}

/// The preflight and the plan, writing nothing. Returns what [`to_uuid`] would do; a refusal is
/// an `Err` naming every problem found.
///
/// In [`Destination::Prepared`] the prepared file is compared read-only; `check_schema()` on it
/// runs only inside [`to_uuid`], on the work copy.
pub async fn check(
    models: RepoBuilder,
    old_db: &Path,
    new_db: &Path,
    options: Options,
) -> Result<Report> {
    let started = Instant::now();
    let info = introspect(models).await?;
    let (old_db, new_db) = (old_db.to_path_buf(), absolute_target(new_db));
    let (plan, report) = spawn_blocking(move || {
        let plan = preflight_sync(&info, &options, &old_db, &new_db)?;
        let report = report_from_plan(&plan, &options, true);
        Ok((plan, report))
    })
    .await?;
    drop(plan);
    Ok(Report {
        elapsed: started.elapsed(),
        ..report
    })
}

async fn spawn_blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::internal(format!("migrate_ids: worker failed: {e}")))?
}

// ───────────────────────────── the build ─────────────────────────────

/// Migrate `old_db` (an `i64`-keyed SQLite file) into `new_db`, uuid-keyed. See the
/// [module docs](self).
///
/// `models` is the app's NEW registry (`Repo::builder().register_all()`), all uuid-keyed. The old
/// file is opened read-only and never written. `new_db` appears, complete, only after
/// verification.
pub async fn to_uuid(
    models: RepoBuilder,
    old_db: &Path,
    new_db: &Path,
    options: Options,
) -> Result<Report> {
    let started = Instant::now();
    let info = introspect(models.clone()).await?;
    let (old_path, new_path) = (old_db.to_path_buf(), absolute_target(new_db));
    let dest = options.destination;

    // Preflight, then the snapshot.
    let (plan, mut report, sha, minted_at) = {
        let (info, options, old_path, new_path) = (
            info.clone(),
            options.clone(),
            old_path.clone(),
            new_path.clone(),
        );
        spawn_blocking(move || {
            let plan = preflight_sync(&info, &options, &old_path, &new_path)?;
            let report = report_from_plan(&plan, &options, false);
            let sha = file_sha256(&old_path)?;
            let minted_at = options.seed.map_or_else(SystemTime::now, |s| s.1);
            Ok((plan, report, sha, minted_at))
        })
        .await?
    };

    // Claim the run before any side file exists. Everything below that creates or deletes a
    // side file belongs to the holder of this lock alone; a refused claim touches nothing.
    let lock = RunLock::acquire(&new_path)?;
    {
        let (old_path, new_path) = (old_path.clone(), new_path.clone());
        spawn_blocking(move || check_files(&old_path, &new_path, dest)).await?;
    }

    let snapshot = snapshot_path(&new_path);
    let work = work_path(&new_path);
    let result = build(
        models,
        &options,
        plan,
        &mut report,
        &old_path,
        &new_path,
        &snapshot,
        &work,
        &sha,
        minted_at,
        dest,
    )
    .await;
    // Whatever happened, only the renamed file may remain.
    for leftover in [
        snapshot.clone(),
        side_path(&snapshot, "-journal"),
        side_path(&snapshot, "-wal"),
        side_path(&snapshot, "-shm"),
        work.clone(),
        side_path(&work, "-wal"),
        side_path(&work, "-shm"),
        side_path(&work, "-journal"),
    ] {
        let _ = std::fs::remove_file(leftover);
    }
    drop(lock);
    result?;
    report.elapsed = started.elapsed();
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn build(
    models: RepoBuilder,
    options: &Options,
    plan: Plan,
    report: &mut Report,
    old_path: &Path,
    new_path: &Path,
    snapshot: &Path,
    work: &Path,
    sha: &str,
    minted_at: SystemTime,
    dest: Destination,
) -> Result<()> {
    // 1. Snapshot: consistent even with a -wal beside the old file.
    {
        let (old_path, snapshot) = (old_path.to_path_buf(), snapshot.to_path_buf());
        spawn_blocking(move || {
            create_private(&snapshot)?;
            let old = open_old(&old_path, false)?;
            old.execute("VACUUM INTO ?1", [snapshot.to_string_lossy().as_ref()])
                .map_err(db("snapshot the old database (VACUUM INTO)"))?;
            drop(old);
            // Everything below is built from the snapshot: it must be sound itself.
            let snap = open_immutable(&snapshot)?;
            pragma_check(&snap, "main", "the snapshot of the old database")?;
            Ok(())
        })
        .await?;
    }

    // 2. The new schema in the work file.
    let work_url = toasty_url_for(work, old_path)?;
    // The journal mode is persistent only for WAL; a prepared WAL file stays WAL.
    let mut keep_wal = false;
    let repo: Repo = match dest {
        Destination::Create => {
            create_private(work)?;
            let repo = models.connect(&work_url).await?;
            // The model tables only: the new file holds the registry's tables and the copied
            // ones. The tables of the extensions come from the copy (`onrush_jobs`) or from
            // the next boot of the app.
            repo.sync_model_tables().await?;
            repo
        }
        Destination::Prepared => {
            let (new_path, work) = (new_path.to_path_buf(), work.to_path_buf());
            keep_wal = spawn_blocking(move || {
                create_private(&work)?;
                let prepared = open_prepared(&new_path)?;
                prepared
                    .execute("VACUUM INTO ?1", [work.to_string_lossy().as_ref()])
                    .map_err(db("copy the prepared file (VACUUM INTO)"))?;
                Ok(header_says_wal(&new_path))
            })
            .await?;
            let repo = models.connect(&work_url).await?;
            // Before any row is written: K4's types and the indexes.
            repo.check_schema().await?;
            repo
        }
    };

    // The file everything below builds and verifies; install refuses any other.
    let identity = file_identity(work);

    // 3.-7. One transaction.
    let outcome = {
        let (work, snapshot, plan_c, options_c, sha) = (
            work.to_path_buf(),
            snapshot.to_path_buf(),
            Arc::new(plan),
            options.clone(),
            sha.to_owned(),
        );
        let prepared_path = (dest == Destination::Prepared).then(|| new_path.to_path_buf());
        let plan_for_report = plan_c.clone();
        let out = spawn_blocking(move || {
            run_transaction(
                &work,
                &snapshot,
                prepared_path.as_deref(),
                &plan_c,
                &options_c,
                &sha,
                minted_at,
            )
        })
        .await?;
        (out, plan_for_report)
    };
    let (run, _plan) = outcome;
    run.apply(report);

    // 8. The boot check, then drop the repo and fold the WAL away.
    repo.check_schema().await?;
    drop(repo);
    let (work_c, new_c, old_c) = (
        work.to_path_buf(),
        new_path.to_path_buf(),
        old_path.to_path_buf(),
    );
    spawn_blocking(move || {
        check_work_identity(&work_c, identity)?;
        settle_work_file(&work_c, keep_wal)?;
        install(&work_c, &new_c, &old_c, dest, identity)
    })
    .await
}

/// Put the finished work file in place.
///
/// `Create` gives it the old file's permissions and, on unix, owner and group, then hard-links it
/// to `new_db`, which fails if anything exists there, so a file that appeared after the preflight
/// is never overwritten (no check-then-rename race); the work file is removed afterwards.
/// `Prepared` replaces the prepared file with a rename that keeps
/// its permissions and, on unix, its owner and group.
fn install(
    work: &Path,
    new_db: &Path,
    old_db: &Path,
    dest: Destination,
    identity: Option<(u64, u64)>,
) -> Result<()> {
    check_work_identity(work, identity)?;
    // A side file that appeared since the preflight would be replayed onto the verified file.
    check_no_side_files(new_db)?;
    match dest {
        Destination::Create => {
            adopt_permissions(work, old_db, "old database")?;
            std::fs::hard_link(work, new_db).map_err(|e| {
                Error::internal(format!(
                    "migrate_ids: could not put the migrated database at `{}` ({e}); \
                     Destination::Create never overwrites a file",
                    new_db.display()
                ))
            })?;
            let _ = std::fs::remove_file(work);
            Ok(())
        }
        Destination::Prepared => {
            adopt_permissions(work, new_db, "prepared file")?;
            std::fs::rename(work, new_db).map_err(|e| {
                Error::internal(format!(
                    "migrate_ids: rename `{}` to `{}`: {e}",
                    work.display(),
                    new_db.display()
                ))
            })
        }
    }
}

/// Close the work file's journal: the file must have no `-wal` or `-shm` before the rename.
fn settle_work_file(work: &Path, keep_wal: bool) -> Result<()> {
    let wal = side_path(work, "-wal");
    let shm = side_path(work, "-shm");
    let mut last = String::new();
    for _ in 0..100 {
        // Never create: a work file that vanished must not come back as an empty database.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let want = if keep_wal { "wal" } else { "delete" };
        match Connection::open_with_flags(work, flags).and_then(|c| {
            // Fold the WAL in first; WAL again afterwards for a prepared WAL file (the mode is
            // stored in the header, and closing the last connection removes `-wal`/`-shm`).
            let mode = c.query_row("PRAGMA journal_mode = DELETE", [], |r| {
                r.get::<_, String>(0)
            })?;
            if keep_wal && mode.eq_ignore_ascii_case("delete") {
                c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
            } else {
                Ok(mode)
            }
        }) {
            Ok(mode) if mode.eq_ignore_ascii_case(want) && !wal.exists() && !shm.exists() => {
                return Ok(());
            }
            Ok(mode) => last = format!("journal_mode is {mode}"),
            Err(e) => last = e.to_string(),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(Error::internal(format!(
        "migrate_ids: could not close the work file's journal ({last})"
    )))
}

/// What the transaction measured.
#[derive(Default)]
struct RunOutcome {
    minted: BTreeMap<String, u64>,
    hook_changed: BTreeMap<String, u64>,
    nulled: Vec<OrphanEntry>,
    dropped: Vec<OrphanEntry>,
    rewritten: BTreeMap<(String, String), u64>,
    zeros: BTreeMap<(String, String), u64>,
    copied: Vec<(String, u64)>,
    stamp: Vec<(String, String)>,
    verification: Vec<String>,
}

impl RunOutcome {
    fn apply(self, report: &mut Report) {
        for t in &mut report.tables {
            t.minted = self.minted.get(&t.name).copied().unwrap_or(0);
            t.hook_changed = self.hook_changed.get(&t.name).copied();
        }
        for r in &mut report.references {
            let key = (r.table.clone(), r.column.clone());
            r.rewritten = self.rewritten.get(&key).copied().unwrap_or(0);
            if let Some(z) = self.zeros.get(&key) {
                r.zeros = *z;
            }
        }
        report.orphans_nulled = self.nulled;
        report.orphans_dropped = self.dropped;
        report.copied_tables = self.copied;
        report.stamp = self.stamp;
        report.verification = self.verification;
    }
}

fn run_transaction(
    work: &Path,
    snapshot: &Path,
    prepared: Option<&Path>,
    plan: &Plan,
    options: &Options,
    sha: &str,
    minted_at: SystemTime,
) -> Result<RunOutcome> {
    let mut conn = Connection::open(work).map_err(db("open the work file"))?;
    conn.busy_timeout(Duration::from_secs(30))
        .map_err(db("set busy timeout"))?;
    // The new file holds foreign keys (`sync_schema` writes them) and the copy runs in table
    // order, not parent order. The keys stay off for the copy (the pragma does nothing inside
    // a transaction, so it comes first). `PRAGMA foreign_key_check` judges the whole file at
    // the end of the run, and any dangling key fails it.
    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .map_err(db("turn the foreign keys off for the copy"))?;
    conn.execute(
        "ATTACH DATABASE ?1 AS old",
        [snapshot.to_string_lossy().as_ref()],
    )
    .map_err(db("attach the snapshot"))?;
    if let Some(prepared) = prepared {
        // The prepared file as the app left it, to prove it is unchanged but for the rows.
        conn.execute(
            "ATTACH DATABASE ?1 AS prep",
            [file_uri(prepared, "immutable=1")],
        )
        .map_err(db("attach the prepared file"))?;
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(db("begin"))?;
    let mut out = RunOutcome::default();
    let minted_secs = minted_at
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::internal("migrate_ids: `minted_at` is before 1970"))?;

    tx.execute_batch(
        "CREATE TABLE main.onrush_id_map (\
           table_name TEXT NOT NULL, old_id INTEGER NOT NULL, new_id BLOB NOT NULL, \
           PRIMARY KEY (table_name, old_id), UNIQUE (new_id));\
         CREATE TABLE main.onrush_id_migration (key TEXT PRIMARY KEY, value TEXT NOT NULL);\
         CREATE TEMP TABLE onrush_nulled (table_name TEXT NOT NULL, col TEXT NOT NULL, old_id INTEGER NOT NULL, \
           PRIMARY KEY (table_name, col, old_id));",
    )
    .map_err(db("create the map tables"))?;

    // Triggers never fire during the copy: the copy is verbatim. The work file's own triggers
    // (a prepared file's) are set aside here and re-created, from their exact SQL, afterwards.
    let triggers = detach_triggers(&tx)?;
    // Mint.
    mint(&tx, plan, options, minted_secs.as_millis() as u64, &mut out)?;
    // Orphans to a fixpoint.
    resolve_orphans(&tx, plan, &mut out)?;
    // Hooks.
    let maps = IdMaps(load_map(&tx, "main")?);
    run_hooks(&tx, plan, &maps, &mut out)?;
    // Copy.
    copy_model_tables(&tx, plan)?;
    copy_other_tables(&tx, plan, &mut out)?;
    // Indexes and triggers of the copied tables, now that every row is in.
    finish_copied_tables(&tx, plan)?;
    restore_triggers(&tx, &triggers)?;
    // Stamp.
    let mut stamp = vec![
        ("migrated_at".to_owned(), minted_secs.as_secs().to_string()),
        ("source_sha256".to_owned(), sha.to_owned()),
        (
            "onrush_version".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        ),
    ];
    stamp.extend(options.stamps.iter().cloned());
    for (k, v) in &stamp {
        tx.execute(
            "INSERT INTO main.onrush_id_migration (key, value) VALUES (?1, ?2)",
            [k, v],
        )
        .map_err(db("write the stamp"))?;
    }
    out.stamp = stamp;
    for sql in &options.before_verify {
        tx.execute_batch(sql)
            .map_err(db("run the before-verify SQL"))?;
    }
    // Verify, then commit.
    verify(&tx, plan, prepared.is_some(), &mut out)?;
    tx.commit().map_err(db("commit"))?;
    drop(conn);
    Ok(out)
}

fn mint(
    tx: &Connection,
    plan: &Plan,
    options: &Options,
    minted_at_ms: u64,
    out: &mut RunOutcome,
) -> Result<()> {
    let mut insert = tx
        .prepare("INSERT INTO main.onrush_id_map (table_name, old_id, new_id) VALUES (?1, ?2, ?3)")
        .map_err(db("prepare the map insert"))?;
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        let time = t.time_col.as_deref().map_or("NULL".to_owned(), q);
        let mut stmt = tx
            .prepare(&format!(
                "SELECT id, {time} FROM old.{} ORDER BY id",
                q(&t.name)
            ))
            .map_err(db("read ids to mint"))?;
        let mut rows = stmt.query([]).map_err(db("read ids to mint"))?;
        let mut minter = Minter::new(minted_at_ms);
        let mut n = 0u64;
        while let Some(row) = rows.next().map_err(db("read ids to mint"))? {
            let old_id: i64 = row.get(0).map_err(db("read ids to mint"))?;
            let secs = match row.get_ref(1).map_err(db("read ids to mint"))? {
                ValueRef::Integer(n) => Some(n),
                _ => None,
            };
            let random = match &options.seed {
                Some((key, _)) => seeded_random(key, &t.name, old_id),
                None => os_random(),
            };
            let id = minter.next(secs, random);
            insert
                .execute(rusqlite::params![t.name, old_id, id.as_bytes().as_slice()])
                .map_err(db("write onrush_id_map"))?;
            n += 1;
        }
        out.minted.insert(t.name.clone(), n);
    }
    Ok(())
}

fn resolve_orphans(tx: &Connection, plan: &Plan, out: &mut RunOutcome) -> Result<()> {
    struct RefCol<'a> {
        table: &'a str,
        col: &'a str,
        parent: &'a str,
        zero: bool,
        nullable: bool,
        policy: Orphans,
    }
    let mut refs: Vec<RefCol<'_>> = Vec::new();
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        for c in &t.cols {
            if let Role::Ref(r) = &c.role {
                refs.push(RefCol {
                    table: &t.name,
                    col: &c.name,
                    parent: &r.parent,
                    zero: r.zero_null,
                    nullable: c.nullable,
                    policy: r.policy,
                });
            }
        }
    }
    let orphan_ids = |r: &RefCol<'_>| -> Result<Vec<i64>> {
        let col = q(r.col);
        let zero = if r.zero {
            format!(" AND t.{col} <> 0")
        } else {
            String::new()
        };
        let mut stmt = tx
            .prepare(&format!(
                "SELECT t.id FROM old.{} t JOIN main.onrush_id_map m ON m.table_name = ?1 AND m.old_id = t.id \
                 WHERE t.{col} IS NOT NULL{zero} AND NOT EXISTS \
                 (SELECT 1 FROM main.onrush_id_map p WHERE p.table_name = ?2 AND p.old_id = t.{col}) \
                 ORDER BY t.id",
                q(r.table)
            ))
            .map_err(db("find orphans"))?;
        let ids = stmt
            .query_map([r.table, r.parent], |row| row.get::<_, i64>(0))
            .map_err(db("find orphans"))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db("find orphans"))?;
        Ok(ids)
    };

    let mut nulled: BTreeSet<(String, String, i64)> = BTreeSet::new();
    let mut dropped: Vec<OrphanEntry> = Vec::new();
    loop {
        let mut changed = false;
        for r in &refs {
            if r.policy == Orphans::Refuse {
                continue;
            }
            let ids = orphan_ids(r)?;
            if r.policy == Orphans::SetNull && !r.nullable && !ids.is_empty() {
                return Err(Error::internal(format!(
                    "migrate_ids: `{}.{}` has {} orphan(s) after this run dropped their parents, \
                     and the policy is SetNull on a NOT NULL column; first old ids {:?}",
                    r.table,
                    r.col,
                    ids.len(),
                    ids.iter().take(ORPHAN_SAMPLE).collect::<Vec<_>>()
                )));
            }
            for id in ids {
                match r.policy {
                    Orphans::SetNull => {
                        changed |= nulled.insert((r.table.to_owned(), r.col.to_owned(), id));
                    }
                    Orphans::DropRow => {
                        tx.execute(
                            "DELETE FROM main.onrush_id_map WHERE table_name = ?1 AND old_id = ?2",
                            rusqlite::params![r.table, id],
                        )
                        .map_err(db("drop an orphan"))?;
                        dropped.push(OrphanEntry {
                            table: r.table.to_owned(),
                            column: r.col.to_owned(),
                            old_id: id,
                        });
                        changed = true;
                    }
                    Orphans::Refuse => {}
                }
            }
        }
        if !changed {
            break;
        }
    }
    // A Refuse column can now hold orphans only because a parent was dropped by this run.
    let mut problems = Vec::new();
    for r in refs.iter().filter(|r| r.policy == Orphans::Refuse) {
        let ids = orphan_ids(r)?;
        if !ids.is_empty() {
            problems.push(format!(
                "`{}.{}` (policy Refuse) references `{}` rows that this run dropped as orphans; \
                 {} row(s), first old ids {:?}",
                r.table,
                r.col,
                r.parent,
                ids.len(),
                ids.iter().take(ORPHAN_SAMPLE).collect::<Vec<_>>()
            ));
        }
    }
    if !problems.is_empty() {
        return Err(join_problems(problems));
    }
    // Rows nulled and then dropped are only dropped.
    let alive = |table: &str, id: i64| -> Result<bool> {
        tx.query_row(
            "SELECT count(*) FROM main.onrush_id_map WHERE table_name = ?1 AND old_id = ?2",
            rusqlite::params![table, id],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .map_err(db("check a row"))
    };
    let mut insert = tx
        .prepare("INSERT INTO temp.onrush_nulled (table_name, col, old_id) VALUES (?1, ?2, ?3)")
        .map_err(db("record a nulled orphan"))?;
    for (table, col, id) in nulled {
        if alive(&table, id)? {
            insert
                .execute(rusqlite::params![table, col, id])
                .map_err(db("record a nulled orphan"))?;
            out.nulled.push(OrphanEntry {
                table,
                column: col,
                old_id: id,
            });
        }
    }
    out.dropped = dropped;
    for (t, n) in out.minted.iter_mut() {
        *n = tx
            .query_row(
                "SELECT count(*) FROM main.onrush_id_map WHERE table_name = ?1",
                [t.as_str()],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db("count minted ids"))? as u64;
    }
    Ok(())
}

/// A stored value as a [`Cell`]. TEXT that is not valid UTF-8 is an error, never a lossy copy:
/// a hook that rewrote it would silently change the bytes.
fn cell_of(v: ValueRef<'_>) -> std::result::Result<Cell, std::str::Utf8Error> {
    Ok(match v {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(n) => Cell::Int(n),
        ValueRef::Real(x) => Cell::Real(x),
        ValueRef::Text(t) => Cell::Text(std::str::from_utf8(t)?.to_owned()),
        ValueRef::Blob(b) => Cell::Blob(b.to_vec()),
    })
}

fn temp_rewrite_name(table: &str) -> String {
    format!("onrush_rewrite_{table}")
}

fn run_hooks(tx: &Connection, plan: &Plan, maps: &IdMaps, out: &mut RunOutcome) -> Result<()> {
    for t in &plan.tables {
        let Some((idx, hook)) = &t.hook else { continue };
        if t.drop_rows || !t.old_exists {
            continue;
        }
        let tmp = q(&temp_rewrite_name(&t.name));
        let decls: Vec<String> = idx
            .iter()
            .map(|&i| {
                let c = &t.cols[i];
                let ty = match c.kind {
                    Kind::Uuid if c.text_storage => "TEXT",
                    Kind::Uuid => "BLOB",
                    Kind::Text => "TEXT",
                    Kind::Int | Kind::Bool => "INTEGER",
                    Kind::Float => "REAL",
                    Kind::Other => "BLOB",
                };
                format!("{} {ty}", q(&c.name))
            })
            .collect();
        tx.execute_batch(&format!(
            "CREATE TEMP TABLE {tmp} (old_id INTEGER PRIMARY KEY, {})",
            decls.join(", ")
        ))
        .map_err(db("create the rewrite table"))?;
        let placeholders: Vec<String> = (0..idx.len()).map(|i| format!("?{}", i + 2)).collect();
        let mut insert = tx
            .prepare(&format!(
                "INSERT INTO temp.{tmp} VALUES (?1, {})",
                placeholders.join(", ")
            ))
            .map_err(db("prepare the rewrite insert"))?;
        let mut stmt = tx
            .prepare(&format!(
                "SELECT t.*, m.new_id AS \"\u{1}new_id\" FROM old.{} t \
                 JOIN main.onrush_id_map m ON m.table_name = ?1 AND m.old_id = t.id ORDER BY t.id",
                q(&t.name)
            ))
            .map_err(db("read rows for the hook"))?;
        let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        let mut rows = stmt
            .query([t.name.as_str()])
            .map_err(db("read rows for the hook"))?;
        let mut changed = 0u64;
        while let Some(row) = rows.next().map_err(db("read rows for the hook"))? {
            let old_id = match names.iter().position(|n| n == "id").map(|i| row.get_ref(i)) {
                Some(Ok(ValueRef::Integer(n))) => n,
                _ => {
                    return Err(Error::internal(format!(
                        "migrate_ids: `{}` row without an integer id",
                        t.name
                    )));
                }
            };
            let mut cells = HashMap::new();
            let mut new_id = None;
            for (i, name) in names.iter().enumerate() {
                let v = row.get_ref(i).map_err(db("read rows for the hook"))?;
                if name == "\u{1}new_id" {
                    if let ValueRef::Blob(b) = v {
                        new_id = Uuid::from_slice(b).ok();
                    }
                } else {
                    let cell = cell_of(v).map_err(|e| {
                        Error::internal(format!(
                            "migrate_ids: `{}.{name}` holds text that is not valid UTF-8 at old id \
                             {old_id} ({e}); a rewrite hook cannot read it, so fix the data first",
                            t.name
                        ))
                    })?;
                    cells.insert(name.clone(), cell);
                }
            }
            let Some(new_id) = new_id else {
                return Err(Error::internal(format!(
                    "migrate_ids: `{}` old id {old_id} has no valid row in onrush_id_map",
                    t.name
                )));
            };
            let old_row = OldRow {
                table: t.name.clone(),
                old_id,
                new_id,
                cells,
            };
            let values = hook(&old_row, maps).map_err(|e| {
                Error::internal(format!(
                    "migrate_ids: the rewrite hook for `{}` failed at old id {old_id}: {e}",
                    t.name
                ))
            })?;
            if values.len() != idx.len() {
                return Err(Error::internal(format!(
                    "migrate_ids: the rewrite hook for `{}` returned {} value(s) at old id {old_id}, \
                     but declares {} column(s)",
                    t.name,
                    values.len(),
                    idx.len()
                )));
            }
            let mut params: Vec<rusqlite::types::Value> = vec![old_id.into()];
            let mut row_changed = false;
            for (v, &i) in values.iter().zip(idx) {
                let c = &t.cols[i];
                let sql_value = typed_value(t, c, v, old_id)?;
                let old_cell = old_row.cell(&c.name);
                row_changed |= !same_as_old(v, old_cell);
                params.push(sql_value);
            }
            insert
                .execute(rusqlite::params_from_iter(params))
                .map_err(db("write a rewritten row"))?;
            if row_changed {
                changed += 1;
            }
        }
        out.hook_changed.insert(t.name.clone(), changed);
    }
    Ok(())
}

fn same_as_old(v: &Value, old: Option<&Cell>) -> bool {
    match (v, old) {
        (Value::Null, Some(Cell::Null)) => true,
        (Value::Int(a), Some(Cell::Int(b))) => a == b,
        (Value::Text(a), Some(Cell::Text(b))) => a == b,
        (Value::Float(a), Some(Cell::Real(b))) => a == b,
        (Value::Bool(a), Some(Cell::Int(b))) => i64::from(*a) == *b,
        (Value::Uuid(a), Some(Cell::Blob(b))) => a.as_bytes().as_slice() == b.as_slice(),
        (Value::Uuid(a), Some(Cell::Text(b))) => a.hyphenated().to_string() == *b,
        _ => false,
    }
}

/// Check a hook value against its new column the way `update_all` checks values, and turn it
/// into what the column stores. A mismatch aborts, so a hook can never leave an INTEGER in a
/// uuid column (the first read would panic in the driver).
fn typed_value(
    t: &TablePlan,
    c: &ColPlan,
    v: &Value,
    old_id: i64,
) -> Result<rusqlite::types::Value> {
    use rusqlite::types::Value as Sql;
    let bad = |expected: &str| {
        Error::internal(format!(
            "migrate_ids: the rewrite hook for `{}` returned {} for `{}.{}` at old id {old_id}, \
             but the column takes {expected}",
            t.name,
            v.to_display_string(),
            t.name,
            c.name
        ))
    };
    Ok(match (v, c.kind) {
        (Value::Null, _) if c.nullable => Sql::Null,
        (Value::Null, _) => return Err(bad("a value (the column is NOT NULL)")),
        (Value::Uuid(u), Kind::Uuid) if c.text_storage => Sql::Text(u.hyphenated().to_string()),
        (Value::Uuid(u), Kind::Uuid) => Sql::Blob(u.as_bytes().to_vec()),
        (Value::Text(s), Kind::Text) => Sql::Text(s.clone()),
        (Value::Int(n), Kind::Int) => Sql::Integer(*n),
        (Value::Bool(b), Kind::Bool) => Sql::Integer(i64::from(*b)),
        (Value::Float(x), Kind::Float) => Sql::Real(*x),
        (_, Kind::Uuid) => return Err(bad("a uuid")),
        (_, Kind::Text) => return Err(bad("text")),
        (_, Kind::Int) => return Err(bad("an integer")),
        (_, Kind::Bool) => return Err(bad("a boolean")),
        (_, Kind::Float) => return Err(bad("a float")),
        (_, Kind::Other) => return Err(bad("NULL only")),
    })
}

fn copy_model_tables(tx: &Connection, plan: &Plan) -> Result<()> {
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        let mut dest_cols = Vec::new();
        let mut select = Vec::new();
        let mut joins = String::new();
        for (i, c) in t.cols.iter().enumerate() {
            dest_cols.push(q(&c.name));
            let expr = match &c.role {
                Role::Key => id_expr("m.new_id", c.text_storage),
                Role::Ref(r) => {
                    let f = format!("f{i}");
                    joins.push_str(&format!(
                        " LEFT JOIN main.onrush_id_map {f} ON {f}.table_name = {} AND {f}.old_id = t.{}",
                        lit(&r.parent),
                        q(&c.name)
                    ));
                    let base = id_expr(&format!("{f}.new_id"), c.text_storage);
                    if r.zero_null {
                        format!("CASE WHEN t.{} = 0 THEN NULL ELSE {base} END", q(&c.name))
                    } else {
                        base
                    }
                }
                Role::Rewrite => format!("r.{}", q(&c.name)),
                Role::Verbatim => format!("t.{}", q(&c.name)),
            };
            select.push(expr);
        }
        if t.hook.is_some() {
            joins.push_str(&format!(
                " LEFT JOIN temp.{} r ON r.old_id = t.id",
                q(&temp_rewrite_name(&t.name))
            ));
        }
        let sql = format!(
            "INSERT INTO main.{} ({}) SELECT {} FROM old.{} t \
             JOIN main.onrush_id_map m ON m.table_name = {} AND m.old_id = t.id{joins} ORDER BY t.id",
            q(&t.name),
            dest_cols.join(", "),
            select.join(", "),
            q(&t.name),
            lit(&t.name)
        );
        tx.execute(&sql, [])
            .map_err(|e| Error::internal(format!("migrate_ids: copy `{}`: {e}", t.name)))?;
    }
    Ok(())
}

fn id_expr(blob: &str, text_storage: bool) -> String {
    if text_storage {
        uuid_text_sql(blob)
    } else {
        blob.to_owned()
    }
}

/// Set aside every trigger of the work file (`DROP TRIGGER`), returning `(name, sql)` pairs in
/// creation order. With no trigger alive, an `INSERT ... SELECT` is a verbatim copy.
fn detach_triggers(tx: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = tx
        .prepare(
            "SELECT name, sql FROM main.sqlite_master \
             WHERE type = 'trigger' AND sql IS NOT NULL ORDER BY rowid",
        )
        .map_err(db("list triggers"))?;
    let triggers: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db("list triggers"))?
        .collect::<std::result::Result<_, _>>()
        .map_err(db("list triggers"))?;
    drop(stmt);
    for (name, _) in &triggers {
        tx.execute_batch(&format!("DROP TRIGGER main.{}", q(name)))
            .map_err(db("set a trigger aside"))?;
    }
    Ok(triggers)
}

/// Re-create the triggers [`detach_triggers`] set aside, from their exact `sqlite_master` SQL.
fn restore_triggers(tx: &Connection, triggers: &[(String, String)]) -> Result<()> {
    for (name, sql) in triggers {
        tx.execute_batch(sql).map_err(|e| {
            Error::internal(format!("migrate_ids: re-create trigger `{name}`: {e}"))
        })?;
    }
    Ok(())
}

/// The old DDL of one kind of object (`table`, `index`, `trigger`) of a copied table.
fn old_ddl(tx: &Connection, table: &str, kind: &str) -> Result<Vec<String>> {
    let mut stmt = tx
        .prepare(
            "SELECT sql FROM old.sqlite_master WHERE tbl_name = ?1 AND type = ?2 \
             AND sql IS NOT NULL ORDER BY name",
        )
        .map_err(db("read the DDL of a copied table"))?;
    stmt.query_map([table, kind], |r| r.get::<_, String>(0))
        .map_err(db("read the DDL of a copied table"))?
        .collect::<std::result::Result<_, _>>()
        .map_err(db("read the DDL of a copied table"))
}

/// The name SQLite's implicit row id answers to in `table` (`rowid`, `oid` or `_rowid_`, the first
/// one no column is called), or `None` for a `WITHOUT ROWID` table, whose key is a column.
fn rowid_alias(tx: &Connection, schema: &str, table: &str) -> Result<Option<&'static str>> {
    let kinds = table_kinds(tx, schema)?;
    if kinds.get(table).is_some_and(|k| k.without_rowid) {
        return Ok(None);
    }
    let cols = table_info(tx, schema, table)?;
    ["rowid", "oid", "_rowid_"]
        .into_iter()
        .find(|a| !cols.iter().any(|c| c.name.eq_ignore_ascii_case(a)))
        .map(Some)
        .ok_or_else(|| {
            Error::internal(format!(
                "migrate_ids: `{table}` has columns named rowid, oid and _rowid_, so its row ids \
                 cannot be addressed and kept"
            ))
        })
}

/// The statement that copies `old.table` into `main.table`: every column by name, and for a
/// rowid table the row id too, so a table with no `INTEGER PRIMARY KEY` keeps its row ids
/// (`SELECT *` would renumber them).
fn copy_insert_sql(tx: &Connection, table: &str) -> Result<String> {
    let cols: Vec<String> = table_info(tx, "old", table)?
        .iter()
        .map(|c| q(&c.name))
        .collect();
    Ok(render_copy_insert(
        table,
        &cols,
        rowid_alias(tx, "old", table)?,
    ))
}

/// `INSERT INTO main.t (rowid, cols) SELECT rowid, cols FROM old.t` (no rowid for a `WITHOUT ROWID`
/// table). `cols` are already quoted.
fn render_copy_insert(table: &str, cols: &[String], rowid: Option<&str>) -> String {
    let mut list: Vec<String> = rowid.map(str::to_owned).into_iter().collect();
    list.extend(cols.iter().cloned());
    let list = list.join(", ");
    format!(
        "INSERT INTO main.{0} ({list}) SELECT {list} FROM old.{0}",
        q(table)
    )
}

/// The count of rows `a` has and `b` lacks.
fn except_count_sql(a: &str, b: &str) -> String {
    format!("SELECT count(*) FROM ({a} EXCEPT {b})")
}

/// Copy the non-model tables as they are: first every table is created and filled (no index and
/// no trigger exists yet, so nothing fires and nothing is indexed twice), then
/// [`finish_copied_tables`] creates their indexes and triggers.
fn copy_other_tables(tx: &Connection, plan: &Plan, out: &mut RunOutcome) -> Result<()> {
    for name in &plan.copy {
        for sql in old_ddl(tx, name, "table")? {
            tx.execute_batch(&sql).map_err(|e| {
                Error::internal(format!("migrate_ids: create copied table `{name}`: {e}"))
            })?;
        }
    }
    for name in &plan.copy {
        let sql = copy_insert_sql(tx, name)?;
        tx.execute(&sql, [])
            .map_err(|e| Error::internal(format!("migrate_ids: copy table `{name}`: {e}")))?;
        // AUTOINCREMENT counters keep their high-water mark.
        if table_exists(tx, "old", "sqlite_sequence")? {
            let seq: Option<i64> = tx
                .query_row(
                    "SELECT seq FROM old.sqlite_sequence WHERE name = ?1",
                    [name.as_str()],
                    |r| r.get(0),
                )
                .ok();
            if let Some(seq) = seq {
                let updated = tx
                    .execute(
                        "UPDATE main.sqlite_sequence SET seq = ?2 WHERE name = ?1",
                        rusqlite::params![name, seq],
                    )
                    .map_err(db("restore sqlite_sequence"))?;
                if updated == 0 {
                    tx.execute(
                        "INSERT INTO main.sqlite_sequence (name, seq) VALUES (?1, ?2)",
                        rusqlite::params![name, seq],
                    )
                    .map_err(db("restore sqlite_sequence"))?;
                }
            }
        }
        let n = count(tx, &format!("SELECT count(*) FROM main.{}", q(name)))?;
        out.copied.push((name.clone(), n));
    }
    Ok(())
}

/// Create the indexes, then the triggers, of the copied tables from their old DDL.
fn finish_copied_tables(tx: &Connection, plan: &Plan) -> Result<()> {
    for kind in ["index", "trigger"] {
        for name in &plan.copy {
            for sql in old_ddl(tx, name, kind)? {
                tx.execute_batch(&sql).map_err(|e| {
                    Error::internal(format!(
                        "migrate_ids: create the {kind} of copied table `{name}`: {e}"
                    ))
                })?;
            }
        }
    }
    Ok(())
}

/// A content `SELECT` whose columns are `k` (the row id, when there is one) and then, per
/// compared column `i`, `v{i}` (the value as raw bytes) and `t{i}` (its storage class).
struct ContentSel {
    sql: String,
    /// The select starts with the row id `k`.
    keyed: bool,
    /// The compared columns, in order.
    names: Vec<String>,
}

/// A `SELECT` of every column of `schema.table`, each compared as raw bytes (`COLLATE BINARY`)
/// together with its storage class (`typeof`), so a declared `NOCASE` collation or a numeric
/// affinity cannot hide a changed value.
fn content_select(tx: &Connection, schema: &str, table: &str) -> Result<ContentSel> {
    let cols = table_info(tx, schema, table)?;
    if cols.is_empty() {
        return Err(Error::internal(format!(
            "migrate_ids: `{schema}.{table}` has no columns to compare"
        )));
    }
    // A rowid table compares its row id as well: a copy that renumbers it is not a copy.
    let rowid = rowid_alias(tx, schema, table)?;
    let mut list: Vec<String> = rowid.map(|a| format!("{a} AS k")).into_iter().collect();
    list.extend(cols.iter().enumerate().map(|(i, c)| {
        format!(
            "{0} COLLATE BINARY AS v{i}, typeof({0}) AS t{i}",
            q(&c.name)
        )
    }));
    Ok(ContentSel {
        sql: format!("SELECT {} FROM {schema}.{}", list.join(", "), q(table)),
        keyed: rowid.is_some(),
        names: cols.into_iter().map(|c| c.name).collect(),
    })
}

/// Name up to [`DIFF_SAMPLE`] rows that `a` has and `b` lacks, by their key `k`, with the first
/// column that differs from `b`'s row of the same key. `a` and `b` are selects shaped like
/// [`ContentSel`]; `names` are their compared columns. Values are never printed: a column may
/// hold a secret. Empty when the rows have no key.
fn diff_detail(
    tx: &Connection,
    a: &str,
    b: &str,
    keyed: bool,
    names: &[String],
    key_label: &str,
) -> Result<String> {
    use rusqlite::OptionalExtension as _;
    use rusqlite::types::Value as Sql;
    if !keyed {
        return Ok(String::new());
    }
    let ctx = db("name the rows of a failed content check");
    let mut stmt = tx
        .prepare(&format!(
            "SELECT * FROM ({a} EXCEPT {b}) ORDER BY 1 LIMIT {DIFF_SAMPLE}"
        ))
        .map_err(&ctx)?;
    let width = stmt.column_count();
    let rows: Vec<Vec<Sql>> = stmt
        .query_map([], |r| (0..width).map(|i| r.get::<_, Sql>(i)).collect())
        .map_err(&ctx)?
        .collect::<std::result::Result<_, _>>()
        .map_err(&ctx)?;
    drop(stmt);
    let mut other = tx
        .prepare(&format!("SELECT * FROM ({b}) WHERE k = ?1 LIMIT 1"))
        .map_err(&ctx)?;
    let mut items = Vec::new();
    for row in rows {
        let Some(key) = row.first() else { continue };
        let shown = match key {
            Sql::Integer(n) => n.to_string(),
            other => format!("{other:?}"),
        };
        let counterpart: Option<Vec<Sql>> = other
            .query_row([key], |r| (0..width).map(|i| r.get::<_, Sql>(i)).collect())
            .optional()
            .map_err(&ctx)?;
        items.push(match counterpart {
            None => format!("{key_label} {shown} has no row with that key on the other side"),
            Some(c) => match names
                .iter()
                .enumerate()
                .find(|(i, _)| row.get(1 + 2 * i..3 + 2 * i) != c.get(1 + 2 * i..3 + 2 * i))
            {
                Some((_, name)) => format!("{key_label} {shown} differs in column `{name}`"),
                None => format!("{key_label} {shown} differs"),
            },
        });
    }
    Ok(if items.is_empty() {
        String::new()
    } else {
        format!(": {}", items.join("; "))
    })
}

/// Compare `table` in two schemas: equal row counts and `EXCEPT` empty both ways. Returns the
/// problems found.
fn compare_tables(
    tx: &Connection,
    from: &str,
    to: &str,
    table: &str,
    label: &str,
) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let (a, b) = (
        count(tx, &format!("SELECT count(*) FROM {from}.{}", q(table)))?,
        count(tx, &format!("SELECT count(*) FROM {to}.{}", q(table)))?,
    );
    if a != b {
        problems.push(format!("{label} `{table}`: {b} row(s), expected {a}"));
    }
    let (left, right) = (
        content_select(tx, from, table)?,
        content_select(tx, to, table)?,
    );
    for (x, y, which) in [
        (&left, &right, "a source row has no identical copy"),
        (&right, &left, "a copied row has no identical source row"),
    ] {
        let diff = count(tx, &except_count_sql(&x.sql, &y.sql))?;
        if diff > 0 {
            // The detail only helps the operator; a row it cannot read (TEXT that is not
            // UTF-8) must not replace the refusal itself.
            let detail =
                diff_detail(tx, &x.sql, &y.sql, x.keyed, &x.names, "rowid").unwrap_or_default();
            problems.push(format!(
                "{label} `{table}`: content check failed, {which} ({diff}){detail}"
            ));
        }
    }
    Ok(problems)
}

/// The `(type, name, tbl_name, sql)` rows of `schema`'s `sqlite_master` (SQLite's own objects
/// left out) restricted by `extra`.
fn master_rows(schema: &str, extra: &str) -> String {
    format!(
        "SELECT type, name, tbl_name, sql FROM {schema}.sqlite_master \
         WHERE substr(name, 1, 7) <> 'sqlite_'{extra}"
    )
}

/// The prepared file's objects are byte-identical in the work file, its other tables hold what
/// they held, and the only additions are the migrator's own tables and the copied tables.
fn verify_prepared(tx: &Connection, plan: &Plan, problems: &mut Vec<String>) -> Result<()> {
    let additions: Vec<String> = ["onrush_id_map", "onrush_id_migration"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain(plan.copy.iter().cloned())
        .collect();
    let in_additions = additions
        .iter()
        .map(|t| lit(t))
        .collect::<Vec<_>>()
        .join(", ");
    let prep_objects = master_rows("prep", "");
    let main_objects = master_rows("main", "");
    let lost = count(
        tx,
        &format!("SELECT count(*) FROM ({prep_objects} EXCEPT {main_objects})"),
    )?;
    if lost > 0 {
        problems.push(format!(
            "prepared file: {lost} object(s) (table, index, view or trigger) of the prepared \
             file are missing or differ in the migrated file"
        ));
    }
    let extra = count(
        tx,
        &format!(
            "SELECT count(*) FROM ({} EXCEPT {prep_objects})",
            master_rows("main", &format!(" AND tbl_name NOT IN ({in_additions})"))
        ),
    )?;
    if extra > 0 {
        problems.push(format!(
            "prepared file: {extra} object(s) were added to the migrated file besides the \
             migrator's own tables and the copied tables"
        ));
    }
    if lost > 0 {
        return Ok(());
    }
    // Every other table of the prepared file (the schema_migrations ledger among them).
    let model: HashSet<&str> = plan.tables.iter().map(|t| t.name.as_str()).collect();
    let mut stmt = tx
        .prepare(
            "SELECT name FROM prep.sqlite_master WHERE type = 'table' \
             AND substr(name, 1, 7) <> 'sqlite_' ORDER BY name",
        )
        .map_err(db("list the prepared file's tables"))?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(db("list the prepared file's tables"))?
        .collect::<std::result::Result<_, _>>()
        .map_err(db("list the prepared file's tables"))?;
    drop(stmt);
    for name in names {
        if model.contains(name.as_str()) || additions.contains(&name) {
            continue;
        }
        problems.extend(compare_tables(
            tx,
            "prep",
            "main",
            &name,
            "table of the prepared file",
        )?);
    }
    Ok(())
}

fn verify(tx: &Connection, plan: &Plan, prepared: bool, out: &mut RunOutcome) -> Result<()> {
    let mut problems: Vec<String> = Vec::new();
    let mut dropped_by_table: HashMap<&str, u64> = HashMap::new();
    for d in &out.dropped {
        *dropped_by_table.entry(d.table.as_str()).or_default() += 1;
    }

    // Row counts and the map.
    for t in &plan.tables {
        let new_rows = count(tx, &format!("SELECT count(*) FROM main.{}", q(&t.name)))?;
        let dropped = dropped_by_table.get(t.name.as_str()).copied().unwrap_or(0);
        let expected = if t.drop_rows {
            0
        } else if let Some(n) = t.old_rows.checked_sub(dropped) {
            n
        } else {
            problems.push(format!(
                "`{}`: {dropped} row(s) were dropped but the old table held {}",
                t.name, t.old_rows
            ));
            continue;
        };
        if new_rows != expected {
            problems.push(format!(
                "`{}`: {new_rows} row(s) copied, expected {expected}",
                t.name
            ));
        }
        let mapped = count(
            tx,
            &format!(
                "SELECT count(*) FROM main.onrush_id_map WHERE table_name = {}",
                lit(&t.name)
            ),
        )?;
        if mapped != expected {
            problems.push(format!(
                "`{}`: onrush_id_map holds {mapped} row(s), expected {expected}",
                t.name
            ));
        }
    }
    let unknown = count(
        tx,
        &format!(
            "SELECT count(*) FROM main.onrush_id_map WHERE table_name NOT IN ({})",
            plan.tables
                .iter()
                .filter(|t| !t.drop_rows && t.old_exists)
                .map(|t| lit(&t.name))
                .chain(std::iter::once("''".to_owned()))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    )?;
    if unknown > 0 {
        problems.push(format!(
            "onrush_id_map holds {unknown} row(s) of unknown tables"
        ));
    }
    let distinct = count(tx, "SELECT count(DISTINCT new_id) FROM main.onrush_id_map")?;
    let total = count(tx, "SELECT count(*) FROM main.onrush_id_map")?;
    if distinct != total {
        problems.push("onrush_id_map: new_id is not unique".into());
    }
    out.verification.push(format!(
        "row counts and onrush_id_map ({total} ids, all unique)"
    ));

    // The stamp holds exactly what the run computed.
    {
        let mut stmt = tx
            .prepare("SELECT key, value FROM main.onrush_id_migration")
            .map_err(db("read the stamp"))?;
        let stored: BTreeMap<String, String> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db("read the stamp"))?
            .collect::<std::result::Result<_, _>>()
            .map_err(db("read the stamp"))?;
        let expected: BTreeMap<String, String> = out.stamp.iter().cloned().collect();
        if stored != expected || stored.len() != out.stamp.len() {
            problems.push(format!(
                "onrush_id_migration holds {stored:?}, the run computed {expected:?}"
            ));
        }
    }

    // A Create file holds the registry's tables, the copied tables and the migrator's own
    // tables, nothing else.
    if !prepared {
        let known = plan
            .tables
            .iter()
            .map(|t| t.name.as_str())
            .chain(plan.copy.iter().map(String::as_str))
            .chain(["onrush_id_map", "onrush_id_migration"])
            .map(lit)
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = tx
            .prepare(&format!(
                "SELECT type, name FROM main.sqlite_master \
                 WHERE substr(name, 1, 7) <> 'sqlite_' AND tbl_name NOT IN ({known})"
            ))
            .map_err(db("list the new file's objects"))?;
        let extra: Vec<String> = stmt
            .query_map([], |r| {
                Ok(format!(
                    "{} `{}`",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?
                ))
            })
            .map_err(db("list the new file's objects"))?
            .collect::<std::result::Result<_, _>>()
            .map_err(db("list the new file's objects"))?;
        if !extra.is_empty() {
            problems.push(format!(
                "the new file holds objects beyond the registry's tables, the copied tables and \
                 the migrator's own tables: {}",
                extra.join(", ")
            ));
        }
    }

    // Every uuid column holds the storage class and width the new schema reads.
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        for c in t.cols.iter().filter(|c| c.kind == Kind::Uuid) {
            let col = q(&c.name);
            let (cond, want) = if c.text_storage {
                (
                    format!(
                        "typeof({col}) IN ('text','null') AND ({col} IS NULL OR length({col}) = 36)"
                    ),
                    "text of 36 characters",
                )
            } else {
                (
                    format!(
                        "typeof({col}) IN ('blob','null') AND ({col} IS NULL OR length({col}) = 16)"
                    ),
                    "a 16-byte blob",
                )
            };
            let bad = count(
                tx,
                &format!(
                    "SELECT count(*) FROM main.{} WHERE NOT ({cond})",
                    q(&t.name)
                ),
            )?;
            if bad > 0 {
                problems.push(format!(
                    "`{}.{}`: {bad} value(s) are not {want}",
                    t.name, c.name
                ));
            }
        }
    }

    // Every reference resolves.
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        for c in &t.cols {
            let Role::Ref(r) = &c.role else { continue };
            let col = q(&c.name);
            let dangling = count(
                tx,
                &format!(
                    "SELECT count(*) FROM main.{} c WHERE c.{col} IS NOT NULL AND NOT EXISTS \
                     (SELECT 1 FROM main.{} p WHERE p.id = c.{col})",
                    q(&t.name),
                    q(&r.parent)
                ),
            )?;
            if dangling > 0 {
                problems.push(format!(
                    "`{}.{}`: {dangling} reference(s) with no `{}` row",
                    t.name, c.name, r.parent
                ));
            }
            let written = count(
                tx,
                &format!(
                    "SELECT count(*) FROM main.{} WHERE {col} IS NOT NULL",
                    q(&t.name)
                ),
            )?;
            out.rewritten
                .insert((t.name.clone(), c.name.clone()), written);
            if r.zero_null {
                let zeros = count(
                    tx,
                    &format!(
                        "SELECT count(*) FROM old.{} t JOIN main.onrush_id_map m \
                         ON m.table_name = {} AND m.old_id = t.id WHERE t.{col} = 0",
                        q(&t.name),
                        lit(&t.name)
                    ),
                )?;
                out.zeros.insert((t.name.clone(), c.name.clone()), zeros);
            }
        }
    }
    out.verification.push("every reference resolves".into());

    // Content: each table mapped back to old ids, EXCEPT the old table, both ways.
    for t in &plan.tables {
        if t.drop_rows || !t.old_exists {
            continue;
        }
        let tq = q(&t.name);
        let key_text = t.key()?.text_storage;
        // Every compared value is `x COLLATE BINARY, typeof(x)`: a declared NOCASE collation
        // or a numeric affinity cannot hide a change.
        let bin = |x: &str, n: usize| format!("({x}) COLLATE BINARY AS v{n}, typeof({x}) AS t{n}");
        let mut old_sel = vec!["t.id AS k".to_owned()];
        let mut new_sel = vec!["m.old_id AS k".to_owned()];
        let mut names: Vec<String> = Vec::new();
        let mut new_joins = String::new();
        for (i, c) in t.cols.iter().enumerate() {
            let col = q(&c.name);
            match &c.role {
                Role::Key | Role::Rewrite => {}
                Role::Verbatim => {
                    old_sel.push(bin(&format!("t.{col}"), names.len()));
                    new_sel.push(bin(&format!("n.{col}"), names.len()));
                    names.push(c.name.clone());
                }
                Role::Ref(r) => {
                    let mut conds = Vec::new();
                    if r.zero_null {
                        conds.push(format!("WHEN t.{col} = 0 THEN NULL"));
                    }
                    if r.policy == Orphans::SetNull {
                        conds.push(format!(
                            "WHEN EXISTS (SELECT 1 FROM temp.onrush_nulled z WHERE z.table_name = {} \
                             AND z.col = {} AND z.old_id = t.id) THEN NULL",
                            lit(&t.name),
                            lit(&c.name)
                        ));
                    }
                    old_sel.push(bin(
                        &if conds.is_empty() {
                            format!("t.{col}")
                        } else {
                            format!("CASE {} ELSE t.{col} END", conds.join(" "))
                        },
                        names.len(),
                    ));
                    let p = format!("p{i}");
                    new_joins.push_str(&format!(
                        " LEFT JOIN main.onrush_id_map {p} ON {p}.table_name = {} AND {p}.new_id = {}",
                        lit(&r.parent),
                        uuid_blob_sql(&format!("n.{col}"), c.text_storage)
                    ));
                    new_sel.push(bin(&format!("{p}.old_id"), names.len()));
                    names.push(c.name.clone());
                }
            }
        }
        let old_side = format!(
            "SELECT {} FROM old.{tq} t WHERE t.id IN \
             (SELECT old_id FROM main.onrush_id_map WHERE table_name = {})",
            old_sel.join(", "),
            lit(&t.name)
        );
        let new_side = format!(
            "SELECT {} FROM main.{tq} n JOIN main.onrush_id_map m ON m.table_name = {} AND m.new_id = {}{new_joins}",
            new_sel.join(", "),
            lit(&t.name),
            uuid_blob_sql("n.id", key_text)
        );
        for (a, b, which) in [
            (&old_side, &new_side, "an old row has no identical new row"),
            (&new_side, &old_side, "a new row has no identical old row"),
        ] {
            let diff = count(tx, &format!("SELECT count(*) FROM ({a} EXCEPT {b})"))?;
            if diff > 0 {
                let detail = diff_detail(tx, a, b, true, &names, "old id").unwrap_or_default();
                problems.push(format!(
                    "`{}`: content check failed, {which} ({diff}){detail}",
                    t.name
                ));
            }
        }
    }
    out.verification.push(
        "content: each table, mapped back to old ids, EXCEPT the old table is empty both ways \
         (hook columns excluded)"
            .into(),
    );

    // Copied tables: recounted now, and compared with the snapshot both ways, so nothing that
    // happened after the copy (a trigger, a hook, a bug) can pass.
    for name in &plan.copy {
        problems.extend(compare_tables(tx, "old", "main", name, "copied table")?);
        // Their DDL (table, indexes, triggers) is the old one, byte for byte.
        let a = master_rows("old", &format!(" AND tbl_name = {}", lit(name)));
        let b = master_rows("main", &format!(" AND tbl_name = {}", lit(name)));
        let diff = count(
            tx,
            &format!(
                "SELECT count(*) FROM (SELECT * FROM ({a} EXCEPT {b}) UNION ALL SELECT * FROM ({b} EXCEPT {a}))"
            ),
        )?;
        if diff > 0 {
            problems.push(format!(
                "copied table `{name}`: its table, index or trigger definitions differ from the old ones"
            ));
        }
    }
    if prepared {
        verify_prepared(tx, plan, &mut problems)?;
    }
    out.verification.push(
        "copied tables: row counts and content EXCEPT the snapshot both ways, definitions identical"
            .into(),
    );
    if prepared {
        out.verification.push(
            "prepared file: objects byte-identical, other tables (the ledger) unchanged, only the \
             migrator's tables added"
                .into(),
        );
    }

    if let Err(e) = pragma_check(tx, "main", "the new database") {
        problems.push(e.to_string());
    } else {
        out.verification
            .push("PRAGMA integrity_check is ok and foreign_key_check is empty".into());
    }
    if !problems.is_empty() {
        return Err(join_problems(problems));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_700_000_000_000;

    fn ms_of(id: &Uuid) -> u64 {
        let b = id.as_bytes();
        b[..6]
            .iter()
            .fold(0u64, |acc, x| (acc << 8) | u64::from(*x))
    }

    #[test]
    fn minted_ids_are_v7_and_follow_the_clamped_time_column() {
        let mut m = Minter::new(T0);
        let a = m.next(Some(1_600_000_000), [7; 10]);
        assert_eq!(a.get_version_num(), 7);
        assert_eq!(ms_of(&a), 1_600_000_000_000);
        // A time in the future is clamped to the run's start.
        let b = m.next(Some(1_900_000_000), [7; 10]);
        assert_eq!(ms_of(&b), T0);
    }

    #[test]
    fn minted_ids_never_go_back_in_time_and_increase_strictly() {
        let mut m = Minter::new(T0);
        let times = [
            Some(1_600_000_300),
            Some(1_600_000_100),
            Some(1_600_000_300),
            None,
            Some(0),
            Some(-5),
        ];
        let mut prev: Option<Uuid> = None;
        for t in times {
            let id = m.next(t, [255; 10]);
            if let Some(p) = prev {
                assert!(id > p, "{id} must sort after {p}");
            }
            prev = Some(id);
        }
    }

    #[test]
    fn a_row_without_a_time_takes_the_previous_ms_or_the_run_start() {
        let mut m = Minter::new(T0);
        let first = m.next(None, [1; 10]);
        assert_eq!(ms_of(&first), T0);
        let mut m = Minter::new(T0);
        m.next(Some(1_600_000_000), [1; 10]);
        for bad in [None, Some(0), Some(-1)] {
            assert_eq!(ms_of(&m.next(bad, [1; 10])), 1_600_000_000_000);
        }
    }

    #[test]
    fn counter_overflow_moves_to_the_next_millisecond() {
        let mut m = Minter::new(T0);
        let mut prev = m.next(Some(1_600_000_000), [0; 10]);
        for _ in 0..4100 {
            let id = m.next(Some(1_600_000_000), [0; 10]);
            assert!(id > prev);
            prev = id;
        }
        assert_eq!(ms_of(&prev), 1_600_000_000_001);
    }

    #[test]
    fn the_seeded_random_part_is_deterministic_per_table_and_id() {
        let key = [9u8; 32];
        assert_eq!(
            seeded_random(&key, "posts", 1),
            seeded_random(&key, "posts", 1)
        );
        assert_ne!(
            seeded_random(&key, "posts", 1),
            seeded_random(&key, "posts", 2)
        );
        assert_ne!(
            seeded_random(&key, "posts", 1),
            seeded_random(&key, "users", 1)
        );
        assert_ne!(
            seeded_random(&key, "posts", 1),
            seeded_random(&[8u8; 32], "posts", 1)
        );
    }

    #[test]
    fn the_url_handed_to_toasty_must_name_exactly_the_work_file() {
        let old = Path::new("/d/old.db");
        let ok = |work: &str| check_url_names(&format!("sqlite:{work}"), Path::new(work), old);
        assert!(ok("/d/new.db.onrush-migrating").is_ok());
        // `?` ends the path: the file opened is `old.db`.
        assert!(ok("/d/old.db?x/new.db.onrush-migrating").is_err());
        // `%XX` is decoded.
        assert!(ok("/d/a%20b/new.db.onrush-migrating").is_err());
        // A path that decodes to the old file is refused even when it equals the work path.
        let err = check_url_names("sqlite:/d/old.db", Path::new("/d/old.db"), old);
        assert!(err.is_err());
        // `toasty_url_for` refuses the characters before the parser is asked.
        assert!(toasty_url_for(Path::new("/d/q?x/w"), old).is_err());
        assert!(toasty_url_for(Path::new("/d/q#x/w"), old).is_err());
        assert!(toasty_url_for(Path::new("/d/q%x/w"), old).is_err());
    }

    #[test]
    fn renderers_produce_the_golden_strings() {
        assert_eq!(q("a\"b"), "\"a\"\"b\"");
        assert_eq!(lit("o'k"), "'o''k'");
        assert_eq!(uuid_blob_sql("n.id", false), "n.id");
        assert_eq!(uuid_blob_sql("n.id", true), "unhex(replace(n.id, '-', ''))");
        assert!(uuid_text_sql("x").starts_with("CASE WHEN x IS NULL THEN NULL"));
        assert_eq!(id_expr("m.new_id", false), "m.new_id");
        assert_eq!(
            render_copy_insert("audit", &[q("msg")], Some("rowid")),
            "INSERT INTO main.\"audit\" (rowid, \"msg\") SELECT rowid, \"msg\" FROM old.\"audit\""
        );
        assert_eq!(
            render_copy_insert("kv", &[q("k"), q("v")], None),
            "INSERT INTO main.\"kv\" (\"k\", \"v\") SELECT \"k\", \"v\" FROM old.\"kv\""
        );
        assert_eq!(
            except_count_sql("SELECT a FROM x", "SELECT a FROM y"),
            "SELECT count(*) FROM (SELECT a FROM x EXCEPT SELECT a FROM y)"
        );
        assert_eq!(
            side_path(Path::new("/d/app.db"), ".onrush-migrating"),
            PathBuf::from("/d/app.db.onrush-migrating")
        );
    }

    #[test]
    fn integer_affinity_follows_sqlites_rule() {
        let col = |d: &str| OldCol {
            name: "c".into(),
            decl: d.into(),
            pk: false,
        };
        for d in ["INTEGER", "BIGINT", "int", "SMALLINT UNSIGNED"] {
            assert!(col(d).is_integer(), "{d}");
        }
        for d in ["TEXT", "BLOB", "REAL", ""] {
            assert!(!col(d).is_integer(), "{d}");
        }
    }

    #[test]
    fn typed_hook_values_are_checked_against_the_column() {
        let t = TablePlan {
            name: "t".into(),
            old_exists: true,
            old_rows: 0,
            drop_rows: false,
            time_col: None,
            cols: Vec::new(),
            hook: None,
        };
        let col = |kind, nullable, text_storage| ColPlan {
            name: "c".into(),
            nullable,
            kind,
            text_storage,
            role: Role::Rewrite,
        };
        let u = Uuid::now_v7();
        assert!(typed_value(&t, &col(Kind::Uuid, false, false), &Value::Uuid(u), 1).is_ok());
        assert!(typed_value(&t, &col(Kind::Uuid, false, false), &Value::Int(3), 1).is_err());
        assert!(typed_value(&t, &col(Kind::Uuid, false, false), &Value::Null, 1).is_err());
        assert!(typed_value(&t, &col(Kind::Uuid, true, false), &Value::Null, 1).is_ok());
        assert!(
            typed_value(
                &t,
                &col(Kind::Text, false, true),
                &Value::Text("x".into()),
                1
            )
            .is_ok()
        );
        assert!(
            typed_value(
                &t,
                &col(Kind::Int, false, false),
                &Value::Text("x".into()),
                1
            )
            .is_err()
        );
        match typed_value(&t, &col(Kind::Uuid, false, true), &Value::Uuid(u), 1).unwrap() {
            rusqlite::types::Value::Text(s) => assert_eq!(s, u.hyphenated().to_string()),
            other => panic!("{other:?}"),
        }
    }
}
