//! Model-derived SQL migrations — the managed counterpart to [`sync_schema`].
//!
//! Like Ash, onrush treats the **models as the single source of truth** and derives
//! migrations from them, instead of asking you to write schema DDL twice. The flow:
//!
//! 1. [`diff`] compares every registered model's declared schema against the live
//!    database catalog (the same probe [`check_schema`] uses) and produces a
//!    [`MigrationPlan`]: `CREATE TABLE` for missing tables (the exact statements
//!    Toasty's `push_schema` would run), `ALTER TABLE … ADD COLUMN` for missing
//!    columns (non-`Option` fields get a `NOT NULL DEFAULT` backfill so the
//!    statement succeeds on tables with existing rows), `CREATE [UNIQUE] INDEX`
//!    for declared indexes an existing table lacks (e.g. `#[unique]` added after
//!    the table was created), and **commented-out** `DROP COLUMN` suggestions for
//!    columns the database has but no model declares (destructive — you review
//!    those, the differ never drops data on its own). A column whose NULL-ability
//!    drifted (`T` vs `Option<T>`) is planned as `ALTER COLUMN … DROP/SET NOT NULL`
//!    on PostgreSQL (the `SET NOT NULL` with `-- review:` notes: it fails while any
//!    row holds NULL), and as a table rebuild on SQLite (with a commented backfill recipe for a
//!    column that becomes NOT NULL). A `belongs_to` that
//!    the database has no `FOREIGN KEY` for is an `ADD CONSTRAINT` on PostgreSQL. On SQLite a
//!    new nullable key column gets its key in `ADD COLUMN … REFERENCES`, and an old table is
//!    rebuilt by a file that runs outside the transaction of [`migrate`] (see
//!    [`NO_TRANSACTION_MARKER`]). A key whose `ON DELETE` action differs from the model's (its
//!    column went from nullable to required) is dropped and added again on PostgreSQL, and
//!    rebuilt on SQLite.
//! 2. [`write_migration`] writes the plan to `migrations/<UTC ts>_<name>.sql` for
//!    review, **plus** a paired `<UTC ts>_<name>.down.sql` containing the reverse
//!    of every generated statement (`DROP TABLE` for a `CREATE TABLE`,
//!    `DROP COLUMN` for an `ADD COLUMN`, the opposite `ALTER COLUMN` for a
//!    nullability change) — the rollback payload for that version.
//! 3. [`migrate`] applies pending `*.sql` files (never `*.down.sql`) in
//!    lexicographic order, recording each in a `schema_migrations(version,
//!    applied_at, checksum)` table and refusing an applied file that changed
//!    ([`rehash`] accepts a deliberate edit); [`status`] reports which are applied
//!    (and which lack a down file, or changed); [`rollback`] walks the ledger newest-first and undoes versions
//!    by applying their `.down.sql` files and removing the ledger rows.
//!
//! Apps wire the whole flow into their binary with one call in `main`
//! ([`maybe_run_cli`]), giving them `cargo run -- db diff|migrate|rollback|status`;
//! the `rush db` CLI commands delegate to / mirror the same functions.
//!
//! What the differ **cannot** detect: renames (a renamed column looks like an add
//! plus a drop) and type changes. Write those by hand in a generated file or one
//! from `rush gen migration <name>`. Index drift, by contrast, **is** detected:
//! missing secondary/unique indexes are diffed by column list + uniqueness (so a
//! hand-named live index still counts) and planned as `CREATE [UNIQUE] INDEX`.
//!
//! [`sync_schema`]: crate::Repo::sync_schema
//! [`check_schema`]: crate::Repo::check_schema

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use toasty::schema::db;

use onrush_core::{Context, Error, Result};

use crate::repo::{Repo, SqlBackend, first_string, index_column_names, index_satisfied};
use crate::resource::{Constraint, FieldType, RelKind, ResourceSchema};

/// The ledger table migrations are recorded in.
const LEDGER: &str = "schema_migrations";

/// The SQL that creates the ledger. The `checksum` column is nullable: a ledger from 0.36 or
/// older has none, and [`ensure_ledger`] adds it in place.
const LEDGER_DDL: &str = "CREATE TABLE IF NOT EXISTS schema_migrations \
     (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL, checksum TEXT)";

/// The checksum of a migration file: the SHA-256 of its text, as lowercase hex, with `\r\n`
/// and a lone `\r` read as `\n`. A checkout with other line endings keeps the same checksum.
fn file_checksum(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    Sha256::digest(normalized.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Create the ledger if it is missing and add the `checksum` column if the ledger lacks it
/// (a ledger from 0.36 or older). Callers hold the migration lock.
async fn ensure_ledger(
    repo: &Repo,
    conn: toasty::db::Connection,
) -> Result<toasty::db::Connection> {
    let (conn, ensure) = exec_shielded(conn, LEDGER_DDL.to_string()).await;
    // `exec_shielded` reports its failure as a plain `String` (not a `std::error::Error`),
    // so `Context` doesn't apply here: build the internal error directly.
    ensure.map_err(|e| Error::internal(format!("could not create `{LEDGER}`: {e}")))?;
    let mut conn = conn.expect("connection survives a successful statement");
    if ledger_has_checksum(repo, &mut conn).await? {
        return Ok(conn);
    }
    let (conn, added) = exec_shielded(
        conn,
        format!("ALTER TABLE {LEDGER} ADD COLUMN checksum TEXT"),
    )
    .await;
    added.map_err(|e| {
        Error::internal(format!(
            "could not add the `checksum` column to `{LEDGER}`: {e}"
        ))
    })?;
    Ok(conn.expect("connection survives a successful statement"))
}

/// Whether the ledger has the `checksum` column. The ledger must exist.
async fn ledger_has_checksum(repo: &Repo, conn: &mut toasty::db::Connection) -> Result<bool> {
    let sql = match sql_backend(repo)? {
        SqlBackend::Sqlite => "SELECT name FROM pragma_table_info('schema_migrations')",
        SqlBackend::Postgres => {
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = 'schema_migrations'"
        }
    };
    let rows = toasty::sql::query(sql)
        .column_types([toasty::stmt::Type::String])
        .exec(conn)
        .await
        .with_context(|| format!("could not read the columns of `{LEDGER}`"))?;
    Ok(rows
        .into_iter()
        .filter_map(first_string)
        .any(|c| c == "checksum"))
}

/// The recorded checksum of each applied version. `None` is a row with no checksum (an old
/// ledger). Reads only the version when the ledger has no `checksum` column yet.
async fn ledger_checksums(
    repo: &Repo,
    conn: &mut toasty::db::Connection,
) -> Result<BTreeMap<String, Option<String>>> {
    if !ledger_has_checksum(repo, conn).await? {
        return Ok(applied_versions(conn)
            .await?
            .into_iter()
            .map(|v| (v, None))
            .collect());
    }
    // `COALESCE`: the driver decodes a NULL text column as an error on some backends.
    let rows = toasty::sql::query(format!(
        "SELECT version, COALESCE(checksum, '') FROM {LEDGER}"
    ))
    .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
    .exec(conn)
    .await
    .with_context(|| format!("could not read `{LEDGER}`"))?;
    let mut out = BTreeMap::new();
    for row in rows {
        if let toasty::stmt::Value::Record(record) = row {
            let mut cells = record.into_iter();
            if let (Some(toasty::stmt::Value::String(version)), Some(sum)) =
                (cells.next(), cells.next())
            {
                let sum = match sum {
                    toasty::stmt::Value::String(sum) if !sum.is_empty() => Some(sum),
                    _ => None,
                };
                out.insert(version, sum);
            }
        }
    }
    Ok(out)
}

/// The SQL that records `checksum` for a version whose row has none (placeholders: checksum, version).
fn ledger_fill_sql(repo: &Repo) -> String {
    match repo.sql_backend() {
        Ok(SqlBackend::Postgres) => {
            format!("UPDATE {LEDGER} SET checksum = $1 WHERE version = $2 AND checksum IS NULL")
        }
        _ => format!("UPDATE {LEDGER} SET checksum = ?1 WHERE version = ?2 AND checksum IS NULL"),
    }
}

/// Build the error of a refusal of a `rush db` command: the user asked for something that
/// onrush cannot do, or the database is not in the state that the command needs. The text
/// holds the advice. It is not a bug of onrush ([`Error::refusal`]), so [`cli_message`] prints
/// it without the `internal error:` label. On the wire it is an [`Error::Internal`]; only the
/// command line tells it apart.
pub(crate) fn refuse(message: impl std::fmt::Display) -> Error {
    Error::refusal(message)
}

/// The text that a `db` command prints for `error` ([`Error::cli_line`]). A refusal prints as its
/// plain advice, with its context. A bug keeps the `internal error:` label, so the label means
/// "report this".
pub fn cli_message(error: &Error) -> String {
    error.cli_line()
}

/// The first line of a migration file that [`migrate`] runs **outside** its per-file
/// transaction (and of a down file that [`rollback`] runs so). The runner records the ledger
/// row after the last statement succeeds. A file like this runs `PRAGMA foreign_keys = OFF`
/// (which SQLite ignores inside a transaction) or `CREATE INDEX CONCURRENTLY` (which
/// PostgreSQL refuses inside one). Such a file that fails part-way is **not** rolled back as a
/// whole: see the migrations chapter.
pub const NO_TRANSACTION_MARKER: &str = "-- rush:no-transaction";

/// Whether `text` runs outside a transaction: its first line is [`NO_TRANSACTION_MARKER`].
fn runs_outside_transaction(text: &str) -> bool {
    text.lines().next().map(str::trim) == Some(NO_TRANSACTION_MARKER)
}

/// The comment marker that flags a down file as not (yet) reversible. A down file
/// containing a line that starts with this (after leading whitespace) is refused by
/// [`rollback`] until a human resolves the note — better a loud stop than a silent
/// half-undo.
pub const IRREVERSIBLE_MARKER: &str = "-- irreversible:";

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// Pending schema changes for one table, produced by [`diff`].
#[derive(Debug, Clone)]
pub struct TableChanges {
    /// The table name.
    pub table: String,
    /// Executable statements (a `CREATE TABLE` with its indexes, or `ADD COLUMN`s,
    /// `CREATE INDEX`es and — on PostgreSQL — `ALTER COLUMN … DROP/SET NOT NULL`s),
    /// in order, without trailing semicolons.
    pub statements: Vec<String>,
    /// Commented lines for a human: destructive suggestions (`-- ALTER TABLE … DROP
    /// COLUMN …`) with their `-- review:` notes, and the `-- review:` notes that go
    /// with a nullability change (the `SET NOT NULL` warning on PostgreSQL; the whole
    /// rebuild instructions on SQLite, which has no `ALTER COLUMN`). One line per
    /// entry, never executed unless a human uncomments them in the written file.
    pub review: Vec<String>,
    /// On SQLite, a table that lacks a `FOREIGN KEY` that a model declares cannot get it
    /// with `ALTER TABLE`, so the plan rebuilds the table (see [`TableRebuild`]). `None`
    /// for every other change and for PostgreSQL.
    pub rebuild: Option<TableRebuild>,
    /// PostgreSQL: the statements that put back the foreign keys that `statements` drop to
    /// change their `ON DELETE` action (a key whose column went from nullable to required, or
    /// the reverse). The down file runs them after it drops the new keys. Empty otherwise.
    pub restore_keys: Vec<String>,
}

/// The SQLite table rebuild that gives an existing table the `FOREIGN KEY`s and the NULL-ability
/// that the models declare (SQLite has no `ALTER` for either): the 12 steps of
/// the SQLite documentation, without the ones that the file wrapper does for the whole plan
/// (`PRAGMA foreign_keys`, the transaction, `PRAGMA foreign_key_check`). A plan with a rebuild
/// runs outside the transaction of `migrate`: the file starts with
/// [`NO_TRANSACTION_MARKER`] and holds its own `BEGIN` and `COMMIT`.
#[derive(Debug, Clone)]
pub struct TableRebuild {
    /// Create the new table with the keys, copy the rows, drop the old table, rename the new
    /// one, create the indexes again. Without trailing semicolons.
    pub up: Vec<String>,
    /// The same steps back to the table as it was (its own `CREATE TABLE`, read from
    /// `sqlite_master`, and its old indexes), so a rollback leaves the table as it found it.
    pub down: Vec<String>,
}

/// Everything [`diff`] found: per-table changes that would bring the live database
/// in line with the registered models. Render it with [`to_sql`](Self::to_sql)
/// (what [`write_migration`] writes) or [`summary`](Self::summary) (one line per
/// table, for humans).
#[derive(Debug, Clone)]
pub struct MigrationPlan {
    /// The changed tables, in model declaration order.
    pub tables: Vec<TableChanges>,
    /// The SQL dialect the statements were written for (`"sqlite"` or `"postgres"`).
    /// [`write_migration`] records it in the file header, and [`migrate`] refuses a
    /// file written for another dialect. `None` (a hand-built plan) writes no header.
    pub dialect: Option<&'static str>,
}

impl MigrationPlan {
    /// `true` when the live schema already matches the models — nothing to write.
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The SQL body of the plan: executable statements terminated with `;`, plus
    /// the commented review suggestions, grouped per table.
    pub fn to_sql(&self) -> String {
        let mut out = String::new();
        for t in &self.tables {
            let _ = writeln!(out, "-- table `{}`", t.table);
            for stmt in &t.statements {
                let _ = writeln!(out, "{stmt};");
            }
            if let Some(rebuild) = &t.rebuild {
                let _ = writeln!(out, "-- rebuild `{}` to match the models", t.table);
                for stmt in &rebuild.up {
                    // A comment (the backfill recipe) stays a comment.
                    if stmt.starts_with("--") {
                        let _ = writeln!(out, "{stmt}");
                    } else {
                        let _ = writeln!(out, "{stmt};");
                    }
                }
            }
            for line in &t.review {
                let _ = writeln!(out, "{line}");
            }
            out.push('\n');
        }
        if self.runs_outside_transaction() {
            wrap_rebuild(&out)
        } else {
            out
        }
    }

    /// Whether the plan holds a table rebuild. Its file starts with [`NO_TRANSACTION_MARKER`],
    /// so `migrate` runs it outside its own transaction: SQLite ignores
    /// `PRAGMA foreign_keys = OFF` inside one.
    pub fn runs_outside_transaction(&self) -> bool {
        self.tables.iter().any(|t| t.rebuild.is_some())
    }

    /// The SQL body of the paired **down** file: the reverse of every executable
    /// statement, tables in reverse order. A `CREATE TABLE` (with its indexes)
    /// reverses to one `DROP TABLE`; an `ADD COLUMN` reverses to a `DROP COLUMN`
    /// (added columns in reverse order); a `CREATE [UNIQUE] INDEX` on an existing
    /// table reverses to a `DROP INDEX`; an `ALTER COLUMN … DROP NOT NULL` reverses to
    /// `SET NOT NULL` (and vice versa) — the `SET NOT NULL` carrying its own `-- review:`
    /// note, since it fails if rows gained NULLs since the up file ran. Commented
    /// `-- review:` suggestions in the up file execute nothing, so there is nothing to
    /// reverse. A statement with no
    /// clean reverse becomes a commented [`-- irreversible:`](IRREVERSIBLE_MARKER)
    /// note, which marks the whole file: [`rollback`] refuses it until a human
    /// resolves the note.
    pub fn to_down_sql(&self) -> String {
        let mut out = String::new();
        for t in self.tables.iter().rev() {
            let _ = writeln!(out, "-- table `{}`", t.table);
            if let Some(rebuild) = &t.rebuild {
                // The table goes back to what it was: this also removes the columns and the
                // indexes that the up file added to it.
                let _ = writeln!(out, "-- restore `{}` as it was", t.table);
                for stmt in &rebuild.down {
                    if stmt.starts_with(IRREVERSIBLE_MARKER) {
                        let _ = writeln!(out, "{stmt}");
                    } else {
                        let _ = writeln!(out, "{stmt};");
                    }
                }
            } else if t.statements.is_empty() {
                let _ = writeln!(
                    out,
                    "-- nothing to reverse: the up entry for `{}` is review comments only",
                    t.table
                );
            } else if t.statements.iter().any(|s| s.starts_with("CREATE TABLE")) {
                // The up file created the whole table; dropping it takes the
                // secondary indexes (and any added columns) with it. A key that
                // closes a cycle belongs to another table: drop it first, or the
                // other table would still depend on this one.
                for stmt in t.statements.iter().rev() {
                    if let Some((table, name)) = added_constraint(stmt) {
                        let _ =
                            writeln!(out, "ALTER TABLE \"{table}\" DROP CONSTRAINT \"{name}\";");
                    }
                }
                let _ = writeln!(out, "DROP TABLE \"{}\";", t.table);
            } else {
                for stmt in t.statements.iter().rev() {
                    if validated_constraint(stmt) || dropped_constraint(stmt) {
                        // The drop of the constraint, from its add, covers a validate. A drop
                        // is put back by `restore_keys` below.
                    } else if let Some((table, name)) = added_constraint(stmt) {
                        let _ =
                            writeln!(out, "ALTER TABLE \"{table}\" DROP CONSTRAINT \"{name}\";");
                    } else if let Some(column) = added_column(&t.table, stmt) {
                        let _ =
                            writeln!(out, "ALTER TABLE \"{}\" DROP COLUMN \"{column}\";", t.table);
                    } else if let Some(reverse) = reversed_nullability(&t.table, stmt) {
                        let _ = writeln!(out, "{reverse};");
                        if reverse.ends_with(" SET NOT NULL") {
                            for note in set_not_null_down_review(&t.table, &reverse) {
                                let _ = writeln!(out, "{note}");
                            }
                        }
                    } else if is_null_backfill(stmt) {
                        // The backfill of a column that became NOT NULL. The rows keep the
                        // value; the reverse of `SET NOT NULL` needs no undo of the data.
                    } else if let Some(index) = created_index(stmt) {
                        let _ = writeln!(out, "DROP INDEX \"{index}\";");
                    } else {
                        let _ = writeln!(out, "{IRREVERSIBLE_MARKER} no clean reverse for: {stmt}");
                    }
                }
                for stmt in &t.restore_keys {
                    let _ = writeln!(out, "{stmt};");
                }
            }
            out.push('\n');
        }
        if self.runs_outside_transaction() {
            wrap_rebuild(&out)
        } else {
            out
        }
    }

    /// A one-line-per-table human summary, e.g.
    /// `posts: 2 column adds, 1 index add (+ commented drops to review)`; a
    /// nullability change reads `posts: 1 nullability change (+ review notes)`.
    pub fn summary(&self) -> String {
        self.tables
            .iter()
            .map(|t| {
                let kind = if t.rebuild.is_some() {
                    "table rebuild (keys, NULL-ability)".to_string()
                } else if t.statements.iter().any(|s| s.starts_with("CREATE TABLE")) {
                    "create table".to_string()
                } else {
                    let nulls = t
                        .statements
                        .iter()
                        .filter(|s| s.contains("\" ALTER COLUMN \""))
                        .count();
                    let fks = t
                        .statements
                        .iter()
                        .filter(|s| added_constraint(s).is_some())
                        .count();
                    let validates = t
                        .statements
                        .iter()
                        .filter(|s| validated_constraint(s))
                        .count();
                    let drops = t
                        .statements
                        .iter()
                        .filter(|s| dropped_constraint(s))
                        .count();
                    let adds = t
                        .statements
                        .iter()
                        .filter(|s| s.starts_with("ALTER TABLE"))
                        .count()
                        - nulls
                        - fks
                        - validates
                        - drops;
                    // A backfill `UPDATE` is part of a nullability change.
                    let updates = t.statements.iter().filter(|s| is_null_backfill(s)).count();
                    let indexes =
                        t.statements.len() - adds - nulls - fks - validates - drops - updates;
                    let mut parts = Vec::new();
                    if adds > 0 {
                        parts.push(format!("{adds} column add{}", plural(adds)));
                    }
                    if nulls > 0 {
                        parts.push(format!("{nulls} nullability change{}", plural(nulls)));
                    }
                    if fks > 0 {
                        let what = if drops > 0 { "change" } else { "add" };
                        parts.push(format!("{fks} foreign key {what}{}", plural(fks)));
                    }
                    if indexes > 0 {
                        parts.push(format!("{indexes} index add{}", plural(indexes)));
                    }
                    if parts.is_empty() {
                        "review comments only".to_string()
                    } else {
                        parts.join(", ")
                    }
                };
                let drops = t
                    .review
                    .iter()
                    .filter(|l| l.starts_with("-- ALTER"))
                    .count();
                // The review lines beyond the ones the drop blocks carry are nullability
                // notes (a PostgreSQL `SET NOT NULL` warning, SQLite's rebuild steps).
                let notes = t
                    .review
                    .iter()
                    .filter(|l| l.starts_with("-- review:"))
                    .count()
                    > drops * DROP_REVIEW_NOTE_LINES;
                let review = match (drops > 0, notes) {
                    (true, true) => " (+ commented drops and review notes to review)",
                    (true, false) => " (+ commented drops to review)",
                    (false, true) => " (+ review notes)",
                    (false, false) => "",
                };
                format!("  {}: {kind}{review}", t.table)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

// ---------------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------------

/// Compare the registered models against the live database catalog and plan the
/// statements that would close the gap. Read-only — nothing is executed or written.
///
/// Unsupported backends (anything but SQLite/Postgres) are an explicit error.
pub async fn diff(repo: &Repo) -> Result<MigrationPlan> {
    let backend = sql_backend(repo)?;
    let catalog = repo.live_catalog().await?;
    let mut tables = Vec::new();
    let keys = repo.declared_foreign_keys();

    // The whole table is missing → the `CREATE TABLE` (+ indexes + `FOREIGN KEY`s) that
    // `sync_schema` runs. These groups come first, parents before children, so a key
    // that an existing table gains can point at a table created in the same plan.
    let missing: Vec<&db::Table> = repo
        .db()
        .schema()
        .db
        .tables
        .iter()
        .filter(|t| !catalog.columns.contains_key(&t.name))
        .collect();
    for (table, statements) in create_groups(repo, backend, &missing, &catalog.tables)? {
        tables.push(TableChanges {
            table,
            statements,
            review: Vec::new(),
            rebuild: None,
            restore_keys: Vec::new(),
        });
    }

    // The tables of the extensions that the database lacks (an app that turned a feature on).
    tables.extend(framework_changes(backend, &catalog.tables));

    for table in &repo.db().schema().db.tables {
        match catalog.columns.get(&table.name) {
            None => {}
            // The table exists → add model columns and secondary indexes the
            // database lacks, and flag database columns no model declares (as
            // comments — destructive).
            Some(live_cols) => {
                let mut statements = Vec::new();
                let mut review = Vec::new();
                // Keys that a new column carries in its own `ADD COLUMN` (SQLite).
                let mut added_keys: Vec<&crate::foreign_keys::ForeignKey> = Vec::new();
                for column in &table.columns {
                    if !live_cols.iter().any(|c| c == &column.name) {
                        let AddedColumn {
                            sql: mut statement,
                            notes: note,
                            forced_nullable,
                        } = add_column_sql(repo, backend, &table.name, column)?;
                        // SQLite cannot add a constraint to a table, but it takes a key in
                        // `ADD COLUMN` when the column is nullable and has no default. The key
                        // then exists with no table rebuild.
                        if backend == SqlBackend::Sqlite
                            && (column.nullable || forced_nullable)
                            && !statement.contains(" DEFAULT ")
                            && let Some((key, clause)) = keys
                                .iter()
                                .filter(|k| {
                                    k.table == table.name
                                        && k.columns.len() == 1
                                        && k.columns[0] == column.name
                                })
                                .find_map(|k| {
                                    let clause = if forced_nullable {
                                        k.add_column_clause_for_nullable_column()
                                    } else {
                                        k.add_column_clause()
                                    };
                                    Some((k, clause?))
                                })
                        {
                            statement = format!("{statement} {clause}");
                            added_keys.push(key);
                        }
                        statements.push(statement);
                        review.extend(note);
                    }
                }
                // A `#[unique]` (or any index) added after the table was created:
                // matched by column list + uniqueness rather than name, so a
                // hand-named live index still counts. Emitted after the column
                // adds — an index over a just-added column needs it in place.
                for index in &table.indices {
                    if index.primary_key {
                        continue;
                    }
                    let columns = index_column_names(table, index);
                    if !index_satisfied(catalog.indexes.get(&table.name), &columns, index.unique) {
                        statements.push(create_index_sql(&table.name, index, &columns));
                    }
                }
                // Nullability drift on columns that exist: `T` <-> `Option<T>` after the
                // table was created. PostgreSQL gets the ALTER; SQLite cannot alter a
                // column's constraint, so it rebuilds the table.
                let mut rebuild_reasons = false;
                let mut tighten: Vec<&str> = Vec::new();
                for column in &table.columns {
                    let Some(live_nullable) = catalog
                        .column_nullable
                        .get(&table.name)
                        .and_then(|flags| flags.get(&column.name))
                        .copied()
                    else {
                        continue;
                    };
                    if !crate::repo::nullability_drifts(table, column, live_nullable) {
                        continue;
                    }
                    let (stmt, notes) =
                        nullability_change(backend, &table.name, &column.name, column.nullable);
                    // The model declares `#[rush(default = ..)]`: the rows that hold NULL get
                    // it first, as `ADD COLUMN` and the catch-up do. (SQLite does this in
                    // the rebuild.)
                    if backend == SqlBackend::Postgres
                        && !column.nullable
                        && let Some(declared) =
                            crate::aggregate::declared_default(repo.db(), &table.name, &column.name)
                    {
                        statements.push(format!(
                            "UPDATE {} SET {} = {} WHERE {} IS NULL",
                            quote_ident(&table.name),
                            quote_ident(&column.name),
                            default_literal(backend, declared),
                            quote_ident(&column.name)
                        ));
                    }
                    statements.extend(stmt);
                    review.extend(notes);
                    if backend == SqlBackend::Sqlite {
                        rebuild_reasons = true;
                        if !column.nullable {
                            tighten.push(&column.name);
                        }
                    }
                }
                // A `belongs_to` the database does not guard yet (declared after the
                // table was created, or the table predates the constraints), or guards with
                // another `ON DELETE` action (the column went from nullable to required, or
                // the reverse).
                let live_keys = catalog.foreign_keys.get(&table.name);
                let mut unkeyed: Vec<&crate::foreign_keys::ForeignKey> = Vec::new();
                let mut restore_keys = Vec::new();
                for key in keys.iter().filter(|k| k.table == table.name) {
                    if added_keys.contains(&key) {
                        continue;
                    }
                    let live = live_keys.and_then(|live| live.iter().find(|l| key.matches(l)));
                    match live {
                        Some(live) if key.action_matches(live) => continue,
                        Some(live) => {
                            let change = change_foreign_key_action(backend, key, live);
                            statements.extend(change.statements);
                            restore_keys.extend(change.restore);
                            review.extend(change.notes);
                            rebuild_reasons |= backend == SqlBackend::Sqlite;
                        }
                        None => {
                            let (stmts, notes) = add_foreign_key(backend, key);
                            statements.extend(stmts);
                            review.extend(notes);
                            unkeyed.push(key);
                        }
                    }
                }
                // SQLite: the table is rebuilt with its keys and its NOT NULL columns, unless
                // the rebuild would lose a column that no model declares or a trigger (the
                // review notes then say so).
                let mut rebuild = None;
                if backend == SqlBackend::Sqlite && (!unkeyed.is_empty() || rebuild_reasons) {
                    let extra: Vec<&String> = live_cols
                        .iter()
                        .filter(|c| !table.columns.iter().any(|m| &m.name == *c))
                        .collect();
                    let triggers = sqlite_triggers(repo, &table.name).await?;
                    // Why the plan cannot rebuild the table, if it cannot.
                    let mut blocked = Vec::new();
                    if !triggers.is_empty() {
                        // `DROP TABLE` drops the triggers of the table, and the file runner
                        // cannot run a trigger body (it splits statements at `;`).
                        blocked.push(format!(
                            "-- review: `{}` has triggers ({}), so the plan does not rebuild it: dropping the old table would drop them.",
                            table.name,
                            triggers.join(", ")
                        ));
                        blocked.push(
                            "-- review: Drop them, run `rush db diff` again, and create them again after the rebuild."
                                .to_string(),
                        );
                    } else if !extra.is_empty() {
                        let names: Vec<&str> = extra.iter().map(|c| c.as_str()).collect();
                        blocked.push(format!(
                            "-- review: `{}` has columns that no model declares ({}), so the plan does not rebuild it: the copy would drop them.",
                            table.name,
                            names.join(", ")
                        ));
                        blocked.push(
                            "-- review: Drop them (or declare them), then run `rush db diff` again."
                                .to_string(),
                        );
                    }
                    if blocked.is_empty() {
                        rebuild = Some(sqlite_rebuild(repo, table, live_cols, &tighten).await?);
                    } else {
                        // The notes of each change point at a rebuild that the plan does not have.
                        review.retain(|line| !promises_rebuild(line));
                        review.extend(blocked);
                    }
                }
                let declared: BTreeSet<&str> =
                    table.columns.iter().map(|c| c.name.as_str()).collect();
                for live in live_cols {
                    if !declared.contains(live.as_str()) {
                        review.extend(drop_column_review(&table.name, live));
                    }
                }
                if !statements.is_empty() || !review.is_empty() || rebuild.is_some() {
                    tables.push(TableChanges {
                        table: table.name.clone(),
                        statements,
                        review,
                        rebuild,
                        restore_keys,
                    });
                }
            }
        }
    }
    Ok(MigrationPlan {
        tables,
        dialect: Some(dialect_name(backend)),
    })
}

/// [`diff`] for the app that has migration files in `dir`: the same plan, plus the extension
/// tables (see [`crate::FrameworkTable`]) that no file of `dir` creates. An app that adopted
/// migrations before its extension tables were part of them has the tables in its database
/// (the boot call made them) but not in its files, so a database that is built from the files
/// alone, such as a new server or a test database, would lack them. The added statements are
/// `IF NOT EXISTS`, so the file runs on a database that has the table too. This is what
/// `rush db diff` writes.
pub async fn diff_for_dir(repo: &Repo, dir: &Path) -> Result<MigrationPlan> {
    let mut plan = diff(repo).await?;
    let backend = sql_backend(repo)?;
    let mut in_files = BTreeSet::new();
    for (_, path) in migration_files(dir)? {
        if let Ok(text) = std::fs::read_to_string(&path) {
            in_files.extend(created_tables(&text));
        }
    }
    // The tables that the plan creates already, and the tables that a file creates.
    let planned: BTreeSet<String> = plan.tables.iter().map(|t| t.table.clone()).collect();
    let known: BTreeSet<String> = planned.union(&in_files).cloned().collect();
    plan.tables.extend(framework_changes(backend, &known));
    Ok(plan)
}

/// The plan that creates **every** registered table from nothing: the first,
/// *baseline* migration of an app that adopts managed migrations. It does not read
/// the live catalog, so it is the same on a fresh database and on one that
/// `sync_schema` filled. Statements are the exact `CREATE TABLE` and `CREATE INDEX`
/// statements `sync_schema` runs.
pub fn baseline_plan(repo: &Repo) -> Result<MigrationPlan> {
    let backend = sql_backend(repo)?;
    let tables: Vec<&db::Table> = repo.db().schema().db.tables.iter().collect();
    let mut tables: Vec<TableChanges> = create_groups(repo, backend, &tables, &BTreeSet::new())?
        .into_iter()
        .map(|(table, statements)| TableChanges {
            table,
            statements,
            review: Vec::new(),
            rebuild: None,
            restore_keys: Vec::new(),
        })
        .collect();
    // The tables of the extensions (`onrush_jobs`, the idempotency keys) come after the models.
    tables.extend(framework_changes(backend, &BTreeSet::new()));
    Ok(MigrationPlan {
        tables,
        dialect: Some(dialect_name(backend)),
    })
}

/// The `CREATE TABLE` groups for `tables`, parents before children, each with its
/// indexes and its `FOREIGN KEY` clauses (one per `belongs_to`). `existing` names the
/// tables the database already has.
///
/// SQLite takes every key inline. PostgreSQL takes a key inline when its parent exists
/// already, comes earlier, or is the table itself. A key that closes a cycle becomes an
/// `ALTER TABLE … ADD CONSTRAINT` in the group of the later table of the pair.
pub(crate) fn create_groups(
    repo: &Repo,
    backend: SqlBackend,
    tables: &[&db::Table],
    existing: &BTreeSet<String>,
) -> Result<Vec<(String, Vec<String>)>> {
    use crate::foreign_keys as fks;
    let keys = repo.declared_foreign_keys();
    let order = fks::creation_order(tables, &keys);
    let placement = fks::place(backend, &order, existing, &keys);
    let mut groups = Vec::new();
    for name in &order {
        let Some(table) = tables.iter().find(|t| &t.name == name) else {
            continue;
        };
        let mut statements = create_table_sql(repo, table)?;
        if let Some(inline) = placement.inline.get(name) {
            fks::inline_into_create(&mut statements, inline);
        }
        for key in placement.after.get(name).into_iter().flatten() {
            statements.push(key.add_valid_sql());
        }
        groups.push((name.clone(), statements));
    }
    Ok(groups)
}

/// The `CREATE` statements of the extension tables (see [`crate::FrameworkTable`]) that are not
/// in `existing`, as plan entries.
fn framework_changes(backend: SqlBackend, existing: &BTreeSet<String>) -> Vec<TableChanges> {
    crate::framework_tables()
        .into_iter()
        .filter(|t| !existing.contains(t.name))
        .filter_map(|t| {
            let statements = (t.statements)(backend);
            (!statements.is_empty()).then(|| TableChanges {
                table: t.name.to_string(),
                statements,
                review: Vec::new(),
                rebuild: None,
                restore_keys: Vec::new(),
            })
        })
        .collect()
}

/// The dialect tag that a migration file records (`-- dialect: sqlite`).
fn dialect_name(backend: SqlBackend) -> &'static str {
    match backend {
        SqlBackend::Postgres => "postgres",
        _ => "sqlite",
    }
}

/// The `CREATE TABLE` (and secondary `CREATE INDEX`) statements Toasty would run
/// for `table`, via Toasty's own migration generator: diff an **empty** schema
/// against a single-table schema and let the active driver serialize the result —
/// so the SQL is identical to what `sync_schema` would have created, per backend.
/// Also used by `sync_schema` itself, to create the tables Toasty's push never
/// reached (it stops at the first table that already exists).
pub(crate) fn create_table_sql(repo: &Repo, table: &db::Table) -> Result<Vec<String>> {
    let single = single_table_schema(table);
    let previous = db::Schema::default();
    let hints = toasty::schema::diff::RenameHints::default();
    let generated = toasty::migration::generate(repo.db().capability(), &previous, &single, &hints)
        .ok_or_else(|| {
            Error::internal(format!(
                "Toasty generated no statements for missing table `{}`",
                table.name
            ))
        })?;
    Ok(generated
        .migration
        .statements()
        .iter()
        // PostgreSQL hands the `CREATE TABLE` and its indexes over as one string.
        .flat_map(|s| split_statements(s))
        .map(|s| s.trim().trim_end_matches(';').trim_end().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// Clone `table` into a standalone one-table [`db::Schema`], re-normalizing every
/// embedded id (they index positionally into the owning schema) to table 0 — so
/// Toasty's diff/serializer lookups resolve against the standalone schema.
fn single_table_schema(table: &db::Table) -> db::Schema {
    let mut t = table.clone();
    let tid = db::TableId(0);
    t.id = tid;
    for c in &mut t.columns {
        c.id.table = tid;
    }
    for pk in &mut t.primary_key.columns {
        pk.table = tid;
    }
    t.primary_key.index.table = tid;
    for ix in &mut t.indices {
        ix.id.table = tid;
        ix.on = tid;
        for ic in &mut ix.columns {
            ic.column.table = tid;
        }
    }
    db::Schema { tables: vec![t] }
}

/// One `CREATE [UNIQUE] INDEX` statement (no trailing `;`) for a declared
/// secondary index an existing table lacks, rendered exactly as Toasty's own
/// serializer would emit it for a fresh table — the same statement shape on both
/// supported backends.
fn create_index_sql(table: &str, index: &db::Index, columns: &[String]) -> String {
    let columns = columns
        .iter()
        .zip(&index.columns)
        .map(|(name, ic)| match ic.op {
            // `stmt::Direction` isn't re-exported by toasty 0.12, so the sort
            // direction (explicit `#[index]` sorts only — `#[unique]` is `Eq`)
            // is mapped through its Debug names, `Asc`/`Desc`.
            db::IndexOp::Sort(direction) => {
                let direction = match format!("{direction:?}").as_str() {
                    "Desc" => "DESC",
                    _ => "ASC",
                };
                format!("\"{name}\" {direction}")
            }
            db::IndexOp::Eq => format!("\"{name}\""),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let unique = if index.unique { "UNIQUE " } else { "" };
    format!(
        "CREATE {unique}INDEX \"{}\" ON \"{table}\" ({columns})",
        index.name
    )
}

/// One `ADD COLUMN` of the plan: the statement and the review lines that go with it.
struct AddedColumn {
    /// `ALTER TABLE … ADD COLUMN …`, no trailing `;`.
    sql: String,
    /// `-- review:` lines (and the commented statements that they name).
    notes: Vec<String>,
    /// The model says NOT NULL, but the plan adds the column nullable (a uuid has no
    /// backfill value). The next `rush db diff` makes it NOT NULL.
    forced_nullable: bool,
}

/// One `ALTER TABLE … ADD COLUMN` statement (no trailing `;`). A non-nullable
/// column gets `NOT NULL DEFAULT <type-appropriate constant>` so the statement
/// succeeds on a table that already has rows (existing rows are backfilled with
/// the default). A NOT NULL uuid column has no such constant (onrush mints uuids when it
/// inserts a row), so it is added nullable, with the steps that finish it as review lines.
fn add_column_sql(
    repo: &Repo,
    backend: SqlBackend,
    table: &str,
    column: &db::Column,
) -> Result<AddedColumn> {
    let ty = render_type(backend, table, &column.name, &column.storage_ty)?;
    let mut sql = format!(
        "ALTER TABLE \"{table}\" ADD COLUMN \"{}\" {ty}",
        column.name
    );
    let added = |sql: String, notes: Vec<String>| AddedColumn {
        sql,
        notes,
        forced_nullable: false,
    };
    // A declared default is the value of every existing row, nullable column or not.
    if let Some(declared) = crate::aggregate::declared_default(repo.db(), table, &column.name) {
        let literal = default_literal(backend, declared);
        let not_null = if column.nullable { "" } else { " NOT NULL" };
        let _ = write!(sql, "{not_null} DEFAULT {literal}");
        return Ok(added(sql, Vec::new()));
    }
    if !column.nullable {
        // By the model field's type, not its storage: a `Uuid` stored as text has a
        // `''` default that is not a uuid and would break every read of the table.
        if crate::aggregate::is_uuid_model_column(repo.db(), table, &column.name) {
            return Ok(AddedColumn {
                sql,
                notes: uuid_backfill_notes(repo, backend, table, column),
                forced_nullable: true,
            });
        }
        // A decimal is TEXT on SQLite, so the text default `''` would not parse on read.
        let default = if crate::aggregate::is_decimal_model_column(repo.db(), table, &column.name) {
            match backend {
                SqlBackend::Sqlite => "'0'",
                SqlBackend::Postgres => "0",
            }
        } else {
            default_for(backend, table, &column.name, &column.storage_ty)?
        };
        let _ = write!(sql, " NOT NULL DEFAULT {default}");
        // No declared default: the existing rows get a zero value. Say so, because a `false`
        // or `0` can hide rows (a flag that filters a list) without any error.
        let note = format!(
            "{BACKFILL_NOTE} `{table}.{}` is NOT NULL with no declared default, so every existing row \
             gets `{default}`. Declare `#[rush(default = ..)]` on the field (then `db diff` writes \
             that value), or UPDATE the rows after this migration.",
            column.name
        );
        return Ok(added(sql, vec![note]));
    }
    Ok(added(sql, Vec::new()))
}

/// Starts a review line that names a column which an `ADD COLUMN` fills with a zero value for
/// the rows that exist. [`backfill_notes`] reads these lines back.
const BACKFILL_NOTE: &str = "-- review: backfill:";

/// The human sentences for the columns that the plan fills with a zero value for existing rows.
/// `rush db baseline --catch-up` and `db mark-applied --catch-up` print them, because the file
/// that holds the review lines is not the one that they run.
pub fn backfill_notes(plan: &MigrationPlan) -> Vec<String> {
    plan.tables
        .iter()
        .flat_map(|t| &t.review)
        .filter_map(|l| l.strip_prefix(BACKFILL_NOTE))
        .map(|note| format!("backfill:{note}"))
        .collect()
}

/// The SQL column type for `storage_ty` on `backend`, mirroring Toasty's own
/// serializer so an added column matches what a fresh `CREATE TABLE` would use.
/// Types outside the scalar set onrush resources declare are an explicit error.
fn render_type(
    backend: SqlBackend,
    table: &str,
    column: &str,
    storage_ty: &db::Type,
) -> Result<String> {
    let ty = match storage_ty {
        db::Type::Boolean => "BOOLEAN".to_string(),
        // Toasty's SQLite serializer spells every signed width `INTEGER` (SQLite has one integer
        // type, and only `INTEGER` takes `PRIMARY KEY`), so an added column must too: a
        // `BIGINT` here would make `ADD COLUMN` and `CREATE TABLE` disagree on the same `i64`.
        db::Type::Integer(_) if backend == SqlBackend::Sqlite => "INTEGER".to_string(),
        db::Type::Integer(1..=2) => "SMALLINT".to_string(),
        db::Type::Integer(3..=4) => "INTEGER".to_string(),
        db::Type::Integer(5..=8) => "BIGINT".to_string(),
        db::Type::UnsignedInteger(size) => match backend {
            // SQLite uses INTEGER affinity for every integer width.
            SqlBackend::Sqlite => "INTEGER".to_string(),
            SqlBackend::Postgres => match size {
                1 => "SMALLINT".to_string(),
                2 => "INTEGER".to_string(),
                3..=8 => "BIGINT".to_string(),
                _ => return Err(unrenderable(table, column, storage_ty)),
            },
        },
        db::Type::Float(size) => match backend {
            SqlBackend::Sqlite => "REAL".to_string(),
            SqlBackend::Postgres if *size <= 4 => "REAL".to_string(),
            SqlBackend::Postgres => "DOUBLE PRECISION".to_string(),
        },
        db::Type::Text => "TEXT".to_string(),
        // A `Decimal` field on PostgreSQL: an unconstrained native `numeric`.
        db::Type::Numeric(None) if backend == SqlBackend::Postgres => "NUMERIC".to_string(),
        db::Type::VarChar(n) => format!("VARCHAR({n})"),
        // A `Uuid` field: 16 bytes on SQLite, a native uuid on PostgreSQL (what a fresh
        // `CREATE TABLE` uses). Only a nullable column gets here: see `default_for`.
        db::Type::Blob if backend == SqlBackend::Sqlite => "BLOB".to_string(),
        db::Type::Uuid if backend == SqlBackend::Postgres => "UUID".to_string(),
        _ => return Err(unrenderable(table, column, storage_ty)),
    };
    Ok(ty)
}

/// The SQL literal of a declared `#[rush(default = ..)]` for `storage_ty` on `backend`.
/// Text is single-quoted with `'` doubled. A `Decimal` is `'19.99'` on SQLite (its text
/// column) and a bare `19.99` on PostgreSQL (`numeric`). A `bool` is `1`/`0` on SQLite and
/// `TRUE`/`FALSE` on PostgreSQL.
fn default_literal(backend: SqlBackend, declared: crate::ColumnDefault) -> String {
    use crate::DefaultLit;
    match declared.literal {
        DefaultLit::Bool(b) => match (backend, b) {
            (SqlBackend::Sqlite, true) => "1".to_string(),
            (SqlBackend::Sqlite, false) => "0".to_string(),
            (SqlBackend::Postgres, true) => "TRUE".to_string(),
            (SqlBackend::Postgres, false) => "FALSE".to_string(),
        },
        DefaultLit::Int(n) => n.to_string(),
        DefaultLit::Number(t) => t.to_string(),
        DefaultLit::Text(t) => format!("'{}'", t.replace('\'', "''")),
        DefaultLit::Decimal(t) => match backend {
            SqlBackend::Sqlite => format!("'{t}'"),
            SqlBackend::Postgres => t.to_string(),
        },
    }
}

/// The `DEFAULT` constant used to backfill a non-nullable added column.
fn default_for(
    backend: SqlBackend,
    table: &str,
    column: &str,
    storage_ty: &db::Type,
) -> Result<&'static str> {
    Ok(match storage_ty {
        db::Type::Text | db::Type::VarChar(_) => "''",
        db::Type::Integer(_) | db::Type::UnsignedInteger(_) => "0",
        db::Type::Float(_) => "0.0",
        db::Type::Boolean => match backend {
            // SQLite stores booleans as integers; 0 is the canonical false.
            SqlBackend::Sqlite => "0",
            SqlBackend::Postgres => "FALSE",
        },
        // A NOT NULL `Uuid` model column never gets here (`add_column_sql` answers it with
        // the `Option<Uuid>` hint first); any other bytes column has no constant either.
        _ => return Err(unrenderable(table, column, storage_ty)),
    })
}

/// The table that the foreign key of `table.column` points at, if the model declares one.
fn key_parent(repo: &Repo, table: &str, column: &str) -> Option<String> {
    repo.declared_foreign_keys()
        .iter()
        .find(|k| k.table == table && k.columns.len() == 1 && k.columns[0] == column)
        .map(|k| k.parent.clone())
}

/// The review lines of a NOT NULL uuid column that the plan adds as a nullable one. A uuid has
/// no constant to backfill the rows that exist with: onrush mints one when it inserts a row. A
/// nil uuid is no answer either: a key to another table refuses it. So the plan adds the
/// column, and the person writes the owner into the rows, then runs `rush db diff` again.
fn uuid_backfill_notes(
    repo: &Repo,
    backend: SqlBackend,
    table: &str,
    column: &db::Column,
) -> Vec<String> {
    let name = &column.name;
    let value = match (backend, &column.storage_ty) {
        (SqlBackend::Sqlite, db::Type::Blob) => "x'<32 hex digits of the owner uuid>'",
        _ => "'<uuid of the owner>'",
    };
    let owner = match key_parent(repo, table, name) {
        Some(parent) => format!(
            "The column has a foreign key to `{parent}`, so the owner must be the id of a row of \
             `{parent}` that exists: create that row first (the seed, or the console). The nil \
             uuid fails the key. The id differs between databases: a subquery such as \
             `(SELECT \"id\" FROM \"{parent}\" WHERE …)` fits each one."
        ),
        None => "The nil uuid means nobody.".to_string(),
    };
    vec![
        format!(
            "{BACKFILL_NOTE} `{table}.{name}` is NOT NULL in the model, but onrush mints a uuid only when it \
             inserts a row, so no value fits the rows that exist. The plan adds the column as nullable: \
             the rows that exist hold NULL there."
        ),
        format!(
            "-- review: Step 1: write the owner of those rows in a migration of your own (`rush gen migration backfill_{name}`). {owner}"
        ),
        format!("-- UPDATE \"{table}\" SET \"{name}\" = {value} WHERE \"{name}\" IS NULL;"),
        format!(
            "-- review: Step 2: apply both files (`rush db migrate`). Step 3: run `rush db diff` again. It makes `{table}.{name}` NOT NULL. The app does not boot until step 3 is applied (NULL-ability drift): deploy the three files together."
        ),
    ]
}

/// The SQL type and the nil uuid literal of a NOT NULL uuid column that is added by hand.
fn uuid_backfill(backend: SqlBackend, storage_ty: &db::Type) -> (&'static str, String) {
    let nil = "00000000-0000-0000-0000-000000000000";
    match (backend, storage_ty) {
        (SqlBackend::Sqlite, db::Type::Blob) => ("BLOB", format!("x'{}'", nil.replace('-', ""))),
        (SqlBackend::Postgres, _) => ("UUID", format!("'{nil}'")),
        _ => ("TEXT", format!("'{nil}'")),
    }
}

fn unrenderable(table: &str, column: &str, storage_ty: &db::Type) -> Error {
    refuse(format!(
        "cannot derive a migration for column `{table}.{column}` of type {storage_ty:?} — \
         write this migration by hand (`rush gen migration <name>`)"
    ))
}

/// How many `-- review:` lines [`drop_column_review`] emits per dropped column (the
/// `-- ALTER … DROP COLUMN` line itself is not one) — lets [`MigrationPlan::summary`]
/// tell a drop block's notes from a nullability note.
const DROP_REVIEW_NOTE_LINES: usize = 4;

/// The commented-out review block for a column the database has but no model
/// declares. Destructive, so never emitted as executable SQL: a human uncomments
/// the last line after confirming it isn't a rename in disguise.
fn drop_column_review(table: &str, column: &str) -> Vec<String> {
    // Keep in step with [`DROP_REVIEW_NOTE_LINES`].
    vec![
        format!("-- review: the database has a column `{table}.{column}` that no model declares."),
        "-- review: the differ cannot detect renames — if this column was renamed, write the"
            .to_string(),
        "-- review: rename by hand instead. If it is truly unused, uncomment to drop it"
            .to_string(),
        format!("-- review: (DESTRUCTIVE — the data in `{column}` is lost):"),
        format!("-- ALTER TABLE \"{table}\" DROP COLUMN \"{column}\";"),
    ]
}

/// The plan for a foreign key whose `ON DELETE` action in the database (`live`) differs from the
/// model's: the column went from nullable (`SET NULL`) to required (`NO ACTION`), or the
/// reverse. PostgreSQL drops the constraint and adds it again (`NOT VALID`, then `VALIDATE`);
/// `restore` puts the old one back for the down file. SQLite cannot change a key, so the caller
/// rebuilds the table, and only the notes are returned.
struct KeyActionChange {
    statements: Vec<String>,
    restore: Vec<String>,
    notes: Vec<String>,
}

fn change_foreign_key_action(
    backend: SqlBackend,
    key: &crate::foreign_keys::ForeignKey,
    live: &crate::foreign_keys::LiveForeignKey,
) -> KeyActionChange {
    let (table, column) = (&key.table, key.columns.join("\", \""));
    let old = live.on_delete.as_deref().unwrap_or("an unknown action");
    let mut notes = vec![format!(
        "-- review: the FOREIGN KEY of `{table}.{column}` has ON DELETE {old} in the database but ON DELETE {} in the model.",
        key.on_delete()
    )];
    match backend {
        SqlBackend::Postgres => {
            notes.push(
                "-- review: The plan drops the constraint and adds it again. The VALIDATE step fails while an orphan row exists."
                    .to_string(),
            );
            // The old key, as the database has it, for the down file.
            let name = live.name.clone().unwrap_or_else(|| key.name());
            let clause = key.clause_with(&name, old);
            KeyActionChange {
                statements: vec![key.drop_sql(live), key.add_sql(), key.validate_sql()],
                restore: vec![
                    format!("ALTER TABLE {} ADD {clause} NOT VALID", quote_ident(table)),
                    format!(
                        "ALTER TABLE {} VALIDATE CONSTRAINT {}",
                        quote_ident(table),
                        quote_ident(&name)
                    ),
                ],
                notes,
            }
        }
        SqlBackend::Sqlite => {
            notes.push(
                "-- review: SQLite cannot change a key, so the plan rebuilds the table (see the rebuild above)."
                    .to_string(),
            );
            KeyActionChange {
                statements: Vec::new(),
                restore: Vec::new(),
                notes,
            }
        }
    }
}

/// The plan that adds one foreign key to a table that exists. PostgreSQL adds it
/// `NOT VALID` (a short lock) and validates it in the next statement. SQLite cannot add a
/// constraint to a table, so the plan rebuilds the table (see [`sqlite_rebuild`]); this returns
/// only the review notes for it.
fn add_foreign_key(
    backend: SqlBackend,
    key: &crate::foreign_keys::ForeignKey,
) -> (Vec<String>, Vec<String>) {
    let (table, column) = (&key.table, key.columns.join("\", \""));
    let (parent, parent_column) = (&key.parent, key.parent_columns.join("\", \""));
    let orphans = format!(
        "SELECT c.* FROM \"{table}\" c LEFT JOIN \"{parent}\" p ON c.\"{column}\" = p.\"{parent_column}\" \
         WHERE c.\"{column}\" IS NOT NULL AND p.\"{parent_column}\" IS NULL;"
    );
    let mut notes = vec![format!(
        "-- review: `{table}.{column}` has no FOREIGN KEY to `{parent}.{parent_column}` in the database."
    )];
    match backend {
        SqlBackend::Postgres => {
            notes.push(
                "-- review: The VALIDATE step fails while an orphan row exists. Find the orphans first:"
                    .to_string(),
            );
            notes.push(format!("-- review: {orphans}"));
            (vec![key.add_sql(), key.validate_sql()], notes)
        }
        SqlBackend::Sqlite => {
            notes.push(
                "-- review: SQLite cannot add a constraint to a table, so the plan rebuilds the table (see the rebuild below)."
                    .to_string(),
            );
            notes.push(format!("-- review: Find the orphans first: {orphans}"));
            notes.push(
                "-- review: The rebuild checks every key with PRAGMA foreign_key_check before it commits."
                    .to_string(),
            );
            (Vec::new(), notes)
        }
    }
}

/// The body of a file that runs outside a transaction (see [`NO_TRANSACTION_MARKER`]), wrapped as
/// the SQLite documentation says: keys off (SQLite ignores the pragma inside a transaction),
/// one transaction for all changes, `PRAGMA foreign_key_check` before the commit (the runner
/// fails the file when it finds a violation, and the open transaction is rolled back), then
/// keys on.
fn wrap_rebuild(body: &str) -> String {
    format!(
        "PRAGMA foreign_keys = OFF;\nBEGIN;\n\n{body}PRAGMA foreign_key_check;\nCOMMIT;\nPRAGMA foreign_keys = ON;\n"
    )
}

/// The suffix of the table that a rebuild creates first (`posts__rush_new`).
const REBUILD_NEW: &str = "__rush_new";
/// The suffix of the table that the down file of a rebuild creates (`posts__rush_old`).
const REBUILD_OLD: &str = "__rush_old";

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `sql` (a `CREATE TABLE`) with the name of the table replaced by `new_name`. Handles a quoted
/// or a bare name and `IF NOT EXISTS`. `None` when `sql` is not a `CREATE TABLE` this reads.
fn rename_created_table(sql: &str, new_name: &str) -> Option<String> {
    let upper = sql.to_ascii_uppercase();
    let mut at = upper.find("CREATE TABLE")? + "CREATE TABLE".len();
    let rest = &upper[at..];
    let skipped = rest.len() - rest.trim_start().len();
    at += skipped;
    if upper[at..].starts_with("IF NOT EXISTS") {
        at += "IF NOT EXISTS".len();
        let rest = &upper[at..];
        at += rest.len() - rest.trim_start().len();
    }
    let tail = &sql[at..];
    let end = match tail.chars().next()? {
        '"' => tail[1..].find('"')? + 2,
        '`' => tail[1..].find('`')? + 2,
        '[' => tail.find(']')? + 1,
        _ => tail.find(|c: char| c.is_whitespace() || c == '(')?,
    };
    Some(format!(
        "{}{}{}",
        &sql[..at],
        quote_ident(new_name),
        &tail[end..]
    ))
}

/// The SQLite rebuild of `table`, which exists, to give it the keys that the models declare.
/// The steps follow the SQLite documentation (section "Making Other Kinds Of Table Schema
/// Changes"): create the new table with every key, copy the rows, drop the old table, rename
/// the new one, create the indexes again. `PRAGMA foreign_keys`, the transaction and
/// `PRAGMA foreign_key_check` wrap the whole plan (see [`MigrationPlan::to_sql`]).
///
/// The down side restores the table as it is now: its own `CREATE TABLE` and indexes, read from
/// `sqlite_master`.
async fn sqlite_rebuild(
    repo: &Repo,
    table: &db::Table,
    live_cols: &[String],
    tighten: &[&str],
) -> Result<TableRebuild> {
    let name = &table.name;
    let created = create_groups(repo, SqlBackend::Sqlite, &[table], &BTreeSet::new())?
        .into_iter()
        .next()
        .map(|(_, statements)| statements)
        .unwrap_or_default();
    let (create, indexes) = match created.split_first() {
        Some((first, rest)) => (first, rest),
        None => {
            return Err(Error::internal(format!(
                "could not plan the rebuild of `{name}`: no CREATE TABLE statement"
            )));
        }
    };
    let new_table = format!("{name}{REBUILD_NEW}");
    let create = rename_created_table(create, &new_table).ok_or_else(|| {
        Error::internal(format!(
            "could not plan the rebuild of `{name}`: unexpected statement `{create}`"
        ))
    })?;
    let columns = table
        .columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let live = sqlite_table_ddl(repo, name).await?;
    let autoincrement = create.to_ascii_uppercase().contains("AUTOINCREMENT");
    // A column that becomes NOT NULL: the copy fails while a row holds NULL there. The recipe
    // is a comment, because only the person knows the value to fill in.
    let mut up = Vec::new();
    for column in tighten {
        // The model declares `#[rush(default = ..)]`: that is the value of the rows that hold
        // NULL, as it is for `ADD COLUMN` and for the catch-up. Else only the person knows it.
        if let Some(declared) = crate::aggregate::declared_default(repo.db(), name, column) {
            let literal = default_literal(SqlBackend::Sqlite, declared);
            up.push(format!(
                "-- review: `{name}.{column}` becomes NOT NULL. The statement below gives the rows that hold NULL there the default that the model declares ({literal}), so the copy does not fail."
            ));
            up.push(format!(
                "UPDATE {} SET {} = {literal} WHERE {} IS NULL",
                quote_ident(name),
                quote_ident(column),
                quote_ident(column)
            ));
            continue;
        }
        up.push(format!(
            "-- review: `{name}.{column}` becomes NOT NULL. The copy below fails while a row holds NULL there. Backfill first: uncomment this and replace <value>."
        ));
        up.push(format!(
            "-- UPDATE {} SET {} = <value> WHERE {} IS NULL;",
            quote_ident(name),
            quote_ident(column),
            quote_ident(column)
        ));
    }
    up.extend([
        create,
        format!(
            "INSERT INTO {} ({columns}) SELECT {columns} FROM {}",
            quote_ident(&new_table),
            quote_ident(name)
        ),
    ]);
    if autoincrement {
        up.extend(copy_sequence(name, &new_table));
    }
    up.extend(swap_tables(name, &new_table));
    up.extend(indexes.iter().cloned());
    // An index that a person made by hand (no model declares it) comes back too.
    if let Some(live) = &live {
        for (index, sql) in &live.indexes {
            let ident = quote_ident(index);
            if !indexes.iter().any(|stmt| stmt.contains(&ident)) {
                up.push(sql.clone());
            }
        }
    }

    let down = match live {
        Some(LiveTable {
            ddl,
            indexes: index_ddl,
        }) => {
            let old_table = format!("{name}{REBUILD_OLD}");
            let old_columns = live_cols
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let mut down = Vec::new();
            match rename_created_table(&ddl, &old_table) {
                Some(create) => {
                    down.push(create);
                    down.push(format!(
                        "INSERT INTO {} ({old_columns}) SELECT {old_columns} FROM {}",
                        quote_ident(&old_table),
                        quote_ident(name)
                    ));
                    if ddl.to_ascii_uppercase().contains("AUTOINCREMENT") {
                        down.extend(copy_sequence(name, &old_table));
                    }
                    down.extend(swap_tables(name, &old_table));
                    down.extend(index_ddl.into_iter().map(|(_, sql)| sql));
                }
                None => down.push(format!(
                    "{IRREVERSIBLE_MARKER} could not read the CREATE TABLE of `{name}` to restore it"
                )),
            }
            down
        }
        None => vec![format!(
            "{IRREVERSIBLE_MARKER} `{name}` was not in sqlite_master when the plan was made"
        )],
    };
    Ok(TableRebuild { up, down })
}

/// Drop `table` and give `new` its name. The rename runs with `legacy_alter_table` on: a view
/// that reads `table` would otherwise fail the rename, because SQLite checks every view after
/// `table` is dropped. The new table takes the same name, so the view reads it again.
fn swap_tables(table: &str, new: &str) -> Vec<String> {
    vec![
        format!("DROP TABLE {}", quote_ident(table)),
        "PRAGMA legacy_alter_table = ON".to_string(),
        format!(
            "ALTER TABLE {} RENAME TO {}",
            quote_ident(new),
            quote_ident(table)
        ),
        "PRAGMA legacy_alter_table = OFF".to_string(),
    ]
}

/// Give the `AUTOINCREMENT` counter of `table` to `new`, so an id that a deleted row had is
/// not used again. `DROP TABLE` removes the counter of `table`, and the rename takes the
/// counter of `new` with it.
fn copy_sequence(table: &str, new: &str) -> Vec<String> {
    let literal = |name: &str| format!("'{}'", name.replace('\'', "''"));
    vec![
        format!("DELETE FROM sqlite_sequence WHERE name = {}", literal(new)),
        format!(
            "INSERT INTO sqlite_sequence (name, seq) SELECT {}, seq FROM sqlite_sequence WHERE name = {}",
            literal(new),
            literal(table)
        ),
    ]
}

/// The names of the triggers of `table`.
async fn sqlite_triggers(repo: &Repo, table: &str) -> Result<Vec<String>> {
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let rows = toasty::sql::query(
        "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name",
    )
    .bind(table.to_string())
    .column_types([toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .map_err(|e| Error::internal(format!("could not read the triggers of `{table}`: {e}")))?;
    Ok(rows.into_iter().filter_map(first_string).collect())
}

/// A table as SQLite stores it: its `CREATE TABLE`, and the name and `CREATE INDEX` of each
/// explicit index.
struct LiveTable {
    ddl: String,
    indexes: Vec<(String, String)>,
}

/// The [`LiveTable`] of `table`. `None` when the table is not there.
async fn sqlite_table_ddl(repo: &Repo, table: &str) -> Result<Option<LiveTable>> {
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let tables = toasty::sql::query(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1 AND sql IS NOT NULL",
    )
    .bind(table.to_string())
    .column_types([toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .map_err(|e| Error::internal(format!("could not read the DDL of `{table}`: {e}")))?;
    let Some(ddl) = tables.into_iter().find_map(first_string) else {
        return Ok(None);
    };
    let mut read = async |column: &str| {
        toasty::sql::query(format!(
            "SELECT {column} FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1 \
             AND sql IS NOT NULL ORDER BY name"
        ))
        .bind(table.to_string())
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .map(|rows| {
            rows.into_iter()
                .filter_map(first_string)
                .collect::<Vec<_>>()
        })
        .map_err(|e| Error::internal(format!("could not read the indexes of `{table}`: {e}")))
    };
    let names = read("name").await?;
    let sql = read("sql").await?;
    Ok(Some(LiveTable {
        ddl,
        indexes: names.into_iter().zip(sql).collect(),
    }))
}

/// The plan for one column whose live NULL-ability differs from the model's:
/// `model_nullable` is the model's side. PostgreSQL gets an executable
/// `ALTER COLUMN … DROP/SET NOT NULL` (the `SET NOT NULL` with a review note, since it
/// fails while the column still holds NULLs); SQLite has no such `ALTER`, so it gets
/// review comments, and the caller plans the table rebuild.
fn nullability_change(
    backend: SqlBackend,
    table: &str,
    column: &str,
    model_nullable: bool,
) -> (Option<String>, Vec<String>) {
    let mut notes = Vec::new();
    let stmt = match backend {
        SqlBackend::Postgres => {
            if model_nullable {
                Some(format!(
                    "ALTER TABLE \"{table}\" ALTER COLUMN \"{column}\" DROP NOT NULL"
                ))
            } else {
                notes.push(format!(
                    "-- review: `{table}.{column}` becomes NOT NULL, which fails while any row holds NULL there."
                ));
                notes.push(
                    "-- review: Backfill those rows first, e.g. UPDATE the NULLs to a default value."
                        .to_string(),
                );
                Some(format!(
                    "ALTER TABLE \"{table}\" ALTER COLUMN \"{column}\" SET NOT NULL"
                ))
            }
        }
        SqlBackend::Sqlite => {
            let (from, to) = if model_nullable {
                ("NOT NULL", "nullable")
            } else {
                ("nullable", "NOT NULL")
            };
            notes.push(format!(
                "-- review: `{table}.{column}` is {from} in the database but {to} in the model."
            ));
            notes.push(
                "-- review: SQLite cannot alter a column's NULL-ability, so the plan rebuilds the table (see the rebuild above)."
                    .to_string(),
            );
            if !model_nullable {
                notes.push(
                    "-- review: Rows that hold NULL there must be backfilled first: see the UPDATE at the start of the rebuild."
                        .to_string(),
                );
            }
            None
        }
    };
    (stmt, notes)
}

/// The `-- review:` lines under a down file's `SET NOT NULL` (the reverse of a
/// `DROP NOT NULL`): unlike the up file's, nothing backfilled the column in between, and
/// rows written while it was nullable may hold NULL, which makes the statement fail.
fn set_not_null_down_review(table: &str, reverse: &str) -> Vec<String> {
    let column = reverse
        .strip_prefix(&format!("ALTER TABLE \"{table}\" ALTER COLUMN \""))
        .and_then(|rest| rest.split_once('"'))
        .map_or("", |(column, _)| column);
    vec![
        format!(
            "-- review: restoring NOT NULL on `{table}.{column}` fails if rows gained NULLs since the up file ran."
        ),
        "-- review: Backfill those rows first, e.g. UPDATE the NULLs to a default value."
            .to_string(),
    ]
}

/// The column and direction of an `ALTER TABLE "<table>" ALTER COLUMN "<column>" DROP|SET
/// NOT NULL` statement [`nullability_change`] renders, parsed back for the down file:
/// the reverse statement. `None` for anything else.
fn reversed_nullability(table: &str, stmt: &str) -> Option<String> {
    let rest = stmt
        .strip_prefix("ALTER TABLE \"")?
        .strip_prefix(table)?
        .strip_prefix("\" ALTER COLUMN \"")?;
    let (column, action) = rest.split_once("\" ")?;
    let reverse = match action {
        "DROP NOT NULL" => "SET NOT NULL",
        "SET NOT NULL" => "DROP NOT NULL",
        _ => return None,
    };
    Some(format!(
        "ALTER TABLE \"{table}\" ALTER COLUMN \"{column}\" {reverse}"
    ))
}

/// The table and constraint of an `ALTER TABLE "<table>" ADD CONSTRAINT "<name>" …`
/// statement (a foreign key), parsed back for the down file. `None` for anything else.
fn added_constraint(stmt: &str) -> Option<(String, String)> {
    let rest = stmt.strip_prefix("ALTER TABLE \"")?;
    let (table, rest) = rest.split_once("\" ADD CONSTRAINT \"")?;
    let (name, _) = rest.split_once('"')?;
    Some((table.to_string(), name.to_string()))
}

/// Whether a review note of a SQLite change points at the table rebuild of the plan. A plan that
/// cannot rebuild the table (triggers, undeclared columns) drops these notes and says why.
fn promises_rebuild(line: &str) -> bool {
    line.contains("so the plan rebuilds the table")
        || line.contains("the UPDATE at the start of the rebuild")
        || line.contains("The rebuild checks every key")
}

/// Whether `stmt` is the `UPDATE … WHERE "col" IS NULL` that gives the rows of a column that
/// becomes NOT NULL the declared default. The down file needs no reverse for it.
fn is_null_backfill(stmt: &str) -> bool {
    stmt.starts_with("UPDATE \"") && stmt.ends_with(" IS NULL")
}

/// Whether `stmt` is an `ALTER TABLE … DROP CONSTRAINT …`, the first half of a foreign key
/// whose `ON DELETE` action changes.
fn dropped_constraint(stmt: &str) -> bool {
    stmt.starts_with("ALTER TABLE \"") && stmt.contains("\" DROP CONSTRAINT \"")
}

/// Whether `stmt` is an `ALTER TABLE … VALIDATE CONSTRAINT …`, the second half of a
/// foreign key add.
fn validated_constraint(stmt: &str) -> bool {
    stmt.starts_with("ALTER TABLE \"") && stmt.contains("\" VALIDATE CONSTRAINT \"")
}

/// The column name an `ALTER TABLE "<table>" ADD COLUMN "<column>" …` statement
/// adds — the statements [`add_column_sql`] renders, parsed back for the down file.
/// `None` for anything else.
fn added_column(table: &str, stmt: &str) -> Option<String> {
    let rest = stmt
        .strip_prefix("ALTER TABLE \"")?
        .strip_prefix(table)?
        .strip_prefix("\" ADD COLUMN \"")?;
    let (column, _) = rest.split_once('"')?;
    Some(column.to_string())
}

/// The index name a `CREATE [UNIQUE] INDEX "<name>" …` statement creates — the
/// statements [`create_index_sql`] renders, parsed back for the down file. `None`
/// for anything else.
fn created_index(stmt: &str) -> Option<String> {
    let rest = stmt
        .strip_prefix("CREATE UNIQUE INDEX \"")
        .or_else(|| stmt.strip_prefix("CREATE INDEX \""))?;
    let (index, _) = rest.split_once('"')?;
    Some(index.to_string())
}

/// The pluralizing suffix for `count` — `""` for one, `"s"` otherwise.
fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Whether a down file carries an [`IRREVERSIBLE_MARKER`] line — refused by
/// [`rollback`] until a human resolves it.
fn is_irreversible(text: &str) -> bool {
    text.lines()
        .any(|l| l.trim_start().starts_with(IRREVERSIBLE_MARKER))
}

/// The rollback payload of `version`: `dir/<version>.down.sql`.
fn down_file_path(dir: &Path, version: &str) -> PathBuf {
    dir.join(format!("{version}.down.sql"))
}

// ---------------------------------------------------------------------------
// write_migration
// ---------------------------------------------------------------------------

/// Write `plan` to `dir/<UTC yyyymmddHHMMSS>_<name>.sql` — **plus** its rollback
/// payload, `dir/<version>.down.sql` ([`MigrationPlan::to_down_sql`]) — and return
/// the up file's path (the down file sits next to it). Refuses an empty plan
/// (check [`MigrationPlan::is_empty`] first and tell the user the schema is up to
/// date) and existing files (never clobbers; checked for both before writing
/// either).
pub fn write_migration(dir: &Path, name: &str, plan: &MigrationPlan) -> Result<PathBuf> {
    write_migration_files(dir, name, plan, "db diff")
}

/// [`write_migration`] with the name of the generating command for the file header.
fn write_migration_files(
    dir: &Path,
    name: &str,
    plan: &MigrationPlan,
    origin: &str,
) -> Result<PathBuf> {
    if plan.is_empty() {
        return Err(refuse(
            "refusing to write an empty migration — the schema is up to date",
        ));
    }
    let name = sanitize_name(name)?;
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let version = format!("{}_{name}", utc_version_timestamp());
    let path = dir.join(format!("{version}.sql"));
    let down_path = down_file_path(dir, &version);
    for existing in [&path, &down_path] {
        if existing.exists() {
            return Err(refuse(format!(
                "refusing to overwrite existing migration {}",
                existing.display()
            )));
        }
    }
    let mut contents = String::new();
    if plan.runs_outside_transaction() {
        // The first line: `migrate` runs this file outside its own transaction.
        let _ = writeln!(contents, "{NO_TRANSACTION_MARKER}");
    }
    let _ = writeln!(
        contents,
        "-- Migration `{version}`, generated by onrush `{origin}`."
    );
    if plan.runs_outside_transaction() {
        let _ = writeln!(
            contents,
            "-- This file runs outside a transaction on purpose: SQLite ignores `PRAGMA foreign_keys`\n-- inside one. It has its own BEGIN and COMMIT. If it fails, the open transaction is rolled\n-- back and the keys are switched on again; statements before the BEGIN stay done."
        );
    }
    if let Some(dialect) = plan.dialect {
        let _ = writeln!(
            contents,
            "-- dialect: {dialect} (`migrate` refuses this file on another database)"
        );
    }
    let _ = writeln!(
        contents,
        "-- Review before applying — statements are derived from the current models."
    );
    let _ = writeln!(
        contents,
        "-- `-- review:` blocks flag destructive changes (columns in the database that no"
    );
    let _ = writeln!(
        contents,
        "-- model declares); they stay commented out unless you decide otherwise."
    );
    let _ = writeln!(contents, "-- Apply with `rush db migrate`.\n");
    contents.push_str(&plan.to_sql());
    std::fs::write(&path, contents)
        .with_context(|| format!("could not write {}", path.display()))?;

    let mut down = String::new();
    if plan.runs_outside_transaction() {
        let _ = writeln!(down, "{NO_TRANSACTION_MARKER}");
    }
    let _ = writeln!(
        down,
        "-- Down migration `{version}`, generated by onrush `{origin}` — the rollback"
    );
    let _ = writeln!(
        down,
        "-- payload for `{version}.sql`. Applied by `rush db rollback` (which also removes"
    );
    let _ = writeln!(
        down,
        "-- the version from schema_migrations); never applied by `db migrate`."
    );
    let _ = writeln!(
        down,
        "-- If you hand-edit the up file, mirror the change here by hand."
    );
    let _ = writeln!(
        down,
        "-- Rolling back DROPs what the up file added — any data in those tables/columns"
    );
    let _ = writeln!(down, "-- is lost.\n");
    down.push_str(&plan.to_down_sql());
    std::fs::write(&down_path, down)
        .with_context(|| format!("could not write {}", down_path.display()))?;
    Ok(path)
}

/// A migration name must be a plain `snake_case`-ish identifier: it lands in a
/// filename whose lexicographic order is the apply order.
fn sanitize_name(name: &str) -> Result<String> {
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if ok {
        Ok(name.to_string())
    } else {
        Err(refuse(format!(
            "invalid migration name {name:?}: use lowercase letters, digits and '_' \
             (e.g. `add_subtitle_to_posts`)"
        )))
    }
}

/// The current UTC time as `yyyymmddHHMMSS` — the version prefix of migration
/// filenames (lexicographic order == chronological order).
pub fn utc_version_timestamp() -> String {
    version_timestamp_at(jiff::Timestamp::now().as_second())
}

/// [`utc_version_timestamp`] for a Unix-seconds instant.
fn version_timestamp_at(secs: i64) -> String {
    jiff::Timestamp::from_second(secs)
        .expect("in-range instant")
        .strftime("%Y%m%d%H%M%S")
        .to_string()
}

/// The `schema_migrations.applied_at` text for a Unix-seconds instant
/// (RFC 3339 UTC, whole seconds: `2023-11-14T22:13:20Z`).
fn applied_at_text(secs: i64) -> String {
    jiff::Timestamp::from_second(secs)
        .expect("in-range instant")
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

// ---------------------------------------------------------------------------
// The migration lock
// ---------------------------------------------------------------------------

/// The PostgreSQL advisory-lock key of the migration lock. It is a fixed number that no
/// other part of onrush uses. An advisory lock belongs to one database, so two databases on
/// one server do not share it.
const MIGRATE_LOCK_KEY: i64 = 0x6f6e_7275_7368_6d67; // "onrushmg"

/// The suffix of the lock file that guards a SQLite database file.
const SQLITE_LOCK_SUFFIX: &str = "-rush-migrate.lock";

/// A cross-process lock for every command that writes the ledger: [`migrate`], [`baseline`],
/// [`mark_applied`], [`mark_applied_unchecked`], [`mark_applied_catch_up`] and [`rollback`].
///
/// A second holder waits until the first one ends. Then it reads the ledger as the first
/// holder left it, so a file that the first holder applied is not applied twice.
///
/// - **PostgreSQL**: a session advisory lock (`pg_advisory_lock`) on one connection that the
///   command holds for its whole run. A killed process ends its session, so the lock cannot
///   outlive it.
/// - **SQLite file**: an exclusive `flock` on `<database file>-rush-migrate.lock`. The
///   operating system drops the lock when the process ends. A `-- rush:no-transaction` file
///   is covered too, because the lock spans the whole run and not one transaction.
/// - **SQLite in memory**: no lock. Only one process can reach such a database.
///
/// [`with_lock`] runs the command on a task of its own. [`MigrateLock::release`] frees the
/// lock when the command ends, with a result or an error. A panic reaches `Drop`, which frees
/// it on a task.
struct MigrateLock {
    held: Held,
}

enum Held {
    Nothing,
    File(std::fs::File),
    /// The connection that holds the session lock. `None` once released.
    Postgres(Option<toasty::db::Connection>),
}

impl MigrateLock {
    /// Take the lock. [`with_lock`] calls it on its own task.
    async fn acquire(repo: &Repo) -> Result<Self> {
        let held = match sql_backend(repo)? {
            SqlBackend::Postgres => {
                // The lock holds one connection for the whole run, and the run needs a second
                // one. A pool of one would wait for itself until the pool wait ends.
                let max = repo.db().pool().status().max_size;
                if max < 2 {
                    return Err(refuse(format!(
                        "the migration commands need a pool of at least 2 PostgreSQL \
                         connections (this repo has {max}): one holds the migration lock, the \
                         other runs the files. Set `DATABASE_POOL_SIZE` (or \
                         `PoolOptions::max_size`) to 2 or more."
                    )));
                }
                Held::Postgres(Some(postgres_lock(repo).await?))
            }
            SqlBackend::Sqlite => match sqlite_lock(repo).await? {
                Some(file) => Held::File(file),
                None => Held::Nothing,
            },
        };
        Ok(Self { held })
    }

    /// Free the lock now. A failure to unlock is not an error: a connection that cannot
    /// unlock is dead, and a dead session holds no lock.
    async fn release(mut self) {
        match std::mem::replace(&mut self.held, Held::Nothing) {
            Held::Postgres(Some(conn)) => {
                let _ = exec_shielded(conn, pg_unlock_sql()).await;
            }
            Held::Postgres(None) | Held::Nothing => {}
            Held::File(file) => drop(file),
        }
    }
}

impl Drop for MigrateLock {
    fn drop(&mut self) {
        if let Held::Postgres(slot) = &mut self.held
            && let Some(conn) = slot.take()
        {
            // A panic. A pooled connection that keeps a session lock
            // would block every later run, so unlock on a task. Without a runtime, the
            // connection drops and its session ends with the process.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = exec_shielded(conn, pg_unlock_sql()).await;
                });
            }
        }
    }
}

/// Run `work` under the [`MigrateLock`], on a task of its own.
///
/// The task owns the run: a caller that is dropped (a timeout, a cancelled boot) does not
/// stop it in the middle of a file. The run ends as it would (the file commits, or rolls back
/// on an error), and only then frees the lock. Without this, the statement that was running
/// would finish on its connection after the lock was free, and leave that connection in the
/// pool with an open transaction that blocks the next run. A panic in the run unwinds the
/// task: the lock drops (see [`MigrateLock`]'s `Drop`), and the panic goes on in the caller.
async fn with_lock<T, F, Fut>(repo: &Repo, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(Repo) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T>> + Send + 'static,
{
    let repo = repo.clone();
    let task = tokio::spawn(async move {
        let lock = MigrateLock::acquire(&repo).await?;
        let result = work(repo).await;
        lock.release().await;
        result
    });
    match task.await {
        Ok(result) => result,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => Err(Error::internal(format!("the migration task failed: {e}"))),
    }
}

fn pg_unlock_sql() -> String {
    format!("SELECT pg_advisory_unlock({MIGRATE_LOCK_KEY}) IS NOT NULL")
}

async fn postgres_lock(repo: &Repo) -> Result<toasty::db::Connection> {
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let try_sql = format!("SELECT pg_try_advisory_lock({MIGRATE_LOCK_KEY})");
    let rows = toasty::sql::query(try_sql)
        .column_types([toasty::stmt::Type::Bool])
        .exec(&mut conn)
        .await
        .with_context(|| "could not ask for the migration lock")?;
    let got = rows.into_iter().next().is_some_and(|row| match row {
        toasty::stmt::Value::Bool(b) => b,
        toasty::stmt::Value::Record(record) => {
            matches!(
                record.into_iter().next(),
                Some(toasty::stmt::Value::Bool(true))
            )
        }
        _ => false,
    });
    if got {
        return Ok(conn);
    }
    tracing::info!("another process is migrating this database: waiting for its lock");
    let wait_sql = format!("SELECT pg_advisory_lock({MIGRATE_LOCK_KEY}) IS NOT NULL");
    let (conn, waited) = exec_shielded(conn, wait_sql).await;
    waited.map_err(|e| Error::internal(format!("could not take the migration lock: {e}")))?;
    Ok(conn.expect("connection survives a successful statement"))
}

async fn sqlite_lock(repo: &Repo) -> Result<Option<std::fs::File>> {
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let rows =
        toasty::sql::query("SELECT file FROM pragma_database_list WHERE name = 'main'".to_string())
            .column_types([toasty::stmt::Type::String])
            .exec(&mut conn)
            .await
            .with_context(|| "could not read the database file")?;
    drop(conn);
    let Some(file) = rows.into_iter().filter_map(first_string).next() else {
        return Ok(None);
    };
    if file.is_empty() {
        return Ok(None); // in memory
    }
    let mut name = std::ffi::OsString::from(&file);
    name.push(SQLITE_LOCK_SUFFIX);
    let path = PathBuf::from(name);
    let took = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        if lock.try_lock().is_err() {
            tracing::info!(
                "another process is migrating this database: waiting for {}",
                path.display()
            );
            lock.lock()?;
        }
        Ok(lock)
    })
    .await
    .map_err(|e| Error::internal(format!("the migration lock task failed: {e}")))?;
    // Not a bug of onrush: the directory of the database is not writable, or its file
    // system has no locks. The advice names the file.
    took.map(Some).map_err(|e| {
        refuse(format!(
            "could not take the migration lock `{file}{SQLITE_LOCK_SUFFIX}`: {e}. The \
             migration commands create this file next to the database: the directory must be \
             writable, as SQLite needs it for its journal too."
        ))
    })
}

// ---------------------------------------------------------------------------
// migrate / status
// ---------------------------------------------------------------------------

/// What [`migrate`] did.
#[derive(Debug, Clone)]
pub struct MigrateReport {
    /// Versions applied by this run, in apply (lexicographic) order.
    pub applied: Vec<String>,
    /// Versions that were already recorded before this run.
    pub previously_applied: usize,
    /// Versions whose ledger row had no checksum (a ledger from 0.36 or older). This run
    /// recorded the checksum of the file as it is now.
    pub checksums_recorded: Vec<String>,
}

/// Apply every pending `*.sql` file in `dir`, in lexicographic order. Paired
/// `*.down.sql` files are **not** migrations — they're rollback payloads
/// ([`rollback`]) and are never applied here.
///
/// Ensures the `schema_migrations(version TEXT PRIMARY KEY, applied_at TEXT NOT
/// NULL, checksum TEXT)` ledger exists (a ledger from 0.36 gets the `checksum` column in
/// place), refuses when an applied file differs from its recorded checksum (see
/// [`rehash`]), then — per file — strips `--` comments, splits statements
/// on `;`, and executes them **inside one transaction** together with the ledger
/// insert (both supported backends have transactional DDL), so a failed file
/// leaves nothing half-applied and nothing recorded. Failures name the file and
/// the statement.
///
/// Already-applied versions are skipped, so running this on every boot/deploy is
/// a cheap no-op. Works with zero registered models (the `rush db migrate`
/// standalone path) — it never consults the model schema.
pub async fn migrate(repo: &Repo, dir: &Path) -> Result<MigrateReport> {
    let dir = dir.to_path_buf();
    with_lock(repo, move |repo| async move {
        migrate_locked(&repo, &dir).await
    })
    .await
}

async fn migrate_locked(repo: &Repo, dir: &Path) -> Result<MigrateReport> {
    sql_backend(repo)?; // explicit error for unsupported backends, up front
    let files = migration_files(dir)?;

    let conn = repo.db().connection().await.map_err(connect_err)?;
    let mut conn = ensure_ledger(repo, conn).await?;

    let recorded = ledger_checksums(repo, &mut conn).await?;
    let already: BTreeSet<String> = recorded.keys().cloned().collect();
    let mut report = MigrateReport {
        applied: Vec::new(),
        previously_applied: 0,
        checksums_recorded: Vec::new(),
    };

    // An applied file must not change: the database ran its old text. Refuse before any
    // pending file runs. A row with no checksum (an old ledger) gets the checksum of the file
    // as it is now.
    let mut modified = Vec::new();
    let mut unrecorded = Vec::new();
    for (version, path) in &files {
        let Some(stored) = recorded.get(version) else {
            continue;
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let now = file_checksum(&text);
        match stored {
            Some(stored) if *stored != now => modified.push(version.clone()),
            Some(_) => {}
            None => unrecorded.push((version.clone(), now)),
        }
    }
    if !modified.is_empty() {
        return Err(modified_refusal(&modified));
    }
    for (version, now) in unrecorded {
        toasty::sql::statement(ledger_fill_sql(repo))
            .bind(now)
            .bind(version.clone())
            .exec(&mut conn)
            .await
            .with_context(|| format!("could not record the checksum of `{version}`"))?;
        report.checksums_recorded.push(version);
    }

    let pending: Vec<&(String, PathBuf)> =
        files.iter().filter(|(v, _)| !already.contains(v)).collect();
    check_dialects(sql_backend(repo)?, &pending)?;
    if already.is_empty() && !pending.is_empty() {
        // The catalog probe needs its own connection. An in-memory SQLite pool holds
        // one, so give ours back first and take it again after.
        drop(conn);
        check_not_synced(repo, &pending).await?;
        conn = repo.db().connection().await.map_err(connect_err)?;
    }

    for (version, path) in files {
        if already.contains(&version) {
            report.previously_applied += 1;
            continue;
        }
        conn = apply_file(repo, conn, &version, &path).await?;
        report.applied.push(version);
    }
    Ok(report)
}

/// The refusal for applied files that changed on disk.
fn modified_refusal(modified: &[String]) -> Error {
    let names = modified
        .iter()
        .map(|v| format!("`{v}`"))
        .collect::<Vec<_>>()
        .join(", ");
    refuse(format!(
        "{} changed after {} applied: {names}. The database ran the old text, so the file no \
         longer says what the database has. Revert the edit (for example with `git checkout` \
         on the file). Put a new change in a new migration (`rush db diff`). If the edit is \
         deliberate and harmless (a comment, or you ran the change by hand), record the new \
         text with `rush db rehash <version>`. Nothing was applied.",
        if modified.len() == 1 {
            "a migration file"
        } else {
            "migration files"
        },
        if modified.len() == 1 {
            "it was"
        } else {
            "they were"
        },
    ))
}

/// Record the checksum of the file `version` as it is now, for a version that the ledger
/// records (`rush db rehash <version>`). Use it after a deliberate edit of an applied file,
/// which [`migrate`] refuses until then. It does not run the file.
pub async fn rehash(repo: &Repo, dir: &Path, version: &str) -> Result<()> {
    let (dir, version) = (dir.to_path_buf(), version.to_string());
    with_lock(repo, move |repo| async move {
        sql_backend(&repo)?;
        let (version, path) = resolve_migration(&dir, &version)?;
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let conn = repo.db().connection().await.map_err(connect_err)?;
        let mut conn = ensure_ledger(&repo, conn).await?;
        if !applied_versions(&mut conn).await?.contains(&version) {
            return Err(refuse(format!(
                "`{version}` is not recorded as applied, so there is no checksum to replace. \
                 `rush db migrate` applies it."
            )));
        }
        let sql = match sql_backend(&repo)? {
            SqlBackend::Postgres => format!("UPDATE {LEDGER} SET checksum = $1 WHERE version = $2"),
            SqlBackend::Sqlite => format!("UPDATE {LEDGER} SET checksum = ?1 WHERE version = ?2"),
        };
        toasty::sql::statement(sql)
            .bind(file_checksum(&text))
            .bind(version.clone())
            .exec(&mut conn)
            .await
            .with_context(|| format!("could not record the checksum of `{version}`"))?;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// Adopting managed migrations: baseline, mark_applied, the sync_schema guard
// ---------------------------------------------------------------------------

/// The environment variable that names the migrations directory.
pub const MIGRATIONS_DIR_ENV: &str = "RUSH_MIGRATIONS_DIR";

/// The directory that holds the migration files, with no database at hand:
/// `RUSH_MIGRATIONS_DIR`, else `migrations`. A relative path is relative to the working
/// directory. It ignores the dialect. An app that keeps one directory for each dialect
/// uses [`migrations_dir_for`] instead.
pub fn migrations_dir() -> PathBuf {
    match std::env::var(MIGRATIONS_DIR_ENV) {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("migrations"),
    }
}

/// The migrations directory for the database of `repo`. The first rule that matches wins:
///
/// 1. `RUSH_MIGRATIONS_DIR`, when it is set and not blank.
/// 2. `migrations/<dialect>` (`migrations/sqlite` or `migrations/postgres`), when that
///    directory exists.
/// 3. `migrations`.
///
/// So one app serves both databases with no per-environment setup: keep the files of one
/// dialect in `migrations/` and the other in `migrations/postgres`, or put both in a
/// subdirectory. A relative path is relative to the working directory. `rush db baseline`
/// creates the subdirectory for you (see [`baseline_dir_for`]).
///
/// ```no_run
/// use onrush::prelude::*;
/// use onrush::orm::migrations;
///
/// pub async fn prepare_schema(repo: &Repo) -> onrush::Result<()> {
///     migrations::migrate(repo, &migrations::migrations_dir_for(repo))
///         .await
///         .map(|_| ()) // rush:schema-mode
/// }
/// ```
pub fn migrations_dir_for(repo: &Repo) -> PathBuf {
    match repo.sql_backend() {
        Ok(backend) => resolve_dir(Path::new(""), dialect_name(backend), false),
        Err(_) => migrations_dir(),
    }
}

/// The directory that `rush db baseline` writes to, for the database of `repo`.
///
/// It follows [`migrations_dir_for`], with one more rule for the move to a second
/// dialect. When `migrations/` holds files and every one of them is for another
/// dialect, and `migrations/<dialect>` does not exist yet, the answer is
/// `migrations/<dialect>`: the baseline of the new dialect must not mix with the old files.
pub fn baseline_dir_for(repo: &Repo) -> PathBuf {
    match repo.sql_backend() {
        Ok(backend) => resolve_dir(Path::new(""), dialect_name(backend), true),
        Err(_) => migrations_dir(),
    }
}

/// [`migrations_dir_for`] for a known dialect, under `root`. `rush db` uses it with the app
/// root, because its working directory can be elsewhere. `for_baseline` adds the rule of
/// [`baseline_dir_for`].
pub fn resolve_dir(root: &Path, dialect: &str, for_baseline: bool) -> PathBuf {
    if let Ok(dir) = std::env::var(MIGRATIONS_DIR_ENV)
        && !dir.trim().is_empty()
    {
        return root.join(dir);
    }
    let sub = root.join("migrations").join(dialect);
    if sub.is_dir() {
        return sub;
    }
    let flat = root.join("migrations");
    if for_baseline && flat_dir_is_foreign(&flat, dialect) {
        return sub;
    }
    flat
}

/// Whether `dir` has migration files and the ones that name a dialect all name another one.
///
/// A file with no `-- dialect:` header (hand-written, or from an older onrush) is neutral: it
/// says nothing, so the headers that exist decide. A directory in which no file has a header
/// is not decided here (`false`): the baseline then refuses and says what to do.
fn flat_dir_is_foreign(dir: &Path, dialect: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut foreign = false;
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|x| x != "sql") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.ends_with(".down.sql") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        match file_dialect(&text) {
            Some(d) if d != dialect => foreign = true,
            Some(_) => return false, // a file of this dialect: the directory is ours
            None => {}               // neutral
        }
    }
    foreign
}

/// The directories of the other dialect that the app keeps next to `dir`, which holds the files
/// of `dialect`: `migrations/<other>` when it exists, or `migrations` when its files name the
/// other dialect (and `dir` is the subdirectory of this one). Each comes with the dialect name.
/// `rush db diff` plans from one live database, so a change needs one run for each directory:
/// `db diff` reminds the person.
fn other_dialect_dirs(dir: &Path, dialect: &str) -> Vec<(&'static str, PathBuf)> {
    let in_sub = dir.file_name().is_some_and(|n| n == dialect)
        && dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "migrations");
    let root = if in_sub {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    };
    let mut found = Vec::new();
    for other in ["sqlite", "postgres"] {
        if other == dialect {
            continue;
        }
        let sub = root.join(other);
        if sub.is_dir() {
            found.push((other, sub));
        } else if in_sub && flat_dir_names_dialect(root, other) {
            found.push((other, root.to_path_buf()));
        }
    }
    found
}

/// The directories of the other dialect that still lack the migration `name`: the ones that
/// `db diff` reminds the person of. A directory that has a file of this name (an earlier run
/// against that database made it) has its twin.
fn other_dialect_reminders(dir: &Path, dialect: &str, name: &str) -> Vec<(&'static str, PathBuf)> {
    other_dialect_dirs(dir, dialect)
        .into_iter()
        .filter(|(_, other_dir)| !has_migration_named(other_dir, name))
        .collect()
}

/// Whether `dir` holds a migration with this `name`: a `<version>_<name>.sql` file (a down file
/// does not count).
fn has_migration_named(dir: &Path, name: &str) -> bool {
    migration_files(dir).is_ok_and(|files| {
        files
            .iter()
            .any(|(version, _)| version.split_once('_').is_some_and(|(_, n)| n == name))
    })
}

/// Whether a file in `dir` has the header of `dialect`.
fn flat_dir_names_dialect(dir: &Path, dialect: &str) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.flatten().map(|e| e.path()).any(|path| {
            path.extension().is_some_and(|x| x == "sql")
                && std::fs::read_to_string(&path)
                    .ok()
                    .is_some_and(|text| file_dialect(&text) == Some(dialect))
        })
    })
}

/// The dialect from the `-- dialect: <name>` header of a migration file, if any.
fn file_dialect(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .take_while(|l| l.is_empty() || l.starts_with("--"))
        .find_map(|l| l.strip_prefix("--")?.trim().strip_prefix("dialect:"))
        .and_then(|d| d.split_whitespace().next())
}

/// Refuse a pending file that was written for another dialect. A file with no
/// header (hand-written, or from an older onrush) passes.
fn check_dialects(backend: SqlBackend, pending: &[&(String, PathBuf)]) -> Result<()> {
    let here = dialect_name(backend);
    for (version, path) in pending {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        if let Some(dialect) = file_dialect(&text)
            && dialect != here
        {
            return Err(refuse(format!(
                "migration `{version}` was written for {dialect}, but this database is {here}. \
                 Keep the files of each dialect in its own directory: \
                 `migrations/{here}` is picked up on its own, and `rush db baseline` creates it \
                 for this database (`{MIGRATIONS_DIR_ENV}` overrides the choice). \
                 Nothing was applied."
            )));
        }
    }
    Ok(())
}

/// The table names that the statements of `text` create.
fn created_tables(text: &str) -> Vec<String> {
    created_tables_where(text, true)
}

/// The tables that `text` creates with a plain `CREATE TABLE`, which fails on a database that
/// has the table. A `CREATE TABLE IF NOT EXISTS` (the tables of the extensions) is left out:
/// it runs on such a database too.
fn strictly_created_tables(text: &str) -> Vec<String> {
    created_tables_where(text, false)
}

fn created_tables_where(text: &str, if_not_exists_too: bool) -> Vec<String> {
    let mut names = Vec::new();
    for statement in split_statements(text) {
        let upper = statement.to_ascii_uppercase();
        let Some(at) = upper.find("CREATE TABLE") else {
            continue;
        };
        let rest = statement[at + "CREATE TABLE".len()..].trim_start();
        let rest = match rest.to_ascii_uppercase().strip_prefix("IF NOT EXISTS") {
            Some(_) if !if_not_exists_too => continue,
            Some(_) => rest["IF NOT EXISTS".len()..].trim_start(),
            None => rest,
        };
        let name: String = rest
            .trim_start_matches(['"', '`'])
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

/// With an empty ledger, refuse a pending file that creates a table that already
/// exists. `sync_schema` created that table: the database is not managed yet. The
/// database error ("already exists" or "duplicate column") would hide the cause.
async fn check_not_synced(repo: &Repo, pending: &[&(String, PathBuf)]) -> Result<()> {
    let live = repo.live_catalog().await?.tables;
    for (version, path) in pending {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        if let Some(table) = strictly_created_tables(&text)
            .into_iter()
            .find(|t| live.contains(t))
        {
            return Err(refuse(format!(
                "migration `{version}` creates table `{table}`, but the database already has \
                 it and `{LEDGER}` records no version: `sync_schema` (or an older run) made \
                 the tables, so migrations do not manage this database yet. To adopt it, run \
                 `rush db mark-applied {version} --catch-up`. That adds the tables, columns \
                 and indexes that `{version}` creates and the database lacks, and records \
                 the version. Then run `rush db migrate` for the later files. If the database \
                 already matches `{version}`, plain `rush db mark-applied {version}` records it. \
                 If a later file fails because the database already has its changes, record \
                 that file with `rush db mark-applied <version>`. In development you can \
                 delete the dev database instead. Nothing was applied."
            )));
        }
    }
    Ok(())
}

/// Refuse `sync_schema` on a database that migrations manage. `sync_schema` and
/// migrations must not both own the schema: `sync_schema` would create tables that
/// a pending migration then fails to create. A database counts as managed when
/// `schema_migrations` records at least one version.
pub(crate) async fn ensure_not_managed(repo: &Repo) -> Result<()> {
    if repo.sql_backend().is_err() || !repo.live_catalog().await?.tables.contains(LEDGER) {
        return Ok(());
    }
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let applied = applied_versions(&mut conn).await?;
    if applied.is_empty() {
        return Ok(());
    }
    Err(refuse(format!(
        "this database is managed by migrations (`{LEDGER}` records {} applied version{}), so \
         `repo.sync_schema()` must not run on it. Apply migrations instead: replace the call \
         with `onrush::orm::migrations::migrate(&repo, &onrush::orm::migrations::migrations_dir_for(&repo))` \
         (`rush db baseline` does this edit for you). Use `sync_schema` only before you adopt \
         migrations, or on a throwaway database.",
        applied.len(),
        plural(applied.len())
    )))
}

/// Check that `diff` would write a sound next migration. Refuses in two cases:
///
/// - Migrations are **pending**. A diff against a database that lacks them would
///   repeat their changes.
/// - The database has model tables, but `dir` holds no migration and the ledger is
///   empty. `sync_schema` made them, so a diff would write ALTER statements with no
///   `CREATE TABLE` behind them. Run [`baseline`] first.
pub async fn check_ready_for_diff(repo: &Repo, dir: &Path) -> Result<()> {
    let rows = status(repo, dir).await?;
    let pending = rows.iter().filter(|r| !r.applied).count();
    if pending > 0 {
        return Err(refuse(format!(
            "{pending} migration{} pending in {}. Run `rush db migrate` first, then run \
             `rush db diff` again: a diff against a database that lacks them would repeat \
             their changes.",
            plural(pending),
            dir.display()
        )));
    }
    if rows.is_empty() {
        let catalog = repo.live_catalog().await?;
        let synced = repo
            .db()
            .schema()
            .db
            .tables
            .iter()
            .any(|t| catalog.columns.contains_key(&t.name));
        if synced {
            return Err(refuse(
                "the database has the model tables, but the app has no migration yet \
                 (`sync_schema` made them). A diff would write ALTER statements with no \
                 CREATE TABLE behind them, and a fresh or test database would fail. Adopt \
                 migrations first with `rush db baseline` (add `--catch-up` when a model \
                 gained a field since the tables were made).",
            ));
        }
    }
    Ok(())
}

/// What [`baseline`] did.
#[derive(Debug, Clone)]
pub struct BaselineReport {
    /// The baseline file that was written (the `.down.sql` file sits next to it).
    pub path: PathBuf,
    /// The version of the baseline (the file stem).
    pub version: String,
    /// What happened in the database.
    pub outcome: BaselineOutcome,
    /// For `--catch-up`: one sentence for each added column that existing rows got a zero value
    /// for, because the field declares no `#[rush(default = ..)]`. Empty otherwise.
    pub notes: Vec<String>,
}

/// What [`baseline`] did to the database.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BaselineOutcome {
    /// The database has none of the model tables. The baseline is pending: `migrate`
    /// applies it.
    Pending,
    /// The database already matched the models. The baseline is recorded as applied
    /// and was not run.
    Recorded,
    /// The database was behind the models and `catch_up` was set. The additive
    /// statements ran, and the baseline is recorded as applied. The statements are
    /// listed.
    CaughtUp(Vec<String>),
}

/// Adopt managed migrations at any point.
///
/// Writes `<ts>_<name>.sql` (and its `.down.sql` file) in `dir`: a `CREATE TABLE` for
/// every registered model, as `sync_schema` creates them. Then it looks at the
/// database:
///
/// - **No model table exists** (a fresh or test database): the baseline stays
///   pending. [`migrate`] applies it.
/// - **The database matches the models** (`sync_schema` made it): the baseline is
///   recorded in `schema_migrations` and **not run**.
/// - **The database differs** (a model gained a field since): with `catch_up` unset
///   this refuses and writes nothing. With `catch_up` set, [`diff`]'s additive
///   statements run first, in one transaction with the ledger row. Then the database
///   matches the baseline, and the existing rows stay.
///
/// Refuses when `dir` already holds a migration, or when the ledger already records a
/// version: the baseline is the first migration.
pub async fn baseline(
    repo: &Repo,
    dir: &Path,
    name: &str,
    catch_up: bool,
) -> Result<BaselineReport> {
    let (dir, name) = (dir.to_path_buf(), name.to_string());
    with_lock(repo, move |repo| async move {
        baseline_locked(&repo, &dir, &name, catch_up).await
    })
    .await
}

async fn baseline_locked(
    repo: &Repo,
    dir: &Path,
    name: &str,
    catch_up: bool,
) -> Result<BaselineReport> {
    sql_backend(repo)?;
    let name = sanitize_name(name)?;
    if let Some((version, _)) = migration_files(dir)?.first() {
        return Err(refuse(format!(
            "{} already holds migration `{version}`. A baseline is the first migration of an \
             app. To record an existing file as applied, use `rush db mark-applied <version>`. \
             To start a baseline for a second dialect, keep its files apart: create \
             `migrations/<dialect>` (`sqlite` or `postgres`) and run `rush db baseline` again, \
             or mark each file of the other dialect with `-- dialect: <name>` on a line of its \
             header (`rush db baseline` then moves on its own).",
            dir.display()
        )));
    }
    let catalog = repo.live_catalog().await?;
    if catalog.tables.contains(LEDGER) {
        let mut conn = repo.db().connection().await.map_err(connect_err)?;
        let applied = applied_versions(&mut conn).await?;
        if !applied.is_empty() {
            return Err(refuse(format!(
                "`{LEDGER}` already records {} version{}: the database is managed by \
                 migrations, so a baseline does not apply",
                applied.len(),
                plural(applied.len())
            )));
        }
    }

    let models = &repo.db().schema().db.tables;
    let present = models
        .iter()
        .filter(|t| catalog.columns.contains_key(&t.name))
        .count();
    let mut notes = Vec::new();
    let (outcome_kind, catch_up_plan) = if present == 0 {
        (BaselineOutcome::Pending, None)
    } else {
        let gap = diff(repo).await?;
        notes = backfill_notes(&gap);
        let statements: Vec<String> = gap
            .tables
            .iter()
            .flat_map(|t| t.statements.iter().cloned())
            .collect();
        // A missing table of an extension (`onrush_jobs` for an app that never booted its
        // runner) is no reason to refuse: the statement is `IF NOT EXISTS` and there is no row
        // to lose. Only a gap in a model table needs `--catch-up`.
        let extension_tables: BTreeSet<&str> =
            crate::framework_tables().iter().map(|t| t.name).collect();
        let model_gap = MigrationPlan {
            tables: gap
                .tables
                .iter()
                .filter(|t| !extension_tables.contains(t.table.as_str()))
                .cloned()
                .collect(),
            dialect: gap.dialect,
        };
        if statements.is_empty() {
            (BaselineOutcome::Recorded, None)
        } else if catch_up || model_gap.is_empty() {
            (
                BaselineOutcome::CaughtUp(statements.clone()),
                Some(statements),
            )
        } else {
            return Err(refuse(format!(
                "the database does not match the models, so it cannot be recorded as the \
                 baseline:\n{}\nWrote nothing. To apply these changes to the database and \
                 adopt migrations in one step, run `rush db baseline --catch-up` (the \
                 changes only add; rows stay). Or delete the dev database and run \
                 `rush db baseline` again.",
                model_gap.summary()
            )));
        }
    };

    let plan = baseline_plan(repo)?;
    let path = write_migration_files(dir, &name, &plan, "db baseline")?;
    let version = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();

    let recorded = match &outcome_kind {
        BaselineOutcome::Pending => Ok(()),
        BaselineOutcome::Recorded => record_applied(repo, &path, &version).await,
        BaselineOutcome::CaughtUp(_) => {
            let statements = catch_up_plan.unwrap_or_default();
            let text = statements
                .iter()
                .map(|s| format!("{s};\n"))
                .collect::<String>();
            apply_text_and_record(repo, &path, &version, &text).await
        }
    };
    if let Err(e) = recorded {
        // The transaction rolled back, so the database is as it was. Remove the files
        // too: a baseline left behind would block the next `baseline`, and `migrate`
        // would then suggest `mark-applied` for a database that does not match it.
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(down_file_path(dir, &version));
        return Err(refuse(format!(
            "{e}. Removed {} and its .down.sql file, so you can run `rush db baseline` again \
             after you fix the cause.",
            path.display()
        )));
    }
    Ok(BaselineReport {
        path,
        version,
        outcome: outcome_kind,
        notes,
    })
}

/// Record `version` as applied without running it, for a database that already
/// matches the file (`rush db mark-applied <version>`). The file must exist in `dir`.
/// A version that is already recorded is an error.
///
/// It checks the shape first. It reads the `CREATE TABLE` and `ALTER TABLE` statements of the up
/// file (`ADD COLUMN`, `ADD CONSTRAINT … FOREIGN KEY`, `DROP COLUMN`, `DROP CONSTRAINT`,
/// `ALTER COLUMN … SET|DROP NOT NULL`, `RENAME`), applies them and `DROP TABLE` in order, and
/// requires what is left to be in the database: every table and column, the NULL-ability that
/// the file gives each column that it creates, adds or alters, and every foreign key with its
/// `ON DELETE` action. A mismatch is an error that names each one. It does not look at types,
/// indexes, defaults, `CHECK` constraints or data. [`mark_applied_unchecked`] skips the check
/// (`--force`).
pub async fn mark_applied(repo: &Repo, dir: &Path, version: &str) -> Result<()> {
    let (dir, version) = (dir.to_path_buf(), version.to_string());
    with_lock(repo, move |repo| async move {
        mark_applied_locked(&repo, &dir, &version).await
    })
    .await
}

async fn mark_applied_locked(repo: &Repo, dir: &Path, version: &str) -> Result<()> {
    sql_backend(repo)?;
    let (version, path) = resolve_migration(dir, version)?;
    let version = version.as_str();
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let missing = missing_from_database(repo, &text).await?;
    if !missing.is_empty() {
        let shown: Vec<&str> = missing.iter().take(10).map(String::as_str).collect();
        let more = missing.len().saturating_sub(shown.len());
        // `--catch-up` reads only a baseline (the oldest file). Naming it for a later file
        // would send the user to a refusal that names this command again.
        let is_baseline = migration_files(dir)?
            .first()
            .is_some_and(|(first, _)| first == version);
        let bring = if is_baseline {
            format!(
                ", or bring the database to its state (`rush db mark-applied {version} \
                 --catch-up` does this when `sync_schema` made the database from older models)"
            )
        } else {
            String::new()
        };
        return Err(refuse(format!(
            "the database does not match `{version}`: {}{}. `mark-applied` records a file \
             without running it, so the database must already have what the file creates. \
             Run `rush db migrate` to apply the file{bring}, or record it anyway with \
             `rush db mark-applied {version} --force`.",
            shown.join("; "),
            if more > 0 {
                format!("; and {more} more")
            } else {
                String::new()
            }
        )));
    }
    record_applied(repo, &path, version).await
}

/// [`mark_applied`] with no shape check (`rush db mark-applied <version> --force`): the
/// caller says that the database already matches the file.
pub async fn mark_applied_unchecked(repo: &Repo, dir: &Path, version: &str) -> Result<()> {
    let (dir, version) = (dir.to_path_buf(), version.to_string());
    with_lock(repo, move |repo| async move {
        mark_applied_unchecked_locked(&repo, &dir, &version).await
    })
    .await
}

async fn mark_applied_unchecked_locked(repo: &Repo, dir: &Path, version: &str) -> Result<()> {
    sql_backend(repo)?;
    let (version, path) = resolve_migration(dir, version)?;
    record_applied(repo, &path, &version).await
}

/// The full version and the path of the up file that `input` names in `dir`, or the error that
/// names the directory. `input` is the full version (`20260610120000_add_subtitle`), its file
/// name (`.sql`), its timestamp (`20260610120000`), or a longer start of the name that fits
/// exactly one file. A start shorter than the timestamp of the file names nothing: `mark-applied
/// --force` writes the ledger with no check, so a short start such as `2026` must not pick a
/// file by chance. A start that fits several files is a refusal that lists them. Every command
/// that takes a version reads it through this function.
fn resolve_migration(dir: &Path, input: &str) -> Result<(String, PathBuf)> {
    let files = migration_files(dir)?;
    resolve_in(&files, input, dir)
}

/// The timestamp of a version: its leading digits (`20260610120000` of
/// `20260610120000_add_subtitle`).
fn version_stamp(version: &str) -> &str {
    let end = version
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(version.len());
    &version[..end]
}

fn resolve_in(files: &[(String, PathBuf)], input: &str, dir: &Path) -> Result<(String, PathBuf)> {
    // A user may paste the file name: `20260610120000_add_subtitle.sql`.
    let input = input.strip_suffix(".sql").unwrap_or(input);
    if let Some((v, path)) = files.iter().find(|(v, _)| v == input) {
        return Ok((v.clone(), path.clone()));
    }
    let matches: Vec<&(String, PathBuf)> = files
        .iter()
        .filter(|(v, _)| {
            let stamp = version_stamp(v);
            !stamp.is_empty() && input.len() >= stamp.len() && v.starts_with(input)
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok((one.0.clone(), one.1.clone())),
        [] => Err(refuse(format!(
            "no migration `{input}` in {} (write the full name or the whole timestamp; \
             run `rush db status` to list the versions)",
            dir.display()
        ))),
        many => Err(refuse(format!(
            "`{input}` matches {} migrations in {}: {}. Write more of the name.",
            many.len(),
            dir.display(),
            many.iter()
                .map(|(v, _)| format!("`{v}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// What the up file `text` leaves behind that the database lacks: tables, columns, NULL-ability
/// and foreign keys. One sentence for each.
async fn missing_from_database(repo: &Repo, text: &str) -> Result<Vec<String>> {
    let shape = file_shape(text);
    let mut missing = Vec::new();
    for (table, shape) in shape {
        let live = live_columns(repo, &table).await?;
        if live.is_empty() {
            missing.push(format!("table `{table}` is missing"));
            continue;
        }
        let live: BTreeSet<String> = live.into_iter().map(|c| c.to_lowercase()).collect();
        let mut shape = shape;
        let mut absent = Vec::new();
        for column in &shape.columns {
            if !live.contains(&column.to_lowercase()) {
                missing.push(format!("column `{table}.{column}` is missing"));
                absent.push(column.clone());
            }
        }
        // Do the columns that are there have the NULL-ability and the keys that the file gives?
        // A missing column is reported already: its flag and its keys would only repeat it.
        for column in &absent {
            shape.forget_column(column);
        }
        missing.extend(constraint_mismatches(repo, &table, &shape).await?);
    }
    Ok(missing)
}

/// The NULL-ability and `FOREIGN KEY` mismatches between what the file gives `table` and what
/// the database has. One sentence for each.
async fn constraint_mismatches(
    repo: &Repo,
    table: &str,
    shape: &TableShape,
) -> Result<Vec<String>> {
    let mut found = Vec::new();
    if !shape.not_null.is_empty() {
        let live: std::collections::BTreeMap<String, bool> =
            crate::repo::live_nullability(repo, table)
                .await?
                .into_iter()
                .map(|(name, nullable)| (name.to_lowercase(), nullable))
                .collect();
        for (column, not_null) in &shape.not_null {
            let Some(&nullable) = live.get(&column.to_lowercase()) else {
                continue;
            };
            if *not_null && nullable {
                found.push(format!(
                    "column `{table}.{column}` is NOT NULL in the file but allows NULL in the database"
                ));
            } else if !*not_null && !nullable {
                found.push(format!(
                    "column `{table}.{column}` allows NULL in the file but is NOT NULL in the database"
                ));
            }
        }
    }
    if !shape.keys.is_empty() {
        let live = crate::repo::live_foreign_keys(repo, table).await?;
        for key in &shape.keys {
            let columns = key.columns.join(", ");
            let same = |l: &crate::foreign_keys::LiveForeignKey| {
                l.parent.eq_ignore_ascii_case(&key.parent)
                    && l.columns.len() == key.columns.len()
                    && l.columns
                        .iter()
                        .zip(&key.columns)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
            };
            match live.iter().find(|l| same(l)) {
                None => found.push(format!(
                    "foreign key `{table}.{columns}` to `{}` is missing",
                    key.parent
                )),
                Some(l) => {
                    if let Some(action) = &l.on_delete
                        && *action != key.on_delete
                    {
                        found.push(format!(
                            "foreign key `{table}.{columns}` has ON DELETE {action} in the database but ON DELETE {} in the file",
                            key.on_delete
                        ));
                    }
                }
            }
        }
    }
    Ok(found)
}

/// The column names of `table` in the database (empty when there is no such table). It needs
/// no registered model.
async fn live_columns(repo: &Repo, table: &str) -> Result<Vec<String>> {
    let sql = match sql_backend(repo)? {
        SqlBackend::Sqlite => "SELECT name FROM pragma_table_info(?1)",
        SqlBackend::Postgres => {
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1"
        }
    };
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let rows = toasty::sql::query(sql)
        .bind(table.to_string())
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .map_err(|e| Error::internal(format!("could not read the columns of `{table}`: {e}")))?;
    Ok(rows.into_iter().filter_map(first_string).collect())
}

/// What a file leaves behind for one table (see [`file_shape`]).
#[derive(Debug, Default, Clone)]
struct TableShape {
    /// The columns that the file created or added and did not drop.
    columns: BTreeSet<String>,
    /// For a column that the file creates, adds or alters: whether it is NOT NULL at the end of
    /// the file. A primary key column is left out: each backend treats it its own way.
    not_null: std::collections::BTreeMap<String, bool>,
    /// The foreign keys that the file creates and does not drop.
    keys: Vec<FileKey>,
}

/// A foreign key that a file creates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileKey {
    /// The constraint name, when the file gives one.
    name: Option<String>,
    columns: Vec<String>,
    parent: String,
    /// `NO ACTION` when the file names no action.
    on_delete: String,
}

impl TableShape {
    fn forget_column(&mut self, column: &str) {
        self.columns.retain(|c| !c.eq_ignore_ascii_case(column));
        self.not_null.retain(|c, _| !c.eq_ignore_ascii_case(column));
        self.keys
            .retain(|k| !k.columns.iter().any(|c| c.eq_ignore_ascii_case(column)));
    }

    fn rename_column(&mut self, from: &str, to: &str) {
        self.columns.retain(|c| !c.eq_ignore_ascii_case(from));
        self.columns.insert(to.to_string());
        let moved: Vec<String> = self
            .not_null
            .keys()
            .filter(|c| c.eq_ignore_ascii_case(from))
            .cloned()
            .collect();
        for old in moved {
            if let Some(flag) = self.not_null.remove(&old) {
                self.not_null.insert(to.to_string(), flag);
            }
        }
        for key in &mut self.keys {
            for c in &mut key.columns {
                if c.eq_ignore_ascii_case(from) {
                    *c = to.to_string();
                }
            }
        }
    }

    /// Read one column definition (`"name" TYPE … NOT NULL … REFERENCES p (c) ON DELETE …`):
    /// `rest` is the text after the column name.
    fn column_definition(&mut self, column: &str, rest: &str) {
        let words = definition_words(rest);
        let has = |a: &str, b: &str| {
            words
                .windows(2)
                .any(|w| w[0].eq_ignore_ascii_case(a) && w[1].eq_ignore_ascii_case(b))
        };
        if has("PRIMARY", "KEY") {
            self.not_null.remove(column);
        } else {
            self.not_null.insert(column.to_string(), has("NOT", "NULL"));
        }
        if let Some(at) = words
            .iter()
            .position(|w| w.eq_ignore_ascii_case("REFERENCES"))
        {
            let tail = words[at + 1..].join(" ");
            if let Some((parent, on_delete)) = parse_references(&tail) {
                self.keys.push(FileKey {
                    name: None,
                    columns: vec![column.to_string()],
                    parent,
                    on_delete,
                });
            }
        }
    }

    /// Read `[CONSTRAINT name] FOREIGN KEY (a, b) REFERENCES p (…) [ON DELETE …]` or a table
    /// `PRIMARY KEY (a, b)`: `w` is positioned at the word after the optional `CONSTRAINT name`.
    fn table_constraint(&mut self, name: Option<String>, mut w: Words<'_>) {
        match w.keyword().as_deref() {
            Some("FOREIGN") => {
                w.keyword_if("KEY");
                let Some(columns) = w.parenthesized() else {
                    return;
                };
                if !w.keyword_if("REFERENCES") {
                    return;
                }
                if let Some((parent, on_delete)) = parse_references(w.rest()) {
                    self.keys.push(FileKey {
                        name,
                        columns: ident_list(&columns),
                        parent,
                        on_delete,
                    });
                }
            }
            Some("PRIMARY") => {
                w.keyword_if("KEY");
                for column in w
                    .parenthesized()
                    .map(|c| ident_list(&c))
                    .unwrap_or_default()
                {
                    self.not_null.remove(&column);
                }
            }
            _ => {}
        }
    }
}

/// The words of a column definition, with each parenthesized group and quoted text kept apart
/// from the words, so that `NOT NULL` is found only where the definition says it.
fn definition_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let (mut depth, mut single, mut double) = (0usize, false, false);
    for c in text.chars() {
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '(' if !single && !double => depth += 1,
            ')' if !single && !double => depth = depth.saturating_sub(1),
            c if c.is_whitespace() && !single && !double && depth == 0 => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The identifiers of a parenthesized, comma-separated list.
fn ident_list(text: &str) -> Vec<String> {
    split_top_level(text)
        .iter()
        .filter_map(|item| Words::new(item).ident())
        .collect()
}

/// `parent [(columns)] [ON DELETE action] [ON UPDATE action] …`, the text after `REFERENCES`:
/// the parent table and the `ON DELETE` action in upper case (`NO ACTION` when none is named).
fn parse_references(text: &str) -> Option<(String, String)> {
    let mut w = Words::new(text);
    let parent = w.ident()?;
    // The parent column list may follow the name directly (`p(id)`) or after a space.
    let _ = w.parenthesized();
    let mut on_delete = "NO ACTION".to_string();
    while w.keyword_if("ON") {
        let event = w.keyword();
        let action = match w.keyword().as_deref() {
            Some("SET") => format!("SET {}", w.keyword().unwrap_or_default()),
            Some("NO") => format!("NO {}", w.keyword().unwrap_or_default()),
            Some(other) => other.to_string(),
            None => break,
        };
        if event.as_deref() == Some("DELETE") {
            on_delete = action;
        }
    }
    Some((parent, on_delete))
}

/// What the statements of `text` leave behind: each table (by the name it has at the end of
/// the file) with the columns that the file created or added and did not drop, the NULL-ability
/// of the columns that it creates, adds or alters, and the foreign keys that it creates.
/// `CREATE TABLE`, `ALTER TABLE … ADD COLUMN`, `… ADD [CONSTRAINT] FOREIGN KEY`, `… DROP COLUMN`,
/// `… DROP CONSTRAINT`, `… ALTER COLUMN … SET|DROP NOT NULL`, `… RENAME [COLUMN]` and
/// `DROP TABLE` are read. Anything else (an index, `INSERT`, a type change) changes nothing here.
fn file_shape(text: &str) -> std::collections::BTreeMap<String, TableShape> {
    use std::collections::BTreeMap;
    let mut tables: BTreeMap<String, TableShape> = BTreeMap::new();
    for statement in split_statements(text) {
        let mut words = Words::new(&statement);
        let first = words.keyword();
        match first.as_deref() {
            Some("CREATE") => {
                let mut next = words.keyword();
                if matches!(next.as_deref(), Some("TEMP" | "TEMPORARY")) {
                    next = words.keyword();
                }
                if next.as_deref() != Some("TABLE") {
                    continue;
                }
                words.skip_if_not_exists();
                let Some(name) = words.ident() else { continue };
                let mut shape = TableShape::default();
                if let Some(body) = words.parenthesized() {
                    // Column definitions first: a table `PRIMARY KEY (a)` then clears `a`.
                    let items = split_top_level(&body);
                    for item in &items {
                        if let Some(column) = column_of_definition(item) {
                            let mut w = Words::new(item);
                            let _ = w.ident();
                            shape.columns.insert(column.clone());
                            shape.column_definition(&column, w.rest());
                        }
                    }
                    for item in &items {
                        if column_of_definition(item).is_some() {
                            continue;
                        }
                        let mut w = Words::new(item);
                        let mut constraint = None;
                        if w.keyword_if("CONSTRAINT") {
                            constraint = w.ident();
                        }
                        shape.table_constraint(constraint, w);
                    }
                }
                tables.insert(name, shape);
            }
            Some("DROP") => {
                if words.keyword().as_deref() != Some("TABLE") {
                    continue;
                }
                words.skip_if_exists();
                while let Some(name) = words.ident() {
                    tables.remove(&name);
                    if !words.comma() {
                        break;
                    }
                }
            }
            Some("ALTER") => {
                if words.keyword().as_deref() != Some("TABLE") {
                    continue;
                }
                words.skip_if_exists();
                words.keyword_if("ONLY");
                let Some(name) = words.ident() else { continue };
                for action in split_top_level(words.rest()) {
                    let mut a = Words::new(&action);
                    match a.keyword().as_deref() {
                        Some("ADD") => {
                            let mut constraint = None;
                            if a.peek_keyword().as_deref() == Some("CONSTRAINT") {
                                a.keyword();
                                constraint = a.ident();
                            }
                            if a.peek_keyword().is_some_and(|k| {
                                matches!(
                                    k.as_str(),
                                    "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "FOREIGN" | "CHECK"
                                )
                            }) {
                                tables
                                    .entry(name.clone())
                                    .or_default()
                                    .table_constraint(constraint, a);
                                continue;
                            }
                            a.keyword_if("COLUMN");
                            a.skip_if_not_exists();
                            if let Some(column) = a.ident() {
                                let shape = tables.entry(name.clone()).or_default();
                                shape.columns.insert(column.clone());
                                shape.column_definition(&column, a.rest());
                            }
                        }
                        Some("DROP") => {
                            if a.peek_keyword().as_deref() == Some("CONSTRAINT") {
                                a.keyword();
                                a.skip_if_exists();
                                if let Some(constraint) = a.ident()
                                    && let Some(shape) = tables.get_mut(&name)
                                {
                                    shape.keys.retain(|k| {
                                        k.name
                                            .as_deref()
                                            .is_none_or(|n| !n.eq_ignore_ascii_case(&constraint))
                                    });
                                }
                                continue;
                            }
                            a.keyword_if("COLUMN");
                            a.skip_if_exists();
                            if let Some(column) = a.ident()
                                && let Some(shape) = tables.get_mut(&name)
                            {
                                shape.forget_column(&column);
                            }
                        }
                        Some("ALTER") => {
                            a.keyword_if("COLUMN");
                            let Some(column) = a.ident() else { continue };
                            // `SET NOT NULL` / `DROP NOT NULL`; `TYPE`, `SET DEFAULT` … change
                            // nothing that is read here.
                            let (verb, not, null) = (a.keyword(), a.keyword(), a.keyword());
                            if not.as_deref() == Some("NOT") && null.as_deref() == Some("NULL") {
                                let flag = match verb.as_deref() {
                                    Some("SET") => Some(true),
                                    Some("DROP") => Some(false),
                                    _ => None,
                                };
                                // The table may come from an earlier file (a `db diff` of
                                // PostgreSQL is only `ALTER`s): the column must exist, with
                                // the NULL-ability that this file gives it.
                                if let Some(flag) = flag {
                                    let shape = tables.entry(name.clone()).or_default();
                                    shape.columns.insert(column.clone());
                                    shape.not_null.insert(column, flag);
                                }
                            }
                        }
                        Some("RENAME") => {
                            if is_table_rename(&action) {
                                a.keyword_if("TO");
                                if let Some(to) = a.ident()
                                    && let Some(shape) = tables.remove(&name)
                                {
                                    tables.insert(to, shape);
                                }
                            } else {
                                a.keyword_if("COLUMN");
                                let from = a.ident();
                                a.keyword_if("TO");
                                let to = a.ident();
                                if let (Some(from), Some(to)) = (from, to)
                                    && let Some(shape) = tables.get_mut(&name)
                                    && shape.columns.iter().any(|c| c.eq_ignore_ascii_case(&from))
                                {
                                    shape.rename_column(&from, &to);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    tables
}

/// `RENAME TO new` (a table) as against `RENAME [COLUMN] a TO b`.
fn is_table_rename(action: &str) -> bool {
    let mut w = Words::new(action);
    w.keyword_if("RENAME");
    w.keyword_if("TO")
}

/// The column that one item of a `CREATE TABLE` list defines, or `None` for a table constraint.
fn column_of_definition(item: &str) -> Option<String> {
    let mut w = Words::new(item);
    if w.peek_keyword().is_some_and(|k| {
        matches!(
            k.as_str(),
            "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "FOREIGN" | "CHECK" | "EXCLUDE" | "LIKE"
        )
    }) {
        return None;
    }
    w.ident()
}

/// Split `text` at the commas outside parentheses and quotes.
fn split_top_level(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let (mut depth, mut single, mut double) = (0usize, false, false);
    for c in text.chars() {
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '(' if !single && !double => depth += 1,
            ')' if !single && !double => depth = depth.saturating_sub(1),
            ',' if !single && !double && depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

/// A small reader over one SQL statement: words, quoted identifiers and a parenthesized list.
struct Words<'a> {
    rest: &'a str,
}

impl<'a> Words<'a> {
    fn new(text: &'a str) -> Self {
        Words { rest: text.trim() }
    }

    fn rest(&self) -> &'a str {
        self.rest
    }

    fn skip_space(&mut self) {
        self.rest = self.rest.trim_start();
    }

    /// The next bare word, upper-cased, and consumed.
    fn keyword(&mut self) -> Option<String> {
        let word = self.peek_keyword()?;
        self.skip_space();
        self.rest = &self.rest[word.len()..];
        Some(word)
    }

    fn peek_keyword(&self) -> Option<String> {
        let rest = self.rest.trim_start();
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        (end > 0).then(|| rest[..end].to_ascii_uppercase())
    }

    /// Consume `word` when it is next. Whether it was.
    fn keyword_if(&mut self, word: &str) -> bool {
        if self.peek_keyword().as_deref() == Some(word) {
            self.keyword();
            true
        } else {
            false
        }
    }

    fn skip_if_not_exists(&mut self) {
        let before = self.rest;
        if !(self.keyword_if("IF") && self.keyword_if("NOT") && self.keyword_if("EXISTS")) {
            self.rest = before;
        }
    }

    fn skip_if_exists(&mut self) {
        let before = self.rest;
        if !(self.keyword_if("IF") && self.keyword_if("EXISTS")) {
            self.rest = before;
        }
    }

    fn comma(&mut self) -> bool {
        self.skip_space();
        if let Some(rest) = self.rest.strip_prefix(',') {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    /// An identifier: quoted (`"a"`, `` `a` ``, `[a]`, kept as written) or bare (lower-cased).
    /// A schema prefix (`public.t`) is dropped.
    fn ident(&mut self) -> Option<String> {
        let mut name = self.one_ident()?;
        while self.rest.starts_with('.') {
            self.rest = &self.rest[1..];
            name = self.one_ident()?;
        }
        Some(name)
    }

    fn one_ident(&mut self) -> Option<String> {
        self.skip_space();
        let mut chars = self.rest.chars();
        let first = chars.next()?;
        let (close, skip) = match first {
            '"' => ('"', 1),
            '`' => ('`', 1),
            '[' => (']', 1),
            _ => {
                let end = self
                    .rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
                    .unwrap_or(self.rest.len());
                if end == 0 {
                    return None;
                }
                // A bare name folds to lower case, as PostgreSQL stores it (SQLite matches
                // names in any case).
                let name = self.rest[..end].to_ascii_lowercase();
                self.rest = &self.rest[end..];
                return Some(name);
            }
        };
        let mut name = String::new();
        let mut rest = &self.rest[skip..];
        loop {
            let at = rest.find(close)?;
            name.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            if close != ']' && rest.starts_with(close) {
                name.push(close);
                rest = &rest[1..];
            } else {
                break;
            }
        }
        self.rest = rest;
        Some(name)
    }

    /// The text inside the next balanced parentheses.
    fn parenthesized(&mut self) -> Option<String> {
        self.skip_space();
        let rest = self.rest.strip_prefix('(')?;
        let (mut depth, mut single, mut double) = (1usize, false, false);
        for (i, c) in rest.char_indices() {
            match c {
                '\'' if !double => single = !single,
                '"' if !single => double = !double,
                '(' if !single && !double => depth += 1,
                ')' if !single && !double => {
                    depth -= 1;
                    if depth == 0 {
                        self.rest = &rest[i + 1..];
                        return Some(rest[..i].to_string());
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// [`mark_applied`] for a database that `sync_schema` made with **older** models
/// (`rush db mark-applied <version> --catch-up`): the production side of an adoption
/// that `baseline` with `catch_up` did in development. The additive statements run first, in
/// one transaction with the ledger row, so the rows stay.
/// Returns the statements that ran (empty when the database already matched).
///
/// It reads two kinds of file:
///
/// - **A baseline of the current models.** The statements are the gap between the database and
///   the models, from [`diff`].
/// - **An older baseline.** A first deploy usually has more migrations than the baseline: the
///   models moved on after it. Then the statements are the gap between the database and the
///   *file*. Each table, column and index that the file creates and the database lacks is
///   added. What a later file adds is left for [`migrate`] (run it after this). The file
///   must hold only `CREATE TABLE` and `CREATE INDEX` statements. A difference that cannot be
///   added (NULL-ability or a foreign key of a column that exists) is refused before anything
///   changes.
///
/// It needs the models, so it runs in the app binary. It refuses unless the ledger is empty.
pub async fn mark_applied_catch_up(repo: &Repo, dir: &Path, version: &str) -> Result<CatchUp> {
    let (dir, version) = (dir.to_path_buf(), version.to_string());
    with_lock(repo, move |repo| async move {
        mark_applied_catch_up_locked(&repo, &dir, &version).await
    })
    .await
}

async fn mark_applied_catch_up_locked(repo: &Repo, dir: &Path, version: &str) -> Result<CatchUp> {
    sql_backend(repo)?;
    let (version, path) = resolve_migration(dir, version)?;
    let version = version.as_str();
    if repo.live_catalog().await?.tables.contains(LEDGER) {
        let mut conn = repo.db().connection().await.map_err(connect_err)?;
        let applied = applied_versions(&mut conn).await?;
        if !applied.is_empty() {
            return Err(refuse(format!(
                "`{LEDGER}` already records {} version{}. `--catch-up` adopts a database that \
                 migrations do not manage yet. Apply the pending files with `rush db migrate`.",
                applied.len(),
                plural(applied.len())
            )));
        }
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let expected: Vec<String> = baseline_plan(repo)?
        .tables
        .into_iter()
        .flat_map(|t| t.statements)
        .map(|s| s.trim().to_string())
        .collect();
    let (statements, notes) = if split_statements(&text) == expected {
        // The differ adds a NOT NULL uuid column as a nullable one. The catch-up must match a
        // file that says NOT NULL, so it refuses the column with the statement to run first.
        let backend = sql_backend(repo)?;
        for table in &repo.db().schema().db.tables {
            let live: BTreeSet<String> = live_columns(repo, &table.name)
                .await?
                .into_iter()
                .map(|c| c.to_lowercase())
                .collect();
            if live.is_empty() {
                continue;
            }
            for column in &table.columns {
                if !live.contains(&column.name.to_lowercase())
                    && !column.nullable
                    && crate::aggregate::declared_default(repo.db(), &table.name, &column.name)
                        .is_none()
                    && crate::aggregate::is_uuid_model_column(repo.db(), &table.name, &column.name)
                {
                    return Err(uuid_catch_up_refusal(
                        repo,
                        backend,
                        version,
                        &table.name,
                        column,
                    ));
                }
            }
        }
        let gap = diff(repo).await?;
        let notes = backfill_notes(&gap);
        let statements: Vec<String> = gap.tables.into_iter().flat_map(|t| t.statements).collect();
        (statements, notes)
    } else {
        file_catch_up(repo, dir, version, &text).await?
    };
    let catch_up = statements
        .iter()
        .map(|s| format!("{s};\n"))
        .collect::<String>();
    apply_text_and_record(repo, &path, version, &catch_up).await?;
    Ok(CatchUp { statements, notes })
}

/// The statements that bring the database to the state of the baseline file `text`, and the
/// backfill notes for them (see [`mark_applied_catch_up`]). Nothing is written.
async fn file_catch_up(
    repo: &Repo,
    dir: &Path,
    version: &str,
    text: &str,
) -> Result<(Vec<String>, Vec<String>)> {
    let backend = sql_backend(repo)?;
    let file = split_statements(text);
    for statement in &file {
        if !is_create_statement(statement) {
            let first = match migration_files(dir)?.first() {
                Some((first, _)) if first != version => {
                    format!(": `rush db mark-applied {first} --catch-up`")
                }
                _ => String::new(),
            };
            let shown: String = statement.chars().take(60).collect();
            return Err(refuse(format!(
                "`{version}` is not a baseline: it holds `{shown}`, and `--catch-up` reads only \
                 `CREATE TABLE` and `CREATE INDEX` statements. Adopt the oldest file of the \
                 directory first (the baseline{first}). Then run `rush db migrate` for the \
                 later files. To record a later file whose changes the database already has, \
                 use `rush db mark-applied {version}`."
            )));
        }
    }
    // What the file leaves that the database cannot gain with a column or an index (the NULL-ability
    // and the keys of a column that exists) is refused first, with nothing changed. A missing
    // table or column is what this adds.
    let differs: Vec<String> = missing_from_database(repo, text)
        .await?
        .into_iter()
        .filter(|m| {
            !(m.ends_with(" is missing") && (m.starts_with("table `") || m.starts_with("column `")))
        })
        .collect();
    if !differs.is_empty() {
        let shown: Vec<&str> = differs.iter().take(10).map(String::as_str).collect();
        return Err(refuse(format!(
            "the database differs from `{version}` in a way that `--catch-up` does not change: \
             {}{}. `--catch-up` adds only the tables, columns and indexes that the file creates. \
             Bring these to the state of the file by hand, then run \
             `rush db mark-applied {version} --catch-up` again. Nothing was changed.",
            shown.join("; "),
            if differs.len() > shown.len() {
                format!("; and {} more", differs.len() - shown.len())
            } else {
                String::new()
            }
        )));
    }

    let live_indexes = live_index_names(repo).await?;
    let keys = repo.declared_foreign_keys();
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for statement in &file {
        let mut words = Words::new(statement);
        words.keyword(); // CREATE
        let mut kind = words.keyword();
        if matches!(kind.as_deref(), Some("UNIQUE")) {
            kind = words.keyword();
        }
        if kind.as_deref() == Some("INDEX") {
            words.skip_if_not_exists();
            // An index of that name that exists is left alone. `IF NOT EXISTS` stays on the
            // statement for a name that a concurrent run might take.
            if words
                .ident()
                .is_some_and(|name| live_indexes.contains(&name))
            {
                continue;
            }
            out.push(create_index_if_not_exists(statement));
            continue;
        }
        words.skip_if_not_exists();
        let Some(table) = words.ident() else {
            continue;
        };
        let live: BTreeSet<String> = live_columns(repo, &table)
            .await?
            .into_iter()
            .map(|c| c.to_lowercase())
            .collect();
        if live.is_empty() {
            out.push(statement.clone());
            continue;
        }
        let shape = file_shape(statement).remove(&table).unwrap_or_default();
        let Some(body) = words.parenthesized() else {
            continue;
        };
        for item in split_top_level(&body) {
            let Some(column) = column_of_definition(&item) else {
                continue;
            };
            if live.contains(&column.to_lowercase()) {
                continue;
            }
            let item = item.trim();
            let words_of_item = definition_words(item);
            let has = |a: &str| words_of_item.iter().any(|w| w.eq_ignore_ascii_case(a));
            let not_null = words_of_item
                .windows(2)
                .any(|w| w[0].eq_ignore_ascii_case("NOT") && w[1].eq_ignore_ascii_case("NULL"));
            let model = repo
                .db()
                .schema()
                .db
                .tables
                .iter()
                .find(|t| t.name == table)
                .and_then(|t| t.columns.iter().find(|c| c.name == column));
            let key = shape
                .keys
                .iter()
                .any(|k| k.columns.len() == 1 && k.columns[0].eq_ignore_ascii_case(&column));
            let model_key = keys
                .iter()
                .find(|k| k.table == table && k.columns.len() == 1 && k.columns[0] == column);
            let (mut sql, note) = if not_null && !has("DEFAULT") {
                match model {
                    // A uuid has no zero value: the rows that exist need an owner. The advice
                    // of the differ (`rush db diff` again) does not fit here.
                    Some(model)
                        if crate::aggregate::is_uuid_model_column(repo.db(), &table, &column) =>
                    {
                        return Err(uuid_catch_up_refusal(repo, backend, version, &table, model));
                    }
                    // The models know the zero value of this column.
                    Some(model) => {
                        let added = add_column_sql(repo, backend, &table, model)?;
                        (added.sql, added.notes.into_iter().next())
                    }
                    None => {
                        let nullable = item.replacen(" NOT NULL", "", 1);
                        let nullable = nullable.replacen(" not null", "", 1);
                        (
                            format!("ALTER TABLE {} ADD COLUMN {nullable}", quote_ident(&table)),
                            Some(format!(
                                "{BACKFILL_NOTE} `{table}.{column}` is NOT NULL in `{version}`, but the models no longer \
                                 declare it, so it is added as a nullable column. A later migration changes it."
                            )),
                        )
                    }
                }
            } else {
                (
                    format!("ALTER TABLE {} ADD COLUMN {item}", quote_ident(&table)),
                    None,
                )
            };
            let mut after = Vec::new();
            if key {
                let nullable_plain = !not_null && !sql.contains(" DEFAULT ");
                match (backend, model_key) {
                    (SqlBackend::Sqlite, Some(k)) if nullable_plain => {
                        if let Some(clause) = k.add_column_clause() {
                            sql = format!("{sql} {clause}");
                        }
                    }
                    (SqlBackend::Postgres, Some(k)) => {
                        after.push(k.add_sql());
                        after.push(k.validate_sql());
                    }
                    _ => {
                        return Err(refuse(format!(
                            "`{version}` adds the foreign key `{table}.{column}`, and the database lacks the \
                             column. `--catch-up` cannot add a required key on SQLite (it has no `ALTER` \
                             for it), or a key that the models no longer declare. Add the column and its \
                             key by hand, then run `rush db mark-applied {version} --catch-up` again. \
                             Nothing was changed."
                        )));
                    }
                }
            }
            out.push(sql);
            out.extend(after);
            notes.extend(note);
        }
    }
    let notes = notes
        .into_iter()
        .filter_map(|n| {
            n.strip_prefix(BACKFILL_NOTE)
                .map(|r| format!("backfill:{r}"))
        })
        .collect();
    Ok((out, notes))
}

/// The refusal of a catch-up that would add the NOT NULL uuid column `column` to `table`, which
/// has rows. onrush mints uuids on insert, so the database has no value for the rows that
/// exist. The advice adds the column by hand and runs the catch-up again; then the column
/// exists, and the catch-up goes on with the rest.
fn uuid_catch_up_refusal(
    repo: &Repo,
    backend: SqlBackend,
    version: &str,
    table: &str,
    column: &db::Column,
) -> Error {
    let (ty, literal) = uuid_backfill(backend, &column.storage_ty);
    let name = &column.name;
    // A key to another table refuses the nil uuid: the owner is a row that exists.
    let owner = match key_parent(repo, table, name) {
        Some(parent) => format!(
            "the id of a row of `{parent}` that exists (the key to `{parent}` refuses the nil \
             uuid; put that id in place of the nil uuid below)"
        ),
        None => "the nil uuid means nobody".to_string(),
    };
    refuse(format!(
        "`{version}` creates the NOT NULL uuid column `{table}.{name}`, and the database lacks \
         it. onrush mints uuids when it inserts a row, so there is no value for the rows that \
         exist. Add the column by hand, with the uuid of the owner of those rows ({owner}):\n    ALTER TABLE \"{table}\" ADD COLUMN \"{name}\" {ty} NOT NULL DEFAULT \
         {literal};\nThen run `rush db mark-applied {version} --catch-up` again. Nothing was \
         changed."
    ))
}

/// The names of the indexes in the database, any table.
async fn live_index_names(repo: &Repo) -> Result<BTreeSet<String>> {
    let sql = match sql_backend(repo)? {
        SqlBackend::Sqlite => "SELECT name FROM sqlite_master WHERE type = 'index'",
        SqlBackend::Postgres => {
            "SELECT indexname::text FROM pg_indexes WHERE schemaname = current_schema()"
        }
    };
    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let rows = toasty::sql::query(sql)
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .map_err(|e| Error::internal(format!("could not read the indexes: {e}")))?;
    Ok(rows.into_iter().filter_map(first_string).collect())
}

/// Whether `statement` is a `CREATE [UNIQUE] INDEX` or a `CREATE TABLE` statement.
fn is_create_statement(statement: &str) -> bool {
    let mut w = Words::new(statement);
    if !w.keyword_if("CREATE") {
        return false;
    }
    w.keyword_if("UNIQUE");
    matches!(w.keyword().as_deref(), Some("TABLE" | "INDEX"))
}

/// `statement` (a `CREATE [UNIQUE] INDEX …`) with `IF NOT EXISTS` after `INDEX`.
fn create_index_if_not_exists(statement: &str) -> String {
    let upper = statement.to_ascii_uppercase();
    let Some(at) = upper.find("INDEX") else {
        return statement.to_string();
    };
    let after = at + "INDEX".len();
    if upper[after..].trim_start().starts_with("IF NOT EXISTS") {
        return statement.to_string();
    }
    format!(
        "{} IF NOT EXISTS{}",
        &statement[..after],
        &statement[after..]
    )
}

/// What [`mark_applied_catch_up`] added to the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchUp {
    /// The statements that it ran, in order.
    pub statements: Vec<String>,
    /// One sentence for each added column that existing rows got a zero value for, because the
    /// field declares no `#[rush(default = ..)]`.
    pub notes: Vec<String>,
}

/// Create the ledger if needed and insert `version`. Refuses a recorded version.
async fn record_applied(repo: &Repo, path: &Path, version: &str) -> Result<()> {
    apply_text_and_record(repo, path, version, "").await
}

/// Run `text` (catch-up statements, possibly none) and record `version`, in one
/// transaction. Refuses a version that the ledger already records.
async fn apply_text_and_record(repo: &Repo, path: &Path, version: &str, text: &str) -> Result<()> {
    let file_text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let conn = repo.db().connection().await.map_err(connect_err)?;
    let mut conn = ensure_ledger(repo, conn).await?;
    if applied_versions(&mut conn).await?.contains(version) {
        return Err(refuse(format!(
            "`{version}` is already recorded as applied"
        )));
    }
    run_file_txn(
        conn,
        path,
        text,
        LedgerOp {
            sql: ledger_insert_sql(repo),
            binds: vec![
                version.to_string(),
                applied_at_text(jiff::Timestamp::now().as_second()),
                file_checksum(&file_text),
            ],
            label: "INSERT INTO schema_migrations …",
        },
        "catch-up for",
        "the statements were rolled back and the version was not recorded",
    )
    .await?;
    Ok(())
}

fn ledger_insert_sql(repo: &Repo) -> String {
    match repo.sql_backend() {
        Ok(SqlBackend::Postgres) => {
            format!("INSERT INTO {LEDGER} (version, applied_at, checksum) VALUES ($1, $2, $3)")
        }
        _ => format!("INSERT INTO {LEDGER} (version, applied_at, checksum) VALUES (?1, ?2, ?3)"),
    }
}

/// What [`rollback`] did.
#[derive(Debug, Clone)]
pub struct RollbackReport {
    /// Versions rolled back by this run, newest first (the undo order).
    pub rolled_back: Vec<String>,
}

/// Roll back the newest `steps` applied versions (per the ledger, newest-first) by
/// applying each version's `<version>.down.sql` and removing its ledger row.
///
/// The whole batch is validated **before anything runs**: every targeted version
/// must have a down file, and none may carry an [`IRREVERSIBLE_MARKER`] line —
/// otherwise this stops with an error naming the version and nothing is rolled
/// back. A batch never half-starts on a missing payload; an SQL failure mid-batch
/// still stops with the file and statement named (each file runs in its own
/// transaction — same splitting/transaction semantics as [`migrate`] — so the
/// failing version stays fully applied and recorded, while versions already undone
/// by this run stay undone).
///
/// Fewer than `steps` applied versions is not an error: everything applied is
/// rolled back. Nothing applied (or `steps == 0`) is an empty report. Like
/// [`migrate`], this never consults the model schema, so it works standalone
/// (`rush db rollback`) with only `DATABASE_URL` and the files.
pub async fn rollback(repo: &Repo, dir: &Path, steps: usize) -> Result<RollbackReport> {
    let dir = dir.to_path_buf();
    with_lock(repo, move |repo| async move {
        rollback_locked(&repo, &dir, steps).await
    })
    .await
}

async fn rollback_locked(repo: &Repo, dir: &Path, steps: usize) -> Result<RollbackReport> {
    sql_backend(repo)?; // explicit error for unsupported backends, up front
    let mut report = RollbackReport {
        rolled_back: Vec::new(),
    };
    // A missing ledger means nothing was ever applied — don't create it here.
    if steps == 0 || !repo.live_catalog().await?.tables.contains(LEDGER) {
        return Ok(report);
    }

    let mut conn = repo.db().connection().await.map_err(connect_err)?;
    let applied = applied_versions(&mut conn).await?;
    let targets: Vec<&String> = applied.iter().rev().take(steps).collect();

    // Validate the whole batch up front — refuse before touching anything.
    let mut batch = Vec::new();
    for version in targets {
        let path = down_file_path(dir, version);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(refuse(format!(
                    "cannot roll back `{version}`: no down file at {} — write the reverse \
                     SQL there (or restore the file) and retry; nothing was rolled back",
                    path.display()
                )));
            }
            Err(e) => {
                return Err(refuse(format!(
                    "cannot roll back `{version}`: could not read {}: {e}; nothing was \
                     rolled back",
                    path.display()
                )));
            }
        };
        if is_irreversible(&text) {
            return Err(refuse(format!(
                "cannot roll back `{version}`: {} is marked `{IRREVERSIBLE_MARKER}` — \
                 resolve the marked change by hand (write the reverse SQL and remove the \
                 marker); nothing was rolled back",
                path.display()
            )));
        }
        batch.push((version.clone(), path, text));
    }

    for (version, path, text) in batch {
        conn = rollback_file(repo, conn, &version, &path, &text).await?;
        report.rolled_back.push(version);
    }
    Ok(report)
}

/// One row of [`status`]: a migration version, whether the ledger records it as
/// applied, and whether a `<version>.down.sql` rollback payload exists on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationStatus {
    /// The version (the up file's stem, e.g. `20260610120000_add_subtitle`).
    pub version: String,
    /// Whether the `schema_migrations` ledger records this version.
    pub applied: bool,
    /// Whether `<version>.down.sql` exists — without it, [`rollback`] refuses
    /// this version.
    pub has_down: bool,
    /// Whether the file changed after it was applied: the ledger records a checksum, and the
    /// file on disk has another one. [`migrate`] refuses until you revert the edit or run
    /// [`rehash`]. A ledger row with no checksum (from 0.36 or older) is never modified: the
    /// next [`migrate`] records one.
    pub modified: bool,
}

/// Every migration in `dir` paired with whether it's recorded as applied and
/// whether it has a `.down.sql` rollback payload, in lexicographic order. Versions
/// recorded in the ledger whose file no longer exists are appended (applied =
/// `true`), so nothing the database knows about is hidden. Down files never appear
/// as entries of their own — they're the rollback payload of their version.
/// Missing `dir` or missing ledger mean "nothing on disk" / "nothing applied"
/// rather than an error, so `status` works on a fresh app without mutating
/// anything.
pub async fn status(repo: &Repo, dir: &Path) -> Result<Vec<MigrationStatus>> {
    sql_backend(repo)?;
    let files = migration_files(dir)?;

    // Read the ledger only if it exists — `status` must not create tables, and
    // SELECTing from a missing table would hit the driver's panic path.
    let recorded = if repo.live_catalog().await?.tables.contains(LEDGER) {
        let mut conn = repo.db().connection().await.map_err(connect_err)?;
        ledger_checksums(repo, &mut conn).await?
    } else {
        BTreeMap::new()
    };

    let row = |version: &str, applied: bool, modified: bool| MigrationStatus {
        version: version.to_string(),
        applied,
        has_down: down_file_path(dir, version).exists(),
        modified,
    };
    let mut rows: Vec<MigrationStatus> = Vec::new();
    for (version, path) in &files {
        let modified = match recorded.get(version) {
            Some(Some(stored)) => {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("could not read {}", path.display()))?;
                *stored != file_checksum(&text)
            }
            _ => false,
        };
        rows.push(row(version, recorded.contains_key(version), modified));
    }
    for version in recorded.keys() {
        if !files.iter().any(|(v, _)| v == version) {
            rows.push(row(version, true, false));
        }
    }
    Ok(rows)
}

/// The `*.sql` files in `dir` as `(version, path)`, sorted lexicographically
/// (the version is the file stem). Paired `*.down.sql` rollback payloads are
/// excluded — they aren't migrations of their own. A missing directory is an
/// empty list.
fn migration_files(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(refuse(format!("could not read {}: {e}", dir.display())));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("could not read {}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("sql") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // `<version>.down.sql` stems as `<version>.down` — a rollback payload,
        // not a migration.
        if stem.ends_with(".down") {
            continue;
        }
        files.push((stem.to_string(), path));
    }
    files.sort();
    Ok(files)
}

/// The versions recorded in the ledger. Callers ensure the ledger table exists.
async fn applied_versions(conn: &mut toasty::db::Connection) -> Result<BTreeSet<String>> {
    let rows = toasty::sql::query(format!("SELECT version FROM {LEDGER}"))
        .column_types([toasty::stmt::Type::String])
        .exec(conn)
        .await
        .with_context(|| format!("could not read `{LEDGER}`"))?;
    Ok(rows.into_iter().filter_map(first_string).collect())
}

/// Apply one migration file atomically: `BEGIN`, every statement, the ledger
/// insert, `COMMIT`. On failure the transaction is rolled back (best-effort) and
/// the error names the file and the statement; the version is **not** recorded.
///
/// Returns the connection for the next file (transaction state is per-connection,
/// so the whole run stays on one).
async fn apply_file(
    repo: &Repo,
    conn: toasty::db::Connection,
    version: &str,
    path: &Path,
) -> Result<toasty::db::Connection> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let insert = ledger_insert_sql(repo);
    let applied_at = applied_at_text(jiff::Timestamp::now().as_second());
    run_file_txn(
        conn,
        path,
        &text,
        LedgerOp {
            sql: insert,
            binds: vec![version.to_string(), applied_at, file_checksum(&text)],
            label: "INSERT INTO schema_migrations …",
        },
        "migration",
        "the file was rolled back and its version was not recorded",
    )
    .await
}

/// Undo one applied version atomically: `BEGIN`, every statement of its
/// `.down.sql` file, the ledger row removal, `COMMIT`. On failure the transaction
/// is rolled back (best-effort), the error names the file and the statement, and
/// the version **stays recorded** as applied.
async fn rollback_file(
    repo: &Repo,
    conn: toasty::db::Connection,
    version: &str,
    path: &Path,
    text: &str,
) -> Result<toasty::db::Connection> {
    let delete = match repo.sql_backend() {
        Ok(SqlBackend::Postgres) => format!("DELETE FROM {LEDGER} WHERE version = $1"),
        _ => format!("DELETE FROM {LEDGER} WHERE version = ?1"),
    };
    run_file_txn(
        conn,
        path,
        text,
        LedgerOp {
            sql: delete,
            binds: vec![version.to_string()],
            label: "DELETE FROM schema_migrations …",
        },
        "rollback of",
        "the down file's changes were rolled back and the version is still recorded as applied",
    )
    .await
}

/// The ledger mutation that runs inside a migration/rollback file's transaction —
/// the version insert for [`apply_file`], the row removal for [`rollback_file`].
struct LedgerOp {
    sql: String,
    binds: Vec<String>,
    /// What the error names when the ledger statement itself fails.
    label: &'static str,
}

/// The shared file runner: `BEGIN`, every statement of `text`
/// ([`split_statements`]), the ledger op, `COMMIT`. On failure the transaction is
/// rolled back (best-effort) and the error reads
/// `"{kind} {file} failed at statement `…`: … — {aftermath}"`.
///
/// A file whose first line is [`NO_TRANSACTION_MARKER`] runs **outside** that transaction: no
/// `BEGIN`, no `COMMIT`, and the ledger op runs on its own after the last statement succeeds.
/// The file may open its own transaction. When it fails, the runner rolls back a transaction
/// that the file left open and, on SQLite, switches `PRAGMA foreign_keys` on again. The error
/// then says that the earlier statements were **not** undone.
///
/// A `PRAGMA foreign_key_check` statement fails the file when SQLite reports a violation
/// (the pragma returns rows, which a plain statement would drop).
///
/// Returns the connection for the next file (transaction state is per-connection,
/// so the whole run stays on one).
async fn run_file_txn(
    conn: toasty::db::Connection,
    path: &Path,
    text: &str,
    ledger: LedgerOp,
    kind: &str,
    aftermath: &str,
) -> Result<toasty::db::Connection> {
    let statements = split_statements(text);
    let outside = runs_outside_transaction(text);
    let aftermath = if outside {
        format!(
            "this file runs outside a transaction (`{NO_TRANSACTION_MARKER}`), so the statements \
             before the failing one are NOT undone, except what an open transaction of the file \
             held. Check the database, fix the cause, and run the command again. If the change \
             is complete, record it with `rush db mark-applied`"
        )
    } else {
        aftermath.to_string()
    };

    let fail = |stmt: &str, detail: String| {
        refuse(format!(
            "{kind} {} failed at statement `{stmt}`: {detail} — {aftermath}",
            path.display()
        ))
    };

    let mut conn = conn;
    if !outside {
        let (returned, begun) = exec_shielded(conn, "BEGIN".to_string()).await;
        begun.map_err(|e| fail("BEGIN", e))?;
        conn = returned.expect("connection survives a successful statement");
    }

    for stmt in &statements {
        let (returned, result) = if is_foreign_key_check(stmt) {
            check_foreign_keys(conn).await
        } else {
            exec_shielded(conn, stmt.clone()).await
        };
        match (returned, result) {
            (Some(c), Ok(_)) => conn = c,
            (returned, Err(detail)) => {
                // Roll back so the connection (when it survived) is clean for the
                // caller's error handling; a killed connection takes its open
                // transaction down with it. A file that ran outside the transaction may
                // have left one open, or the keys off.
                if let Some(c) = returned {
                    let (c, _) = exec_shielded(c, "ROLLBACK".to_string()).await;
                    if outside && let Some(c) = c {
                        let _ = exec_shielded(c, "PRAGMA foreign_keys = ON".to_string()).await;
                    }
                }
                return Err(fail(stmt, detail));
            }
            (None, Ok(_)) => unreachable!("a successful statement returns its connection"),
        }
    }

    // The ledger mutation rides the same transaction: applied-and-recorded
    // (or undone-and-unrecorded) is atomic. Outside a transaction it comes last, so a
    // file that failed is never recorded.
    let record = ledger
        .binds
        .into_iter()
        .fold(toasty::sql::statement(ledger.sql), |s, b| s.bind(b))
        .exec(&mut conn)
        .await;
    if let Err(e) = record {
        if !outside {
            let (returned, _) = exec_shielded(conn, "ROLLBACK".to_string()).await;
            drop(returned);
        }
        return Err(fail(ledger.label, e.to_string()));
    }

    if outside {
        // The file switched the keys off, and it is the only place that does. A connection
        // goes back to the pool with them on.
        let (returned, _) = exec_shielded(conn, "PRAGMA foreign_keys = ON".to_string()).await;
        return returned
            .ok_or_else(|| Error::internal("the database connection was lost after the file ran"));
    }
    let (conn, committed) = exec_shielded(conn, "COMMIT".to_string()).await;
    committed.map_err(|e| fail("COMMIT", e))?;
    Ok(conn.expect("connection survives a successful statement"))
}

/// Whether `statement` is `PRAGMA foreign_key_check` (any case, any spacing, no argument).
fn is_foreign_key_check(statement: &str) -> bool {
    let words: Vec<String> = statement
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    words == ["pragma", "foreign_key_check"]
}

/// Run `PRAGMA foreign_key_check` as a query. It reports each violation as a row, and a plain
/// statement drops the rows, so the file would pass with orphans in it. A violation is an
/// error that names up to five of them.
async fn check_foreign_keys(
    conn: toasty::db::Connection,
) -> (
    Option<toasty::db::Connection>,
    std::result::Result<u64, String>,
) {
    let task = tokio::spawn(async move {
        let mut conn = conn;
        let rows = toasty::sql::query(
            "SELECT \"table\" || ' -> ' || \"parent\" FROM pragma_foreign_key_check LIMIT 5",
        )
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await;
        (conn, rows)
    });
    match task.await {
        Ok((conn, Ok(rows))) => {
            let found: Vec<String> = rows.into_iter().filter_map(first_string).collect();
            if found.is_empty() {
                (Some(conn), Ok(0))
            } else {
                (
                    Some(conn),
                    Err(format!(
                        "PRAGMA foreign_key_check found rows that break a foreign key (child -> parent): {}",
                        found.join("; ")
                    )),
                )
            }
        }
        Ok((conn, Err(e))) => (Some(conn), Err(e.to_string())),
        Err(e) => (None, Err(e.to_string())),
    }
}

/// Execute one raw SQL statement on `conn`, shielding the caller from the
/// driver's panic-on-prepare path (Toasty's SQLite driver panics its connection
/// task on a malformed statement, which would otherwise abort the migrate with no
/// file/statement context). Returns the connection back (None when the panic
/// killed it — the pool evicts the dead handle on its next recycle) and the
/// result as a displayable error string.
async fn exec_shielded(
    conn: toasty::db::Connection,
    sql: String,
) -> (
    Option<toasty::db::Connection>,
    std::result::Result<u64, String>,
) {
    let task = tokio::spawn(async move {
        let mut conn = conn;
        let result = toasty::sql::statement(sql).exec(&mut conn).await;
        (conn, result)
    });
    match task.await {
        Ok((conn, Ok(count))) => (Some(conn), Ok(count)),
        Ok((conn, Err(e))) => (Some(conn), Err(e.to_string())),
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
            (None, Err(detail))
        }
    }
}

/// Split a migration file into executable statements: `--` comments are stripped
/// (outside string literals), statements end at `;` (outside string literals and
/// quoted identifiers), and blank results are dropped.
fn split_statements(text: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let mut in_single = false; // '…' string literal ('' escapes toggle twice — harmless)
    let mut in_double = false; // "…" quoted identifier

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(c);
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(c);
            }
            '-' if !in_single && !in_double && chars.peek() == Some(&'-') => {
                // A `--` comment: skip to end of line.
                for c in chars.by_ref() {
                    if c == '\n' {
                        current.push('\n');
                        break;
                    }
                }
            }
            ';' if !in_single && !in_double => {
                let stmt = current.trim();
                if !stmt.is_empty() {
                    statements.push(stmt.to_string());
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    let stmt = current.trim();
    if !stmt.is_empty() {
        statements.push(stmt.to_string());
    }
    statements
}

fn connect_err(e: toasty::Error) -> Error {
    Error::internal(format!("could not acquire a database connection: {e}"))
}

/// [`Repo::sql_backend`], with the unsupported case as an explicit, actionable error.
fn sql_backend(repo: &Repo) -> Result<SqlBackend> {
    repo.sql_backend().map_err(|scheme| {
        refuse(format!(
            "migrations are not supported on the `{scheme}` backend \
             (supported: sqlite, postgres)"
        ))
    })
}

// ---------------------------------------------------------------------------
// The `db` / `schema` CLI hook
// ---------------------------------------------------------------------------

/// The `main()` hook that turns an onrush app binary into its own migration and
/// schema-introspection tool.
///
/// When the process arguments (after argv0) start with `db`, this connects a repo
/// from `config.database_url` with **every** declared model
/// (`Repo::builder().register_all()`) — and deliberately **without**
/// `sync_schema` — runs the subcommand against [`migrations_dir_for`], prints
/// human-friendly output, and returns `Some(exit_code)` for the caller to
/// `std::process::exit` with. When they start with `schema`, it dumps every
/// registered resource schema (fields, constraints, relationships, identities,
/// actions, private columns) from the in-process inventory — a human summary by
/// default, full JSON with `--json` (the same shape `onrush-introspect`'s
/// `describe_resource` MCP tool returns, see [`schema_json`](crate::schema_json))
/// — without touching the database at all. Any other arguments return `None`:
/// serve as usual.
///
/// ```no_run
/// # async fn demo() -> onrush_core::Result<()> {
/// let config = onrush_core::Config::from_env()?;
/// if let Some(code) = onrush_orm::migrations::maybe_run_cli(&config).await? {
///     std::process::exit(code);
/// }
/// # Ok(())
/// # }
/// ```
///
/// Subcommands: `db baseline [name] [--catch-up]` (adopt migrations: write the first
/// migration, a `CREATE TABLE` for every model, and record it as applied when the
/// database already has the tables), `db mark-applied <version>`, `db diff [name]` (write a reviewed migration — and its `.down.sql`
/// rollback payload — from the model/catalog diff, or report "schema is up to
/// date"), `db migrate` (apply pending files), `db rollback [n]` (undo the newest
/// applied versions via their down files), `db check` (strict schema check), `db status` (list versions and whether
/// each is applied, flagging versions without a down file), `schema [--json]`
/// (dump the registered resource schemas).
pub async fn maybe_run_cli(config: &onrush_core::Config) -> Result<Option<i32>> {
    let vars: std::collections::HashMap<String, String> = std::env::vars().collect();
    run_cli(Some(config), |url| async move {
        connect_with_pool_vars(Repo::builder().register_all(), &url, &vars).await
    })
    .await
}

/// The repo of the old hook: `builder` (every registered model) with the pool variables of
/// `vars`.
async fn connect_with_pool_vars(
    builder: crate::RepoBuilder,
    url: &str,
    vars: &std::collections::HashMap<String, String>,
) -> Result<Repo> {
    builder
        .pool(crate::PoolOptions::from_env_map(vars)?)
        .connect(url)
        .await
}

/// [`maybe_run_cli`] for an app that connects its own repo, and that needs no cookie secret
/// to run a `db` command.
///
/// Call it **first** in `main`, before `Config::from_env()`. When the process arguments
/// start with `db` (or `schema`), it reads only `DATABASE_URL` and `RUSH_ENV`
/// ([`Config::database_url_from_env`](onrush_core::Config::database_url_from_env)), so
/// `RUSH_ENV=production <app> db migrate` works with no `SECRET_KEY_BASE`. It connects
/// through `connect`, the repo builder of the app (the scaffold's `connect_repo`), so the
/// command sees the same pool limits, claims and choices as the server. It prints a
/// refusal, a bad variable or a failed connect as one line, `error: <advice>`, and returns
/// exit code `1`.
///
/// ```no_run
/// # use onrush_core::Config;
/// # async fn connect_repo(url: &str) -> onrush_core::Result<onrush_orm::Repo> { unimplemented!() }
/// # async fn demo() -> onrush_core::Result<()> {
/// if let Some(code) = onrush_orm::migrations::maybe_run_cli_with(|url| async move {
///     connect_repo(&url).await
/// })
/// .await?
/// {
///     std::process::exit(code);
/// }
/// let config = Config::from_env()?;
/// # Ok(())
/// # }
/// ```
pub async fn maybe_run_cli_with<F, Fut>(connect: F) -> Result<Option<i32>>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Repo>>,
{
    run_cli(None, connect).await
}

/// The text of an error before the command runs (a bad variable, a failed connect): the
/// advice, with no `Internal(..)` wrapper.
fn setup_message(error: &Error) -> String {
    match error {
        Error::Internal(inner) => format!("{inner:#}"),
        other => other.to_string(),
    }
}

async fn run_cli<F, Fut>(config: Option<&onrush_core::Config>, connect: F) -> Result<Option<i32>>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Repo>>,
{
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `schema` reads the resource inventory only — no database connection.
    if let Some(code) = run_schema_cli(&args) {
        return Ok(Some(code));
    }
    let Some(command) = DbCommand::parse(&args) else {
        return Ok(None);
    };

    let command = match command {
        Ok(command) => command,
        Err(usage) => {
            eprintln!("{usage}");
            return Ok(Some(2));
        }
    };

    if matches!(command, DbCommand::Copy { .. }) {
        return Ok(Some(run_copy_cli(command).await?));
    }

    // An old hook passes the config of the app; the new one reads only `RUSH_ENV` and
    // `DATABASE_URL`, so a `db` command needs no cookie secret.
    let url = match config {
        Some(config) => config
            .require_persistent_database()
            .map(|()| config.database_url.clone()),
        None => onrush_core::Config::database_url_from_env(),
    };
    let url = match url {
        Ok(url) => url,
        Err(e) => {
            eprintln!("error: {}", setup_message(&e));
            return Ok(Some(1));
        }
    };
    let repo = match connect(url).await {
        Ok(repo) => repo,
        Err(e) => {
            eprintln!("error: {}", setup_message(&e));
            return Ok(Some(1));
        }
    };
    let dir = if matches!(command, DbCommand::Baseline { .. }) {
        baseline_dir_for(&repo)
    } else {
        migrations_dir_for(&repo)
    };

    let code = match run_db_command(&repo, &dir, command).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {}", cli_message(&e));
            1
        }
    };
    Ok(Some(code))
}

/// A parsed `db …` invocation. Split from [`maybe_run_cli`] so dispatch is
/// unit-testable without touching the process environment.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DbCommand {
    Check,
    Diff {
        name: String,
    },
    Baseline {
        name: String,
        catch_up: bool,
    },
    MarkApplied {
        version: String,
        catch_up: bool,
        force: bool,
    },
    Migrate,
    Rehash {
        version: String,
    },
    Rollback {
        steps: usize,
    },
    Status,
    /// `db copy --from <url> --to <url>`: needs no `DATABASE_URL`.
    Copy {
        from: String,
        to: String,
        truncate: bool,
        batch: Option<usize>,
        tables: Vec<String>,
        skip: Vec<String>,
    },
}

impl DbCommand {
    /// `None` when the arguments aren't a `db` invocation at all (serve as usual);
    /// `Some(Err(usage))` when they are but don't parse.
    fn parse(args: &[String]) -> Option<std::result::Result<DbCommand, String>> {
        if args.first().map(String::as_str) != Some("db") {
            return None;
        }
        let usage = || {
            "usage: <app> db <diff [name] | baseline [name] [--catch-up] | mark-applied <version> [--catch-up] [--force] | rehash <version> | migrate | rollback [n] | status | check | copy --from <url> --to <url> [--truncate] [--table <name>] [--skip <name>] [--batch <rows>]>\n  \
             diff      compare models against the live schema; write migrations/<ts>_<name>.sql\n            \
             plus its <ts>_<name>.down.sql rollback payload\n  \
             baseline  write the first migration (a CREATE TABLE for every model); record it as\n            \
             applied when the database already has the tables; --catch-up first adds\n            \
             the columns and indexes the database lacks\n  \
             mark-applied  record a migration as applied without running it, after a check of\n            \
             the tables, columns, NOT NULL and keys of the file (--force skips the check);\n            \
             --catch-up first adds the columns and indexes the database lacks (baseline only)\n  \
             rehash    record the checksum of an edited applied migration as it is on disk now\n  \
             migrate   apply pending migrations/*.sql (records each, with its checksum, in schema_migrations)\n  \
             rollback  undo the newest n applied versions (default 1) via their *.down.sql files\n  \
             status    list migrations and whether each is applied (and has a down file, or changed)\n  \
             copy      copy every table of the database at --from into the database at --to\n            \
             (both need the schema already; the target must be empty unless --truncate)"
                .to_string()
        };
        Some(match args.get(1).map(String::as_str) {
            Some("diff") => match args.get(2) {
                Some(name) if args.len() == 3 => Ok(DbCommand::Diff { name: name.clone() }),
                None => Ok(DbCommand::Diff {
                    name: "schema_diff".to_string(),
                }),
                _ => Err(usage()),
            },
            Some("baseline") => {
                let mut name = None;
                let mut catch_up = false;
                let mut bad = false;
                for arg in &args[2..] {
                    match arg.as_str() {
                        "--catch-up" => catch_up = true,
                        other if !other.starts_with('-') && name.is_none() => {
                            name = Some(other.to_string());
                        }
                        _ => bad = true,
                    }
                }
                if bad {
                    Err(usage())
                } else {
                    Ok(DbCommand::Baseline {
                        name: name.unwrap_or_else(|| "baseline".to_string()),
                        catch_up,
                    })
                }
            }
            Some("mark-applied") => {
                let mut version = None;
                let mut catch_up = false;
                let mut force = false;
                let mut bad = false;
                for arg in &args[2..] {
                    match arg.as_str() {
                        "--catch-up" => catch_up = true,
                        "--force" => force = true,
                        other if !other.starts_with('-') && version.is_none() => {
                            version = Some(other.to_string());
                        }
                        _ => bad = true,
                    }
                }
                match version {
                    Some(version) if !(bad || catch_up && force) => Ok(DbCommand::MarkApplied {
                        version,
                        catch_up,
                        force,
                    }),
                    _ => Err(usage()),
                }
            }
            Some("migrate") if args.len() == 2 => Ok(DbCommand::Migrate),
            Some("rehash") => match args.get(2) {
                Some(version) if args.len() == 3 && !version.starts_with('-') => {
                    Ok(DbCommand::Rehash {
                        version: version.clone(),
                    })
                }
                _ => Err(usage()),
            },
            Some("rollback") => match args.get(2) {
                None => Ok(DbCommand::Rollback { steps: 1 }),
                Some(n) if args.len() == 3 => match n.parse::<usize>() {
                    Ok(steps) if steps >= 1 => Ok(DbCommand::Rollback { steps }),
                    _ => Err(usage()),
                },
                _ => Err(usage()),
            },
            Some("check") if args.len() == 2 => Ok(DbCommand::Check),
            Some("status") if args.len() == 2 => Ok(DbCommand::Status),
            Some("copy") => parse_copy(&args[2..]).ok_or_else(usage),
            _ => Err(usage()),
        })
    }
}

/// The arguments of `db copy`. `None` when they do not parse.
fn parse_copy(args: &[String]) -> Option<DbCommand> {
    let (mut from, mut to, mut batch) = (None, None, None);
    let (mut truncate, mut tables, mut skip) = (false, Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--truncate" => truncate = true,
            "--from" => from = Some(it.next()?.clone()),
            "--to" => to = Some(it.next()?.clone()),
            "--table" => tables.push(it.next()?.clone()),
            "--skip" => skip.push(it.next()?.clone()),
            "--batch" => batch = Some(it.next()?.parse::<usize>().ok().filter(|n| *n >= 1)?),
            _ => return None,
        }
    }
    Some(DbCommand::Copy {
        from: from?,
        to: to?,
        truncate,
        batch,
        tables,
        skip,
    })
}

/// A URL for `db copy`: the `sqlite://name` mistake is fixed, and a SQLite file that does not
/// exist is refused (the driver would create an empty one, and the copy would fail on a missing
/// table far from the cause).
fn copy_url(role: &str, raw: &str) -> Result<String> {
    let url = onrush_core::Config::normalize_sqlite_url(raw).unwrap_or_else(|| raw.to_string());
    if let Some(path) = url.strip_prefix("sqlite:")
        && !path.is_empty()
        && !path.starts_with(':')
    {
        let file = path.split('?').next().unwrap_or(path);
        if !Path::new(file).exists() {
            return Err(Error::internal(format!(
                "--{role}: the SQLite file `{file}` does not exist. Create the schema first (`rush db migrate`)"
            )));
        }
    }
    Ok(url)
}

/// `db copy`: connects its own two repos, so it needs no `DATABASE_URL`.
async fn run_copy_cli(command: DbCommand) -> Result<i32> {
    // Every failure is one `error:` line (no `Debug` dump of the error from `main`).
    match copy_cli(command).await {
        Ok(report) => {
            for t in &report.emptied {
                println!("emptied {} first: it held {} rows", t.table, t.rows);
            }
            for c in &report.counters {
                println!("counter {}.{} now at {}", c.table, c.column, c.value);
            }
            if !report.not_copied.is_empty() {
                println!("not copied: {}", report.not_copied.join(", "));
            }
            println!(
                "done: {} tables, {} rows",
                report.tables.len(),
                report.total_rows()
            );
            Ok(0)
        }
        Err(e) => {
            eprintln!("error: {}", cli_message(&e));
            Ok(1)
        }
    }
}

/// A connection error that names its side, without a second `internal error:` prefix.
fn side_error(side: &str, e: Error) -> Error {
    let text = cli_message(&e);
    let text = text.strip_prefix("internal error: ").unwrap_or(&text);
    refuse(format!("{side}: {text}"))
}

async fn copy_cli(command: DbCommand) -> Result<crate::copy::CopyReport> {
    let DbCommand::Copy {
        from,
        to,
        truncate,
        batch,
        tables,
        skip,
    } = command
    else {
        unreachable!("only a copy command gets here")
    };
    let (from, to) = (copy_url("from", &from)?, copy_url("to", &to)?);
    // The message names the side; the URL is not printed (it can hold a password).
    let source = Repo::builder()
        .register_all()
        .connect(&from)
        .await
        .map_err(|e| side_error("--from", e))?;
    let target = Repo::builder()
        .register_all()
        .connect(&to)
        .await
        .map_err(|e| side_error("--to", e))?;
    let mut options = crate::copy::CopyOptions::new()
        .truncate(truncate)
        .on_progress(|t| println!("copied {}: {} rows", t.table, t.rows));
    if let Some(batch) = batch {
        options = options.batch_rows(batch);
    }
    for name in tables {
        options = options.table(name);
    }
    for name in skip {
        options = options.skip_table(name);
    }
    let report = crate::copy::copy_database(&source, &target, options).await?;
    Ok(report)
}

/// Run one `db` subcommand, printing human-friendly output.
async fn run_db_command(repo: &Repo, dir: &Path, command: DbCommand) -> Result<()> {
    match command {
        DbCommand::Baseline { name, catch_up } => {
            let report = baseline(repo, dir, &name, catch_up).await?;
            println!("wrote {}", report.path.display());
            println!(
                "wrote {} (rollback payload)",
                report.path.with_extension("down.sql").display()
            );
            match report.outcome {
                BaselineOutcome::Pending => println!(
                    "the database has no model tables: the baseline is pending. \
                     `rush db migrate` creates them."
                ),
                BaselineOutcome::Recorded => println!(
                    "the database already matches the models: recorded {} as applied \
                     (not run)",
                    report.version
                ),
                BaselineOutcome::CaughtUp(statements) => {
                    println!(
                        "added {} statement{} to the database, then recorded {} as applied",
                        statements.len(),
                        plural(statements.len()),
                        report.version
                    );
                    for note in &report.notes {
                        println!("review: {note}");
                    }
                }
            }
        }
        DbCommand::MarkApplied {
            version,
            catch_up: false,
            force,
        } => {
            // Print the full name that a timestamp or a prefix resolved to.
            let version = resolve_migration(dir, &version)?.0;
            if force {
                mark_applied_unchecked(repo, dir, &version).await?;
            } else {
                mark_applied(repo, dir, &version).await?;
            }
            println!("recorded {version} as applied (not run)");
        }
        DbCommand::MarkApplied {
            version,
            catch_up: true,
            ..
        } => {
            let version = resolve_migration(dir, &version)?.0;
            let done = mark_applied_catch_up(repo, dir, &version).await?;
            println!(
                "added {} statement{} to the database, then recorded {version} as applied (not run)",
                done.statements.len(),
                plural(done.statements.len())
            );
            for note in &done.notes {
                println!("review: {note}");
            }
        }
        DbCommand::Diff { name } => {
            check_ready_for_diff(repo, dir).await?;
            let plan = diff_for_dir(repo, dir).await?;
            if plan.is_empty() {
                println!("schema is up to date");
            } else {
                let path = write_migration(dir, &name, &plan)?;
                println!("wrote {}", path.display());
                println!(
                    "wrote {} (rollback payload)",
                    path.with_extension("down.sql").display()
                );
                println!("{}", plan.summary());
                for note in backfill_notes(&plan) {
                    println!("review: {note}");
                }
                if is_irreversible(&plan.to_down_sql()) {
                    println!(
                        "note: the down file has `{IRREVERSIBLE_MARKER}` markers — `db rollback` \
                         will refuse this version until they're resolved"
                    );
                }
                println!("review the file (especially `-- review:` comments), then apply it:");
                println!("  rush db migrate");
                for (other, other_dir) in plan
                    .dialect
                    .map(|d| other_dialect_reminders(dir, d, &name))
                    .unwrap_or_default()
                {
                    println!(
                        "note: {} holds the migrations of {other}. This model change needs a file \
                         there too: run `rush db diff {name}` against that database \
                         (DATABASE_URL=…). The two directories drift otherwise.",
                        other_dir.display()
                    );
                }
            }
        }
        DbCommand::Rehash { version } => {
            let version = resolve_migration(dir, &version)?.0;
            rehash(repo, dir, &version).await?;
            println!("recorded the checksum of {version} as it is on disk now (not run)");
        }
        DbCommand::Migrate => {
            let report = migrate(repo, dir).await?;
            for version in &report.checksums_recorded {
                println!(
                    "note: recorded the checksum of {version} as the file is now (the ledger had none)"
                );
            }
            if report.applied.is_empty() {
                println!(
                    "nothing to apply ({} already applied)",
                    report.previously_applied
                );
            } else {
                for version in &report.applied {
                    println!("applied {version}");
                }
                println!(
                    "{} applied, {} previously applied",
                    report.applied.len(),
                    report.previously_applied
                );
            }
        }
        DbCommand::Rollback { steps } => {
            let report = rollback(repo, dir, steps).await?;
            if report.rolled_back.is_empty() {
                println!("nothing to roll back");
            } else {
                for version in &report.rolled_back {
                    println!("rolled back {version}");
                }
                println!("{} rolled back", report.rolled_back.len());
            }
        }
        DbCommand::Copy { .. } => unreachable!("`maybe_run_cli` runs `db copy` before this"),
        DbCommand::Check => {
            repo.check_schema_strict().await?;
            println!("ok   Registered models and database schema");
        }
        DbCommand::Status => {
            let rows = status(repo, dir).await?;
            if rows.is_empty() {
                println!("no migrations in {}", dir.display());
            } else {
                for row in rows {
                    println!(
                        "{} {}{}{}",
                        if row.applied { "applied" } else { "pending" },
                        row.version,
                        if row.has_down { "" } else { "  (no down file)" },
                        if row.modified {
                            "  (modified since it was applied)"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The `schema` subcommand
// ---------------------------------------------------------------------------

/// [`maybe_run_cli`]'s `schema` dispatch, split out so it's unit-testable without
/// touching the process arguments. `None` when the arguments aren't a `schema`
/// invocation at all (serve as usual).
fn run_schema_cli(args: &[String]) -> Option<i32> {
    if args.first().map(String::as_str) != Some("schema") {
        return None;
    }
    match args.get(1).map(String::as_str) {
        None => {
            print!("{}", render_schemas_human(&crate::schemas()));
            Some(0)
        }
        Some("--json") if args.len() == 2 => {
            println!("{}", render_schemas_json(&crate::schemas()));
            Some(0)
        }
        _ => {
            eprintln!(
                "usage: <app> schema [--json]\n  \
                 print every registered resource schema (fields, constraints, relationships,\n  \
                 identities, actions, private columns) — human summary by default, full JSON \
                 with --json"
            );
            Some(2)
        }
    }
}

/// All registered schemas as a pretty-printed JSON array — each element is the
/// [`schema_json`](crate::schema_json) shape `onrush-introspect`'s
/// `describe_resource` returns.
fn render_schemas_json(schemas: &[&ResourceSchema]) -> String {
    let v: Vec<serde_json::Value> = schemas.iter().map(|s| crate::schema_json(s)).collect();
    serde_json::to_string_pretty(&v).unwrap_or_else(|_| "[]".to_string())
}

/// The human `schema` summary: one block per resource — aligned fields with their
/// constraints, then relationships, identities, private columns, and actions
/// (sections with nothing to say are omitted).
fn render_schemas_human(schemas: &[&ResourceSchema]) -> String {
    if schemas.is_empty() {
        return "no resources registered — declare models with `#[derive(Resource)]`\n".to_string();
    }
    let mut out = String::new();
    for (i, s) in schemas.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let _ = writeln!(out, "{}", s.name);
        if !s.fields.is_empty() {
            let name_w = s.fields.iter().map(|f| f.name.len()).max().unwrap_or(0);
            let ty_w = s
                .fields
                .iter()
                .map(|f| field_type_label(f.field_type).len())
                .max()
                .unwrap_or(0);
            let _ = writeln!(out, "  fields:");
            for f in s.fields {
                let constraints = f
                    .constraints
                    .iter()
                    .map(constraint_label)
                    .collect::<Vec<_>>()
                    .join(", ");
                let line = format!(
                    "    {:<name_w$}  {:<ty_w$}  {constraints}",
                    f.name,
                    field_type_label(f.field_type),
                );
                let _ = writeln!(out, "{}", line.trim_end());
            }
        }
        if !s.relationships.is_empty() {
            let _ = writeln!(out, "  relationships:");
            for r in s.relationships {
                let fk = r
                    .foreign_key
                    .map(|k| format!(", key {k}"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "    {} -> {} ({}{fk})",
                    r.name,
                    r.target,
                    rel_kind_label(r.kind)
                );
            }
        }
        if !s.identities.is_empty() {
            let list = s
                .identities
                .iter()
                .map(|i| {
                    if i.fields == [i.name] {
                        i.name.to_string()
                    } else {
                        format!("{} ({})", i.name, i.fields.join(", "))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "  identities: {list}");
        }
        if !s.private.is_empty() {
            let _ = writeln!(out, "  private: {}", s.private.join(", "));
        }
        let actions = s
            .actions
            .iter()
            .map(|a| a.name)
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  actions: {actions}");
    }
    out
}

/// The human label for a field's scalar kind (the serialized snake_case names).
fn field_type_label(t: FieldType) -> &'static str {
    match t {
        FieldType::Text => "text",
        FieldType::Integer => "integer",
        FieldType::Float => "float",
        FieldType::Bool => "bool",
        FieldType::DateTime => "datetime",
        FieldType::Decimal => "decimal",
        FieldType::Numeric => "numeric",
        FieldType::Uuid => "uuid",
    }
}

/// A constraint in the `#[rush(...)]` / `gen resource {…}` spelling, so the dump
/// reads back as the syntax that declares it.
fn constraint_label(c: &Constraint) -> String {
    match c {
        Constraint::Required => "required".to_string(),
        Constraint::MinLen(n) => format!("min_length={n}"),
        Constraint::MaxLen(n) => format!("max_length={n}"),
        Constraint::Min(n) => format!("min={n}"),
        Constraint::Max(n) => format!("max={n}"),
        Constraint::MinNumeric(t) => format!("min={t}"),
        Constraint::MaxNumeric(t) => format!("max={t}"),
        Constraint::Email => "email".to_string(),
        Constraint::Url => "url".to_string(),
        Constraint::OneOf(vals) => format!("one_of={}", vals.join("|")),
        Constraint::ReadOnly => "readonly".to_string(),
        Constraint::Textarea => "textarea".to_string(),
        Constraint::References(t) => format!("references={t}"),
        Constraint::Scale(n) => format!("scale={n}"),
        Constraint::Default(d) => format!("default={}", d.to_input_text()),
    }
}

/// The human label for a relationship's shape.
fn rel_kind_label(k: RelKind) -> &'static str {
    match k {
        RelKind::BelongsTo => "belongs_to",
        RelKind::HasOne => "has_one",
        RelKind::HasMany => "has_many",
        RelKind::ManyToMany => "many_to_many",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The old hook (`maybe_run_cli(&config)`) reads the pool variables too.
    #[tokio::test]
    async fn the_old_hook_reads_the_pool_variables() {
        let vars = |size: &str| {
            std::collections::HashMap::from([("DATABASE_POOL_SIZE".to_string(), size.to_string())])
        };
        // A file: an in-memory SQLite database always has a pool of one.
        let dir = std::env::temp_dir().join(format!("onrush-old-hook-pool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}", dir.join("pool.db").display());
        let repo = connect_with_pool_vars(Repo::builder(), &url, &vars("3"))
            .await
            .unwrap();
        assert_eq!(repo.db().pool().status().max_size, 3);
        drop(repo);
        std::fs::remove_dir_all(&dir).ok();
        let err = connect_with_pool_vars(Repo::builder(), "sqlite::memory:", &vars("0"))
            .await
            .err()
            .expect("a pool size of 0 is refused");
        assert!(err.is_refusal(), "{err:?}");
    }

    #[test]
    fn a_refusal_prints_as_its_advice_and_a_bug_keeps_the_label() {
        let refusal = refuse("run `rush db migrate` first");
        assert_eq!(cli_message(&refusal), "run `rush db migrate` first");
        // On the wire it is still the same 500 as before.
        assert_eq!(refusal.status_code(), 500);
        assert_eq!(
            cli_message(&Error::internal("boom")),
            "internal error: boom"
        );
        // Other variants print as they do.
        assert_eq!(cli_message(&Error::bad_request("no")), "bad request: no");
        // The message of `side_error` is a refusal too, with no second label.
        let side = side_error("--to", refuse("the schema is old"));
        assert_eq!(cli_message(&side), "--to: the schema is old");
    }

    #[test]
    fn pin_migration_timestamp_formats_at_fixed_instants() {
        for (secs, version, applied_at) in [
            (0, "19700101000000", "1970-01-01T00:00:00Z"),
            (1_700_000_000, "20231114221320", "2023-11-14T22:13:20Z"),
            (1_704_164_645, "20240102030405", "2024-01-02T03:04:05Z"),
            (1_709_164_799, "20240228235959", "2024-02-28T23:59:59Z"),
            (4_102_444_799, "20991231235959", "2099-12-31T23:59:59Z"),
        ] {
            assert_eq!(version_timestamp_at(secs), version, "version at {secs}");
            assert_eq!(applied_at_text(secs), applied_at, "applied_at at {secs}");
        }
        // The live clock goes through the same formatter: 14 digits.
        let now = utc_version_timestamp();
        assert_eq!(now.len(), 14);
        assert!(now.bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn split_statements_strips_comments_and_honors_strings() {
        let sql = "-- header comment\n\
                   CREATE TABLE t (x TEXT NOT NULL DEFAULT ''); -- trailing\n\
                   -- review: ALTER TABLE t DROP COLUMN y;\n\
                   INSERT INTO t (x) VALUES ('semi; colon -- not a comment');\n";
        let stmts = split_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0], "CREATE TABLE t (x TEXT NOT NULL DEFAULT '')");
        assert_eq!(
            stmts[1],
            "INSERT INTO t (x) VALUES ('semi; colon -- not a comment')"
        );
    }

    #[test]
    fn created_tables_and_dialect_headers_are_read() {
        let sql = "-- Migration\n-- dialect: postgres (note)\n\nCREATE TABLE \"a_b\" (id INT);\n\
                   CREATE INDEX i ON a_b(id);\nCREATE TABLE IF NOT EXISTS c (id INT);";
        assert_eq!(
            created_tables(sql),
            vec!["a_b".to_string(), "c".to_string()]
        );
        assert_eq!(file_dialect(sql), Some("postgres"));
        // The header counts only in the leading comment block.
        assert_eq!(
            file_dialect("CREATE TABLE t (id INT);\n-- dialect: sqlite"),
            None
        );
        assert_eq!(file_dialect("-- no header\nSELECT 1;"), None);
    }

    #[test]
    fn split_statements_empty_input_is_empty() {
        assert!(split_statements("").is_empty());
        assert!(split_statements("-- only comments\n-- more\n").is_empty());
        assert!(split_statements(" ;;; ").is_empty());
    }

    #[test]
    fn db_command_parsing() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Not a `db` invocation at all → None (the app serves as usual).
        assert!(DbCommand::parse(&s(&[])).is_none());
        assert_eq!(
            DbCommand::parse(&s(&[
                "db",
                "copy",
                "--from",
                "sqlite:a.db",
                "--to",
                "postgres://x/y",
                "--truncate",
                "--table",
                "t1",
                "--skip",
                "onrush_jobs",
                "--batch",
                "50",
            ]))
            .unwrap()
            .unwrap(),
            DbCommand::Copy {
                from: "sqlite:a.db".into(),
                to: "postgres://x/y".into(),
                truncate: true,
                batch: Some(50),
                tables: vec!["t1".into()],
                skip: vec!["onrush_jobs".into()],
            }
        );
        for bad in [
            &["db", "copy"][..],
            &["db", "copy", "--from", "a"],
            &["db", "copy", "--from", "a", "--to"],
            &["db", "copy", "--from", "a", "--to", "b", "--batch", "0"],
            &["db", "copy", "--from", "a", "--to", "b", "--nope"],
        ] {
            assert!(DbCommand::parse(&s(bad)).unwrap().is_err(), "{bad:?}");
        }
        assert!(DbCommand::parse(&s(&["serve"])).is_none());
        // `rehash` takes exactly one version.
        assert_eq!(
            DbCommand::parse(&s(&["db", "rehash", "20270101000000_x"]))
                .unwrap()
                .unwrap(),
            DbCommand::Rehash {
                version: "20270101000000_x".into()
            }
        );
        for bad in [
            &["db", "rehash"][..],
            &["db", "rehash", "--force"],
            &["db", "rehash", "a", "b"],
        ] {
            assert!(DbCommand::parse(&s(bad)).unwrap().is_err(), "{bad:?}");
        }
        // Adopting migrations: the name and `--catch-up` in any order.
        assert_eq!(
            DbCommand::parse(&s(&["db", "baseline"])).unwrap().unwrap(),
            DbCommand::Baseline {
                name: "baseline".into(),
                catch_up: false
            }
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "baseline", "--catch-up", "first"]))
                .unwrap()
                .unwrap(),
            DbCommand::Baseline {
                name: "first".into(),
                catch_up: true
            }
        );
        assert!(
            DbCommand::parse(&s(&["db", "baseline", "--nope"]))
                .unwrap()
                .is_err()
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "mark-applied", "20260101000000_x"]))
                .unwrap()
                .unwrap(),
            DbCommand::MarkApplied {
                version: "20260101000000_x".into(),
                catch_up: false,
                force: false
            }
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "mark-applied", "20260101000000_x", "--force"]))
                .unwrap()
                .unwrap(),
            DbCommand::MarkApplied {
                version: "20260101000000_x".into(),
                catch_up: false,
                force: true
            }
        );
        assert!(
            DbCommand::parse(&s(&[
                "db",
                "mark-applied",
                "20260101000000_x",
                "--force",
                "--catch-up"
            ]))
            .unwrap()
            .is_err()
        );
        assert_eq!(
            DbCommand::parse(&s(&[
                "db",
                "mark-applied",
                "--catch-up",
                "20260101000000_x"
            ]))
            .unwrap()
            .unwrap(),
            DbCommand::MarkApplied {
                version: "20260101000000_x".into(),
                catch_up: true,
                force: false
            }
        );
        assert!(
            DbCommand::parse(&s(&["db", "mark-applied"]))
                .unwrap()
                .is_err()
        );
        assert!(
            DbCommand::parse(&s(&["db", "mark-applied", "--catch-up"]))
                .unwrap()
                .is_err()
        );
        // The three subcommands.
        assert_eq!(
            DbCommand::parse(&s(&["db", "migrate"])).unwrap().unwrap(),
            DbCommand::Migrate
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "status"])).unwrap().unwrap(),
            DbCommand::Status
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "diff"])).unwrap().unwrap(),
            DbCommand::Diff {
                name: "schema_diff".into()
            }
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "diff", "add_x"]))
                .unwrap()
                .unwrap(),
            DbCommand::Diff {
                name: "add_x".into()
            }
        );
        // `db rollback [n]` — default 1, explicit positive counts only.
        assert_eq!(
            DbCommand::parse(&s(&["db", "rollback"])).unwrap().unwrap(),
            DbCommand::Rollback { steps: 1 }
        );
        assert_eq!(
            DbCommand::parse(&s(&["db", "rollback", "3"]))
                .unwrap()
                .unwrap(),
            DbCommand::Rollback { steps: 3 }
        );
        assert!(
            DbCommand::parse(&s(&["db", "rollback", "0"]))
                .unwrap()
                .is_err()
        );
        assert!(
            DbCommand::parse(&s(&["db", "rollback", "two"]))
                .unwrap()
                .is_err()
        );
        assert!(
            DbCommand::parse(&s(&["db", "rollback", "1", "x"]))
                .unwrap()
                .is_err()
        );
        // `db` with a bogus subcommand → usage error (Some(Err)).
        assert!(DbCommand::parse(&s(&["db"])).unwrap().is_err());
        assert!(DbCommand::parse(&s(&["db", "nuke"])).unwrap().is_err());
        assert!(
            DbCommand::parse(&s(&["db", "migrate", "extra"]))
                .unwrap()
                .is_err()
        );
        // The usage text teaches the new subcommand.
        let usage = DbCommand::parse(&s(&["db", "nuke"])).unwrap().unwrap_err();
        assert!(usage.contains("rollback [n]"), "{usage}");
        assert!(usage.contains("down.sql"), "{usage}");
    }

    #[test]
    fn an_added_integer_column_is_spelled_as_create_table_spells_it() {
        use toasty::schema::db::Type;
        // SQLite: Toasty's own serializer writes `INTEGER` for every signed width.
        for size in [1u8, 2, 4, 8] {
            assert_eq!(
                render_type(SqlBackend::Sqlite, "t", "c", &Type::Integer(size)).unwrap(),
                "INTEGER"
            );
        }
        // PostgreSQL keeps the width.
        let pg = |size| render_type(SqlBackend::Postgres, "t", "c", &Type::Integer(size)).unwrap();
        assert_eq!(
            (pg(2), pg(4), pg(8)),
            ("SMALLINT".into(), "INTEGER".into(), "BIGINT".into())
        );
    }

    #[test]
    fn down_sql_reverses_creates_and_adds_and_flags_the_rest() {
        let plan = MigrationPlan {
            dialect: None,
            tables: vec![
                TableChanges {
                    table: "widgets".into(),
                    statements: vec![
                        "CREATE TABLE \"widgets\" (\"id\" INTEGER, \"slug\" TEXT)".into(),
                        "CREATE UNIQUE INDEX \"index_widgets_by_slug\" ON \"widgets\" (\"slug\")"
                            .into(),
                    ],
                    review: Vec::new(),
                    rebuild: None,
                    restore_keys: Vec::new(),
                },
                TableChanges {
                    table: "gadgets".into(),
                    statements: vec![
                        "ALTER TABLE \"gadgets\" ADD COLUMN \"subtitle\" TEXT NOT NULL DEFAULT ''"
                            .into(),
                        "ALTER TABLE \"gadgets\" ADD COLUMN \"hits\" BIGINT NOT NULL DEFAULT 0"
                            .into(),
                    ],
                    review: Vec::new(),
                    rebuild: None,
                    restore_keys: Vec::new(),
                },
            ],
        };
        let down = plan.to_down_sql();
        // Tables reverse: gadgets' drops come before widgets' DROP TABLE; columns
        // reverse too (hits before subtitle).
        let pos = |needle: &str| {
            down.find(needle)
                .unwrap_or_else(|| panic!("{needle}\n{down}"))
        };
        assert!(
            pos("ALTER TABLE \"gadgets\" DROP COLUMN \"hits\";")
                < pos("ALTER TABLE \"gadgets\" DROP COLUMN \"subtitle\";"),
            "{down}"
        );
        assert!(
            pos("DROP COLUMN \"subtitle\";") < pos("DROP TABLE \"widgets\";"),
            "{down}"
        );
        // One DROP TABLE covers the CREATE TABLE and its index — no DROP INDEX.
        assert!(!down.contains("DROP INDEX"), "{down}");
        assert!(!is_irreversible(&down), "{down}");

        // A statement with no clean reverse becomes a commented marker that flags
        // the whole file.
        let odd = MigrationPlan {
            dialect: None,
            tables: vec![TableChanges {
                table: "odd".into(),
                statements: vec!["UPDATE \"odd\" SET x = 1".into()],
                review: Vec::new(),
                rebuild: None,
                restore_keys: Vec::new(),
            }],
        };
        let down = odd.to_down_sql();
        assert!(
            down.contains("-- irreversible: no clean reverse for: UPDATE \"odd\" SET x = 1"),
            "{down}"
        );
        assert!(is_irreversible(&down), "{down}");
        // Markers are comments — the file executes nothing.
        assert!(split_statements(&down).is_empty(), "{down}");

        // Review-only changes executed nothing in the up, so the down explains
        // there is nothing to reverse (and stays executable-statement-free).
        let review_only = MigrationPlan {
            dialect: None,
            tables: vec![TableChanges {
                table: "gadgets".into(),
                statements: Vec::new(),
                review: vec!["-- ALTER TABLE \"gadgets\" DROP COLUMN \"old\";".into()],
                rebuild: None,
                restore_keys: Vec::new(),
            }],
        };
        let down = review_only.to_down_sql();
        assert!(down.contains("nothing to reverse"), "{down}");
        assert!(split_statements(&down).is_empty(), "{down}");
        assert!(!is_irreversible(&down), "{down}");
    }

    #[test]
    fn down_sql_reverses_index_adds_on_existing_tables() {
        // A `#[unique]` added to an existing table plans ADD COLUMNs + a CREATE
        // UNIQUE INDEX; the down file must drop the index before the column it
        // covers (reverse order), and nothing is irreversible.
        let plan = MigrationPlan {
            dialect: None,
            tables: vec![TableChanges {
                table: "posts".into(),
                statements: vec![
                    "ALTER TABLE \"posts\" ADD COLUMN \"slug\" TEXT NOT NULL DEFAULT ''".into(),
                    "CREATE UNIQUE INDEX \"index_posts_by_slug\" ON \"posts\" (\"slug\")".into(),
                ],
                review: Vec::new(),
                rebuild: None,
                restore_keys: Vec::new(),
            }],
        };
        let down = plan.to_down_sql();
        let pos = |needle: &str| {
            down.find(needle)
                .unwrap_or_else(|| panic!("{needle}\n{down}"))
        };
        assert!(
            pos("DROP INDEX \"index_posts_by_slug\";")
                < pos("ALTER TABLE \"posts\" DROP COLUMN \"slug\";"),
            "{down}"
        );
        assert!(!is_irreversible(&down), "{down}");

        // The summary counts columns and indexes separately.
        assert_eq!(plan.summary(), "  posts: 1 column add, 1 index add");
    }

    #[test]
    fn reversed_nullability_flips_only_our_alter_column_shape() {
        assert_eq!(
            reversed_nullability(
                "posts",
                "ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" DROP NOT NULL"
            ),
            Some("ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" SET NOT NULL".to_string())
        );
        assert_eq!(
            reversed_nullability(
                "posts",
                "ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" SET NOT NULL"
            ),
            Some("ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" DROP NOT NULL".to_string())
        );
        // Another table, another action, an ADD COLUMN or a non-ALTER: not ours.
        for stmt in [
            "ALTER TABLE \"other\" ALTER COLUMN \"c\" SET NOT NULL",
            "ALTER TABLE \"posts\" ALTER COLUMN \"c\" TYPE TEXT",
            "ALTER TABLE \"posts\" ADD COLUMN \"c\" TEXT",
            "CREATE INDEX \"i\" ON \"posts\" (\"c\")",
        ] {
            assert_eq!(reversed_nullability("posts", stmt), None, "{stmt}");
        }
    }

    #[test]
    fn nullability_review_notes_golden_text() {
        let (stmt, notes) = nullability_change(SqlBackend::Postgres, "posts", "subtitle", false);
        assert_eq!(
            stmt.as_deref(),
            Some("ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" SET NOT NULL")
        );
        assert_eq!(
            notes,
            [
                "-- review: `posts.subtitle` becomes NOT NULL, which fails while any row holds NULL there.",
                "-- review: Backfill those rows first, e.g. UPDATE the NULLs to a default value.",
            ]
        );
        let (stmt, notes) = nullability_change(SqlBackend::Postgres, "posts", "subtitle", true);
        assert_eq!(
            stmt.as_deref(),
            Some("ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" DROP NOT NULL")
        );
        assert!(notes.is_empty());

        let (stmt, notes) = nullability_change(SqlBackend::Sqlite, "posts", "subtitle", false);
        assert_eq!(stmt, None);
        assert_eq!(
            notes,
            [
                "-- review: `posts.subtitle` is nullable in the database but NOT NULL in the model.",
                "-- review: SQLite cannot alter a column's NULL-ability, so the plan rebuilds the table (see the rebuild above).",
                "-- review: Rows that hold NULL there must be backfilled first: see the UPDATE at the start of the rebuild.",
            ]
        );
        let (_, notes) = nullability_change(SqlBackend::Sqlite, "posts", "subtitle", true);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].ends_with("is NOT NULL in the database but nullable in the model."),
            "{notes:?}"
        );
    }

    #[test]
    fn drop_review_note_lines_matches_the_drop_block() {
        let block = drop_column_review("t", "c");
        let notes = block.iter().filter(|l| l.starts_with("-- review:")).count();
        assert_eq!(notes, DROP_REVIEW_NOTE_LINES);
    }

    #[test]
    fn summary_and_down_cover_nullability_changes() {
        let set = |c: &str| format!("ALTER TABLE \"posts\" ALTER COLUMN \"{c}\" SET NOT NULL");
        let drop = |c: &str| format!("ALTER TABLE \"posts\" ALTER COLUMN \"{c}\" DROP NOT NULL");
        let pg_notes = |c: &str| nullability_change(SqlBackend::Postgres, "posts", c, false).1;
        let plan = |statements: Vec<String>, review: Vec<String>| MigrationPlan {
            dialect: None,
            tables: vec![TableChanges {
                table: "posts".into(),
                statements,
                review,
                rebuild: None,
                restore_keys: Vec::new(),
            }],
        };

        // One PostgreSQL SET NOT NULL: the summary hints at the review notes.
        let one = plan(vec![set("a")], pg_notes("a"));
        assert_eq!(
            one.summary(),
            "  posts: 1 nullability change (+ review notes)"
        );
        // Several columns pluralise; a DROP NOT NULL has no note to hint at.
        let many = plan(vec![set("a"), drop("b")], pg_notes("a"));
        assert_eq!(
            many.summary(),
            "  posts: 2 nullability changes (+ review notes)"
        );
        let relax = plan(vec![drop("b")], Vec::new());
        assert_eq!(relax.summary(), "  posts: 1 nullability change");
        // SQLite: notes only.
        let sqlite = plan(
            Vec::new(),
            nullability_change(SqlBackend::Sqlite, "posts", "a", true).1,
        );
        assert_eq!(
            sqlite.summary(),
            "  posts: review comments only (+ review notes)"
        );
        // Drops alone, and drops with notes, stay distinguishable.
        let mut review = drop_column_review("posts", "old");
        let drops = plan(vec![set("a")], review.clone());
        assert_eq!(
            drops.summary(),
            "  posts: 1 nullability change (+ commented drops to review)"
        );
        review.extend(pg_notes("a"));
        assert_eq!(
            plan(vec![set("a")], review).summary(),
            "  posts: 1 nullability change (+ commented drops and review notes to review)"
        );

        // The down of a DROP NOT NULL is a SET NOT NULL that can fail: it carries a note.
        let down = plan(vec![drop("b")], Vec::new()).to_down_sql();
        assert!(
            down.contains("ALTER TABLE \"posts\" ALTER COLUMN \"b\" SET NOT NULL;\n-- review: restoring NOT NULL on `posts.b` fails if rows gained NULLs since the up file ran.\n-- review: Backfill those rows first, e.g. UPDATE the NULLs to a default value.\n"),
            "{down}"
        );
        // The down of a SET NOT NULL is a plain DROP NOT NULL, which cannot fail.
        let down = one.to_down_sql();
        assert!(down.contains("DROP NOT NULL;"), "{down}");
        assert!(!down.contains("-- review:"), "{down}");
        assert!(!is_irreversible(&down), "{down}");
        assert_eq!(split_statements(&down).len(), 1, "{down}");
    }

    #[test]
    fn created_index_parses_only_our_create_index_shape() {
        assert_eq!(
            created_index("CREATE UNIQUE INDEX \"index_posts_by_slug\" ON \"posts\" (\"slug\")"),
            Some("index_posts_by_slug".to_string())
        );
        assert_eq!(
            created_index("CREATE INDEX \"index_posts_by_title\" ON \"posts\" (\"title\")"),
            Some("index_posts_by_title".to_string())
        );
        // Any other statement shape is not an index create.
        assert_eq!(
            created_index("CREATE TABLE \"posts\" (\"id\" INTEGER)"),
            None
        );
        assert_eq!(created_index("DROP INDEX \"x\""), None);
    }

    #[test]
    fn create_index_sql_renders_uniqueness_and_column_order() {
        let index = |unique: bool, ops: &[db::IndexOp]| db::Index {
            id: db::IndexId {
                table: db::TableId(0),
                index: 1,
            },
            name: "index_posts_by_slug".to_string(),
            on: db::TableId(0),
            columns: ops
                .iter()
                .enumerate()
                .map(|(i, op)| db::IndexColumn {
                    column: db::ColumnId {
                        table: db::TableId(0),
                        index: i,
                    },
                    op: *op,
                    scope: db::IndexScope::Local,
                })
                .collect(),
            unique,
            primary_key: false,
        };
        assert_eq!(
            create_index_sql(
                "posts",
                &index(true, &[db::IndexOp::Eq]),
                &["slug".to_string()]
            ),
            "CREATE UNIQUE INDEX \"index_posts_by_slug\" ON \"posts\" (\"slug\")"
        );
        assert_eq!(
            create_index_sql(
                "posts",
                &index(false, &[db::IndexOp::Eq, db::IndexOp::Eq]),
                &["slug".to_string(), "title".to_string()]
            ),
            "CREATE INDEX \"index_posts_by_slug\" ON \"posts\" (\"slug\", \"title\")"
        );
    }

    #[test]
    fn added_column_parses_only_our_add_column_shape() {
        assert_eq!(
            added_column(
                "gadgets",
                "ALTER TABLE \"gadgets\" ADD COLUMN \"subtitle\" TEXT NOT NULL DEFAULT ''"
            ),
            Some("subtitle".to_string())
        );
        assert_eq!(
            added_column(
                "gadgets",
                "ALTER TABLE \"gadgets\" ADD COLUMN \"note\" TEXT"
            ),
            Some("note".to_string())
        );
        // A different table, or any other statement shape, is not an add.
        assert_eq!(
            added_column("widgets", "ALTER TABLE \"gadgets\" ADD COLUMN \"x\" TEXT"),
            None
        );
        assert_eq!(added_column("gadgets", "DROP TABLE \"gadgets\""), None);
    }

    #[test]
    fn irreversible_marker_detection() {
        assert!(is_irreversible("-- irreversible: down not written yet\n"));
        assert!(is_irreversible("DROP TABLE x;\n  -- irreversible: lossy\n"));
        // Mentions inside other text don't count — only marker lines.
        assert!(!is_irreversible("DROP TABLE x; -- fine\n"));
        assert!(!is_irreversible(
            "-- this migration is reversible, not irreversible: honest\n"
        ));
        assert!(!is_irreversible(""));
    }

    #[test]
    fn migration_names_are_validated() {
        assert!(sanitize_name("add_subtitle_to_posts").is_ok());
        assert!(sanitize_name("v2").is_ok());
        assert!(sanitize_name("").is_err());
        assert!(sanitize_name("Add Subtitle").is_err());
        assert!(sanitize_name("../../etc/passwd").is_err());
    }

    #[test]
    fn a_version_argument_takes_the_full_name_or_a_unique_prefix() {
        let files: Vec<(String, PathBuf)> =
            ["20260610120000_add_subtitle", "20260611090000_add_slug"]
                .iter()
                .map(|v| (v.to_string(), PathBuf::from(format!("migrations/{v}.sql"))))
                .collect();
        let dir = Path::new("migrations");
        let name = |input: &str| resolve_in(&files, input, dir).map(|(v, _)| v);
        assert_eq!(name("20260610120000_add_subtitle").unwrap(), files[0].0);
        assert_eq!(name("20260610120000").unwrap(), files[0].0, "the timestamp");
        assert_eq!(
            name("20260611090000_add").unwrap(),
            files[1].0,
            "a longer prefix"
        );
        assert_eq!(
            name("20260611090000_add_slug.sql").unwrap(),
            files[1].0,
            "the file name"
        );
        // A start shorter than the timestamp names nothing, even when one file fits it:
        // `mark-applied --force` must not pick a file by chance.
        for short in ["2", "2026", "20260611", "2026061109000"] {
            let text = cli_message(&name(short).unwrap_err());
            assert!(text.contains(&format!("no migration `{short}`")), "{text}");
        }
        assert!(
            resolve_in(&files[..1], "2", dir).is_err(),
            "one file, a short prefix"
        );
        // Two files with the same timestamp: the timestamp alone is ambiguous.
        let twins: Vec<(String, PathBuf)> = ["20260610120000_a", "20260610120000_b"]
            .iter()
            .map(|v| (v.to_string(), PathBuf::from(format!("migrations/{v}.sql"))))
            .collect();
        let text = cli_message(&resolve_in(&twins, "20260610120000", dir).unwrap_err());
        assert!(text.contains("matches 2 migrations"), "{text}");
        assert!(
            text.contains("`20260610120000_a`, `20260610120000_b`"),
            "{text}"
        );
        let text = cli_message(&name("2027").unwrap_err());
        assert!(text.contains("no migration `2027`"), "{text}");
        assert!(name("").is_err(), "an empty version names nothing");
    }

    #[test]
    fn version_timestamp_shape() {
        let ts = utc_version_timestamp();
        assert_eq!(ts.len(), 14);
        assert!(ts.chars().all(|c| c.is_ascii_digit()));
    }

    // --- the `schema` subcommand -------------------------------------------------

    use crate::resource::{ActionKind, ActionSpec, FieldSpec, IdentitySpec, Returns};

    /// A hand-built schema standing in for a `#[derive(Resource)]` one, so the
    /// rendering tests don't depend on what the test binary happens to register.
    static TEST_SCHEMA: ResourceSchema = ResourceSchema::new("Post")
        .with_fields(&[
            FieldSpec::new(
                "title",
                FieldType::Text,
                &[Constraint::Required, Constraint::MaxLen(100)],
            ),
            FieldSpec::new("views", FieldType::Integer, &[Constraint::Min(0)]),
            FieldSpec::new("published", FieldType::Bool, &[]),
        ])
        .with_relationships(&[crate::resource::RelationshipSpec::new(
            "author",
            RelKind::BelongsTo,
            "User",
            Some("author_id"),
        )])
        .with_identities(&[IdentitySpec::new("title", &["title"])])
        .with_actions(&[ActionSpec::new(
            "create",
            ActionKind::Create,
            &["title", "views", "published"],
            false,
            Returns::Record,
            true,
        )])
        .with_private(&["secret_note"]);

    #[test]
    fn schema_cli_dispatch() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Not a `schema` invocation at all → None (the app serves as usual).
        assert_eq!(run_schema_cli(&s(&[])), None);
        assert_eq!(run_schema_cli(&s(&["serve"])), None);
        assert_eq!(run_schema_cli(&s(&["db", "migrate"])), None);
        // `schema` and `schema --json` print and succeed.
        assert_eq!(run_schema_cli(&s(&["schema"])), Some(0));
        assert_eq!(run_schema_cli(&s(&["schema", "--json"])), Some(0));
        // Anything else after `schema` is a usage error.
        assert_eq!(run_schema_cli(&s(&["schema", "--yaml"])), Some(2));
        assert_eq!(run_schema_cli(&s(&["schema", "--json", "x"])), Some(2));
    }

    #[test]
    fn schema_human_rendering_lists_everything() {
        let out = render_schemas_human(&[&TEST_SCHEMA]);
        assert!(out.starts_with("Post\n"), "got: {out}");
        // Fields are aligned and constraints use the declaration spelling.
        assert!(out.contains("title      text     required, max_length=100"));
        assert!(out.contains("views      integer  min=0"));
        // A constraint-less field carries no trailing padding.
        assert!(out.contains("published  bool\n"));
        assert!(out.contains("author -> User (belongs_to, key author_id)"));
        assert!(out.contains("identities: title"));
        assert!(out.contains("private: secret_note"));
        assert!(out.contains("actions: create"));
        // Empty registry explains itself rather than printing nothing.
        assert!(render_schemas_human(&[]).contains("no resources registered"));
    }

    #[test]
    fn schema_json_rendering_is_the_introspect_shape() {
        let json = render_schemas_json(&[&TEST_SCHEMA]);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = parsed.as_array().expect("a JSON array");
        assert_eq!(arr.len(), 1);
        let post = &arr[0];
        assert_eq!(post["name"], "Post");
        assert_eq!(post["fields"][0]["name"], "title");
        assert_eq!(post["fields"][0]["type"], "text");
        assert_eq!(post["fields"][0]["constraints"][1]["max_len"], 100);
        assert_eq!(post["relationships"][0]["target"], "User");
        assert_eq!(post["identities"][0]["name"], "title");
        assert_eq!(post["actions"][0]["name"], "create");
        // `private` is #[serde(skip)] on the schema but added back for introspection.
        assert_eq!(post["private"][0], "secret_note");
    }

    fn keys(text: &str, table: &str) -> Vec<(Vec<String>, String, String)> {
        file_shape(text)[table]
            .keys
            .iter()
            .map(|k| (k.columns.clone(), k.parent.clone(), k.on_delete.clone()))
            .collect()
    }

    #[test]
    fn the_shape_reads_null_ability_and_keys() {
        let sql = "CREATE TABLE \"kids\" (\"id\" uuid NOT NULL, \"name\" text NOT NULL, \
                   \"note\" text, \"owner_id\" uuid NOT NULL, \"tag\" integer DEFAULT 0, \
                   \"flag\" text DEFAULT 'NOT NULL', \
                   PRIMARY KEY (\"id\"), \
                   CONSTRAINT \"kids_owner_id_fkey\" FOREIGN KEY (\"owner_id\") \
                   REFERENCES \"owners\" (\"id\") ON DELETE NO ACTION);\n\
                   ALTER TABLE kids ADD COLUMN extra INTEGER REFERENCES owners(id) ON DELETE SET NULL;\n\
                   ALTER TABLE kids ADD COLUMN sure TEXT NOT NULL DEFAULT '';";
        let shape = &file_shape(sql)["kids"];
        let flag = |c: &str| shape.not_null.get(c).copied();
        assert_eq!(flag("name"), Some(true));
        assert_eq!(flag("note"), Some(false));
        assert_eq!(flag("owner_id"), Some(true));
        assert_eq!(flag("tag"), Some(false));
        assert_eq!(
            flag("flag"),
            Some(false),
            "text in a default is not a constraint"
        );
        assert_eq!(flag("sure"), Some(true));
        assert_eq!(flag("id"), None, "a primary key column is left out");
        assert_eq!(
            keys(sql, "kids"),
            [
                (
                    vec!["owner_id".to_string()],
                    "owners".to_string(),
                    "NO ACTION".to_string()
                ),
                (
                    vec!["extra".to_string()],
                    "owners".to_string(),
                    "SET NULL".to_string()
                ),
            ]
        );
    }

    #[test]
    fn the_shape_follows_alter_column_constraints_and_renames() {
        let sql = "CREATE TABLE t (id INTEGER, a TEXT, b TEXT NOT NULL, p INTEGER);\n\
                   ALTER TABLE t ALTER COLUMN a SET NOT NULL;\n\
                   ALTER TABLE t ALTER COLUMN b DROP NOT NULL;\n\
                   ALTER TABLE t ADD CONSTRAINT t_p_fkey FOREIGN KEY (p) REFERENCES parents (id) \
                       ON DELETE SET NULL NOT VALID;\n\
                   ALTER TABLE t VALIDATE CONSTRAINT t_p_fkey;\n\
                   ALTER TABLE t DROP CONSTRAINT t_p_fkey;\n\
                   ALTER TABLE t ADD CONSTRAINT t_p_fkey FOREIGN KEY (p) REFERENCES parents (id) \
                       ON DELETE NO ACTION NOT VALID;\n\
                   ALTER TABLE t RENAME COLUMN a TO c;\n\
                   ALTER TABLE t RENAME COLUMN p TO q;";
        let shape = &file_shape(sql)["t"];
        assert_eq!(shape.not_null.get("c"), Some(&true), "{shape:?}");
        // A file of `ALTER COLUMN`s only (a PostgreSQL `db diff`) still names the table.
        let only = file_shape("ALTER TABLE \"posts\" ALTER COLUMN \"subtitle\" SET NOT NULL;");
        assert_eq!(
            only["posts"].not_null.get("subtitle"),
            Some(&true),
            "{only:?}"
        );
        assert!(only["posts"].columns.contains("subtitle"), "{only:?}");
        assert_eq!(shape.not_null.get("a"), None);
        assert_eq!(shape.not_null.get("b"), Some(&false));
        assert_eq!(
            keys(sql, "t"),
            [(
                vec!["q".to_string()],
                "parents".to_string(),
                "NO ACTION".to_string()
            )],
            "the dropped key is gone, the new one follows the rename"
        );
        // A dropped column takes its key and flag with it; a rebuilt table counts as the last.
        let sql = "CREATE TABLE t (id INTEGER, p INTEGER NOT NULL REFERENCES parents (id));\n\
                   ALTER TABLE t DROP COLUMN p;\n\
                   CREATE TABLE t__new (id INTEGER, n TEXT NOT NULL, \
                       FOREIGN KEY (n) REFERENCES parents (id) ON DELETE CASCADE);\n\
                   DROP TABLE t;\nALTER TABLE t__new RENAME TO t;";
        let shapes = file_shape(sql);
        assert_eq!(shapes.len(), 1);
        assert_eq!(shapes["t"].not_null.get("p"), None);
        assert_eq!(
            keys(sql, "t"),
            [(
                vec!["n".to_string()],
                "parents".to_string(),
                "CASCADE".to_string()
            )]
        );
    }

    #[test]
    fn a_file_with_no_dialect_header_is_neutral_for_the_second_baseline() {
        let root = std::env::temp_dir().join(format!(
            "rush-dialect-neutral-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let flat = root.join("migrations");
        std::fs::create_dir_all(&flat).unwrap();
        let sub = root.join("migrations/postgres");
        let pick = |dialect: &str| resolve_dir(&root, dialect, true);
        // Only a header-less file: not decided, the flat directory stays.
        std::fs::write(
            flat.join("1_x.sql"),
            "-- hand-written\nALTER TABLE a ADD b INT;\n",
        )
        .unwrap();
        assert_eq!(pick("postgres"), flat);
        // A sqlite file and a header-less one: the headers decide.
        std::fs::write(
            flat.join("0_baseline.sql"),
            "-- dialect: sqlite\nCREATE TABLE a (id INT);\n",
        )
        .unwrap();
        assert_eq!(pick("postgres"), sub);
        assert_eq!(
            pick("sqlite"),
            flat,
            "the dialect of the headers is at home here"
        );
        // A postgres file among them: the directory is not foreign to postgres.
        std::fs::write(flat.join("2_y.sql"), "-- dialect: postgres\nSELECT 1;\n").unwrap();
        assert_eq!(pick("postgres"), flat);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A panic inside a locked run frees the lock: the next run does not wait for it. On a
    /// SQLite file the lock file closes as the task unwinds. On PostgreSQL (`TEST_DATABASE_URL`
    /// with `--features postgres`) the `Drop` of the lock unlocks the session before its
    /// connection goes back to the pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panic_in_a_locked_run_frees_the_lock() {
        let root = std::env::temp_dir().join(format!("rush-lock-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut urls = vec![format!("sqlite:{}", root.join("app.db").display())];
        if let Ok(url) = std::env::var("TEST_DATABASE_URL")
            && url.starts_with("postgres")
            && cfg!(feature = "postgres")
        {
            urls.push(url);
        }
        for url in urls {
            // The next run uses another repo: a connection of this pool that kept the session
            // lock would make it wait.
            let repo = Repo::builder().connect(&url).await.unwrap();
            let panicked = tokio::spawn({
                let repo = repo.clone();
                async move {
                    let _: Result<()> =
                        with_lock(&repo, |_| async { panic!("a bug in a migration") }).await;
                }
            })
            .await;
            assert!(
                panicked.unwrap_err().is_panic(),
                "the panic reaches the caller"
            );
            let other = Repo::builder().connect(&url).await.unwrap();
            let next = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                with_lock(&other, |_| async { Ok(7) }),
            )
            .await
            .unwrap_or_else(|_| panic!("{url}: the panicked run still holds the lock"));
            assert_eq!(next.unwrap(), 7);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// R7-19: the reminder is for a directory that lacks the file. After the second run, the
    /// first one stays quiet, and the second one too.
    #[test]
    fn the_other_dialect_reminder_stops_when_the_twin_exists() {
        let root = std::env::temp_dir().join(format!(
            "rush-reminder-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let flat = root.join("migrations");
        let pg = flat.join("postgres");
        std::fs::create_dir_all(&pg).unwrap();
        std::fs::write(flat.join("1_b.sql"), "-- dialect: sqlite\nSELECT 1;\n").unwrap();
        // Both directories exist, and neither has `add_price`: each run reminds of the other.
        assert_eq!(
            other_dialect_reminders(&pg, "postgres", "add_price"),
            [("sqlite", flat.clone())]
        );
        // The SQLite run wrote its file. The PostgreSQL run no longer reminds of it.
        std::fs::write(flat.join("20270101000000_add_price.sql"), "SELECT 1;").unwrap();
        assert!(other_dialect_reminders(&pg, "postgres", "add_price").is_empty());
        // A down file is not a twin, and another name does not count.
        std::fs::write(flat.join("20270101000001_add_tax.down.sql"), "SELECT 1;").unwrap();
        assert_eq!(
            other_dialect_reminders(&pg, "postgres", "add_tax"),
            [("sqlite", flat.clone())]
        );
        assert_eq!(
            other_dialect_reminders(&pg, "postgres", "price"),
            [("sqlite", flat.clone())],
            "the name is the whole text after the version"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn diff_names_the_directory_of_the_other_dialect() {
        let root = std::env::temp_dir().join(format!(
            "rush-other-dialect-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let flat = root.join("migrations");
        let pg = flat.join("postgres");
        std::fs::create_dir_all(&pg).unwrap();
        // Only the postgres subdirectory exists: sqlite uses the flat one, which has no file yet.
        assert!(other_dialect_dirs(&pg, "postgres").is_empty());
        std::fs::write(flat.join("1_b.sql"), "-- dialect: sqlite\nSELECT 1;\n").unwrap();
        assert_eq!(
            other_dialect_dirs(&pg, "postgres"),
            [("sqlite", flat.clone())]
        );
        assert_eq!(
            other_dialect_dirs(&flat, "sqlite"),
            [("postgres", pg.clone())]
        );
        let _ = std::fs::remove_dir_all(&root);
        // One directory and no other dialect: no reminder.
        let one = std::env::temp_dir().join("rush-one-dialect-none");
        assert!(other_dialect_dirs(&one, "sqlite").is_empty());
    }
}
