//! Runtime readers of what the migrator leaves in the new database (U3): `onrush_id_map(table_name
//! TEXT NOT NULL, old_id INTEGER NOT NULL, new_id BLOB NOT NULL, PRIMARY KEY (table_name, old_id))`
//! with `UNIQUE (new_id)`, and `onrush_id_migration(key TEXT PRIMARY KEY, value TEXT NOT NULL)`.
//!
//! They go through the app's [`Repo`] (toasty), not rusqlite, because they run inside the app.
//! A database without the tables answers `None`. Nothing is cached: every call asks the
//! database (a catalog probe, then the lookup), so a database swapped under a running process is
//! seen at once. They work on PostgreSQL too, given a map made by hand; the migrator itself is
//! SQLite-only.

use onrush_core::error::{Error, Result};
use toasty::stmt::{Type, Value};

use crate::aggregate::FromSqlScalar;
use crate::repo::{Repo, SqlBackend, first_string, map_toasty_err};
use crate::resource::Resource;
use crate::uuid::Uuid;

/// The map table's name.
const MAP_TABLE: &str = "onrush_id_map";
/// The stamp table's name.
const STAMP_TABLE: &str = "onrush_id_migration";

/// Whether `name` is a table of the connected database. Asks the catalog, so a database that
/// was never migrated answers `None` without matching each driver's "no such table" error text.
/// On PostgreSQL `to_regclass` resolves the name through `search_path`, like the lookup.
async fn table_exists(
    conn: &mut toasty::db::Connection,
    backend: SqlBackend,
    name: &str,
) -> Result<bool> {
    let probe = match backend {
        SqlBackend::Sqlite => {
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1".to_string()
        }
        SqlBackend::Postgres => {
            "SELECT $1::text WHERE to_regclass(quote_ident($1::text)) IS NOT NULL".to_string()
        }
    };
    let found = toasty::sql::query(probe)
        .bind(name.to_string())
        .column_types([Type::String])
        .exec(conn)
        .await
        .map_err(map_toasty_err)?;
    Ok(found
        .into_iter()
        .filter_map(first_string)
        .any(|n| n == name))
}

/// The value the migrator stamped under `key` in `onrush_id_migration(key TEXT PRIMARY KEY,
/// value TEXT NOT NULL)`: the reserved keys `migrated_at`, `source_sha256` and
/// `onrush_version`, or an app key given to `Options::stamp`. `None` when the database has no
/// such table (never migrated) or no such key. Nothing is cached.
///
/// `migrated_at` is the run's mint time in Unix seconds, as decimal text (`"1792756800"`);
/// `source_sha256` is the old file's SHA-256 in hex. An app bounds its legacy-link window
/// with it:
///
/// ```ignore
/// let migrated_at: Option<u64> = migrate_ids::stamp(&repo, "migrated_at")
///     .await?
///     .and_then(|secs| secs.parse().ok());
/// ```
pub async fn stamp(repo: &Repo, key: &str) -> Result<Option<String>> {
    let backend = repo.sql_backend().map_err(|scheme| {
        Error::internal(format!(
            "migration stamps are not supported on the `{scheme}` backend (supported: sqlite, postgres)"
        ))
    })?;
    let mut conn = repo.connection().await?;
    if !table_exists(&mut conn, backend, STAMP_TABLE).await? {
        return Ok(None);
    }
    let sql = match backend {
        SqlBackend::Sqlite => format!("SELECT value FROM {STAMP_TABLE} WHERE key = ?1"),
        SqlBackend::Postgres => format!("SELECT value FROM {STAMP_TABLE} WHERE key = $1"),
    };
    let rows = toasty::sql::query(sql)
        .bind(key.to_string())
        .column_types([Type::String])
        .exec(&mut conn)
        .await
        .map_err(map_toasty_err)?;
    Ok(rows.into_iter().find_map(first_string))
}

/// The uuid the migrator gave to the row of `R` that had integer id `old`, or `None` when
/// the database has no `onrush_id_map` (never migrated) or the map has no such row.
///
/// The map is keyed by table name, taken from `R`'s own table.
///
/// ```ignore
/// // An old link `/posts/17` after the move: redirect to the new URL.
/// if let Some(new) = migrate_ids::legacy_id::<Post>(&repo, 17).await? {
///     return Ok(redirect(format!("/posts/{new}")));
/// }
/// ```
pub async fn legacy_id<R: Resource<Id = Uuid>>(repo: &Repo, old: i64) -> Result<Option<Uuid>> {
    let backend = repo.sql_backend().map_err(|scheme| {
        Error::internal(format!(
            "legacy ids are not supported on the `{scheme}` backend (supported: sqlite, postgres)"
        ))
    })?;
    let model = R::rush_model_id().ok_or_else(|| {
        Error::internal(format!(
            "`{}` reports no Toasty model, so it has no table in `{MAP_TABLE}`",
            std::any::type_name::<R>()
        ))
    })?;
    let schema = repo.db().schema();
    let mapped = schema.mapping.models.get(&model).ok_or_else(|| {
        Error::internal(format!(
            "`{}` is not registered with this repo (`Repo::builder().register::<{}>()`), so its \
             table is unknown",
            std::any::type_name::<R>(),
            std::any::type_name::<R>()
        ))
    })?;
    let table = schema.db.table(mapped.table).name.clone();

    let mut conn = repo.connection().await?;
    if !table_exists(&mut conn, backend, MAP_TABLE).await? {
        return Ok(None);
    }

    let (sql, hints) = match backend {
        // Decoded by runtime storage class: a typed hint panics the SQLite driver when the
        // cell is not exactly that class.
        SqlBackend::Sqlite => (
            format!("SELECT new_id FROM {MAP_TABLE} WHERE table_name = ?1 AND old_id = ?2"),
            Vec::new(),
        ),
        SqlBackend::Postgres => (
            format!("SELECT new_id FROM {MAP_TABLE} WHERE table_name = $1 AND old_id = $2::bigint"),
            vec![Type::Bytes],
        ),
    };
    let mut query = toasty::sql::query(sql).bind(table).bind(Value::I64(old));
    if !hints.is_empty() {
        query = query.column_types(hints);
    }
    let rows = query.exec(&mut conn).await.map_err(map_toasty_err)?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    let cell = match row {
        Value::Record(record) => record.into_iter().next(),
        other => Some(other),
    };
    match cell {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Uuid::from_sql_scalar(&value).map(Some),
    }
}
