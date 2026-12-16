//! The tables that an onrush extension owns and that no model declares.
//!
//! `onrush_jobs` (the `jobs` feature) and `onrush_idempotency_keys` (idempotent writes of the
//! JSON and MCP edges; `onrush-web` registers it, so every app has it) are plain SQL tables.
//! [`Repo::sync_schema`](crate::Repo::sync_schema) creates each registered table that the
//! database lacks, and each extension also has its own boot call. An app that adopts migrations
//! needs them in its migration files too: a migrated database must not depend on a boot call,
//! and `rush db copy` needs the table on both sides.
//!
//! An extension registers its table with [`inventory`], like a resource. `rush db baseline`
//! writes the registered tables into the baseline file. `rush db diff` writes a migration for a
//! registered table that the database lacks (an app that turns the feature on later), or that
//! no migration file creates (an app that adopted migrations with 0.33).
//!
//! ```no_run
//! # // no_run: the registration is link-time, and a doctest binary is not an app.
//! use onrush_orm::{FrameworkTable, SqlBackend};
//!
//! fn statements(_backend: SqlBackend) -> Vec<String> {
//!     vec!["CREATE TABLE IF NOT EXISTS my_ext_log (id INTEGER PRIMARY KEY)".to_string()]
//! }
//!
//! onrush_orm::inventory::submit! {
//!     FrameworkTable { name: "my_ext_log", statements }
//! }
//! ```

use crate::repo::SqlBackend;

/// A table that an extension owns (see the [module](self) documentation).
pub struct FrameworkTable {
    /// The table name.
    pub name: &'static str,
    /// The statements that create the table and its indexes on `backend`, without a trailing
    /// `;`. The first one is the `CREATE TABLE`. Write each one with `IF NOT EXISTS`: a migration
    /// file then runs on a database that the extension already made. Return an empty list for a
    /// backend that the extension does not support.
    pub statements: fn(SqlBackend) -> Vec<String>,
}

inventory::collect!(FrameworkTable);

/// The registered tables, sorted by name. An extension that two crates register is listed once.
pub fn framework_tables() -> Vec<&'static FrameworkTable> {
    let mut tables: Vec<&'static FrameworkTable> =
        inventory::iter::<FrameworkTable>.into_iter().collect();
    tables.sort_by_key(|t| t.name);
    tables.dedup_by_key(|t| t.name);
    tables
}
