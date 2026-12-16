//! Adopting managed migrations: `baseline`, `mark_applied`, the dialect header, and the
//! `sync_schema` and `diff` guards, on SQLite. The cases live in
//! `common/baseline_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same ones.

#[path = "common/baseline_cases.rs"]
mod cases;

#[tokio::test]
async fn baseline_adoption_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-baseline").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::cases(&url, false).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn first_deploy_of_a_synced_database_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-first-deploy").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::first_deploy_cases(&url).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[test]
fn migrations_dir_reads_the_environment() {
    // SAFETY: the only test in this binary that touches the variable.
    unsafe {
        std::env::remove_var(onrush_orm::migrations::MIGRATIONS_DIR_ENV);
        assert_eq!(
            onrush_orm::migrations::migrations_dir(),
            std::path::PathBuf::from("migrations")
        );
        std::env::set_var(
            onrush_orm::migrations::MIGRATIONS_DIR_ENV,
            "migrations/postgres",
        );
        assert_eq!(
            onrush_orm::migrations::migrations_dir(),
            std::path::PathBuf::from("migrations/postgres")
        );
        std::env::remove_var(onrush_orm::migrations::MIGRATIONS_DIR_ENV);
        dialect_directory_rule();
    }
}

/// `resolve_dir`: the variable, else `migrations/<dialect>` when it exists, else `migrations`.
/// For a baseline, a flat directory with only files of another dialect gives the subdirectory.
/// Called from the one test that owns the variable.
fn dialect_directory_rule() {
    use onrush_orm::migrations::{MIGRATIONS_DIR_ENV, resolve_dir};
    let root = onrush_test::unique_temp_dir("orm-dialect-dir");
    let flat = root.join("migrations");
    let pg = flat.join("postgres");
    let header = |dialect: &str| format!("-- Migration\n-- dialect: {dialect}\n\nSELECT 1;\n");
    // No directory at all: the flat one, for a run and for a baseline.
    for dialect in ["sqlite", "postgres"] {
        assert_eq!(resolve_dir(&root, dialect, false), flat);
        assert_eq!(resolve_dir(&root, dialect, true), flat);
    }
    // An existing app with a flat directory of SQLite files keeps it on SQLite. A PostgreSQL
    // baseline does not mix with them: it gets its own subdirectory. A plain run on
    // PostgreSQL still names the flat directory (and `migrate` refuses its files by dialect).
    std::fs::create_dir_all(&flat).unwrap();
    std::fs::write(flat.join("20260101000000_baseline.sql"), header("sqlite")).unwrap();
    std::fs::write(flat.join("20260101000000_baseline.down.sql"), "SELECT 1;\n").unwrap();
    assert_eq!(resolve_dir(&root, "sqlite", false), flat);
    assert_eq!(resolve_dir(&root, "sqlite", true), flat);
    assert_eq!(resolve_dir(&root, "postgres", false), flat);
    assert_eq!(resolve_dir(&root, "postgres", true), pg);
    // A file with no header (a hand-written one) is neutral: the headers that exist decide, so
    // the baseline still gets its own subdirectory (R4-B1).
    std::fs::write(flat.join("20260102000000_fix.sql"), "UPDATE x SET y = 1;\n").unwrap();
    assert_eq!(resolve_dir(&root, "postgres", true), pg);
    assert_eq!(resolve_dir(&root, "sqlite", true), flat);
    std::fs::remove_file(flat.join("20260102000000_fix.sql")).unwrap();
    // Once `migrations/postgres` exists, PostgreSQL uses it and SQLite keeps the flat one.
    std::fs::create_dir_all(&pg).unwrap();
    assert_eq!(resolve_dir(&root, "postgres", false), pg);
    assert_eq!(resolve_dir(&root, "postgres", true), pg);
    assert_eq!(resolve_dir(&root, "sqlite", false), flat);
    // The variable wins over both, relative to the root.
    // SAFETY: called only from the one test that touches the variable.
    unsafe { std::env::set_var(MIGRATIONS_DIR_ENV, "db/sql") };
    assert_eq!(resolve_dir(&root, "postgres", false), root.join("db/sql"));
    assert_eq!(resolve_dir(&root, "sqlite", true), root.join("db/sql"));
    unsafe { std::env::remove_var(MIGRATIONS_DIR_ENV) };
    let _ = std::fs::remove_dir_all(&root);
}

/// On SQLite, a flat `migrations/` that also holds the `postgres/` subdirectory lists only
/// its own files: the subdirectory is not a migration.
#[tokio::test]
async fn a_dialect_subdirectory_is_not_a_migration_file() {
    use onrush_orm::{Repo, migrations};
    let repo = Repo::builder()
        .register::<cases::BlItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let flat = onrush_test::unique_temp_dir("orm-dialect-subdir").join("migrations");
    let report = migrations::baseline(&repo, &flat, "baseline", false)
        .await
        .unwrap();
    let pg = flat.join("postgres");
    std::fs::create_dir_all(&pg).unwrap();
    std::fs::write(
        pg.join("20260101000000_baseline.sql"),
        "-- Migration\n-- dialect: postgres\n\nCREATE TABLE bl_items (id UUID);\n",
    )
    .unwrap();
    let rows = migrations::status(&repo, &flat).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].version, report.version);
    assert_eq!(
        migrations::migrate(&repo, &flat)
            .await
            .unwrap()
            .applied
            .len(),
        1
    );
    let _ = std::fs::remove_dir_all(flat.parent().unwrap());
}

/// A test database is `sqlite::memory:`, whose pool holds one connection. `baseline` and
/// `migrate` must never wait for a second connection while they hold the first: this is
/// the boot path of every test of a migrations app.
#[tokio::test]
async fn baseline_and_migrate_work_on_a_one_connection_memory_pool() {
    use onrush_orm::{Repo, migrations};
    let repo = Repo::builder()
        .register::<cases::BlItem>()
        .register::<cases::BlNote>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let dir = onrush_test::unique_temp_dir("orm-baseline-memory");
    let report = migrations::baseline(&repo, &dir, "baseline", false)
        .await
        .unwrap();
    assert_eq!(report.outcome, migrations::BaselineOutcome::Pending);
    let applied = migrations::migrate(&repo, &dir).await.unwrap();
    assert_eq!(applied.applied.len(), 1);
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    assert!(
        migrations::migrate(&repo, &dir)
            .await
            .unwrap()
            .applied
            .is_empty()
    );
    migrations::check_ready_for_diff(&repo, &dir).await.unwrap();
    assert!(
        repo.sync_schema().await.is_err(),
        "managed: sync_schema refuses"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_uuid_column_in_a_catch_up_gives_advice_that_works_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-uuid-catch-up").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::uuid_catch_up_cases(&url).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn a_catch_up_adds_a_foreign_key_column_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-fk-catch-up").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::fk_catch_up_cases(&url).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

/// A database that has only a table of an extension (a boot call made it) takes the pending
/// baseline: its `CREATE TABLE IF NOT EXISTS` runs on such a database, so the guard against a
/// `sync_schema` database does not count that table.
#[tokio::test]
async fn migrate_runs_a_baseline_on_a_database_with_only_an_extension_table() {
    use onrush_orm::{Repo, migrations};
    let path = onrush_test::unique_temp_dir("orm-ext-only").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    let repo = Repo::builder()
        .register::<cases::BlNote>()
        .connect(&url)
        .await
        .unwrap();
    let d = onrush_test::unique_temp_dir("orm-ext-only-files");
    let report = migrations::baseline(&repo, &d, "baseline", false)
        .await
        .unwrap();
    // The extension table exists (onrush-web registers it in this binary), the models do not.
    let backend = repo.sql_backend().unwrap();
    let mut conn = repo.db().connection().await.unwrap();
    for table in onrush_orm::framework_tables() {
        for statement in (table.statements)(backend) {
            onrush_orm::toasty::sql::statement(statement)
                .exec(&mut conn)
                .await
                .unwrap();
        }
    }
    drop(conn);
    let applied = migrations::migrate(&repo, &d)
        .await
        .unwrap_or_else(|e| panic!("{}", migrations::cli_message(&e)));
    assert_eq!(applied.applied, vec![report.version], "{applied:?}");
    let _ = std::fs::remove_dir_all(&d);
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
