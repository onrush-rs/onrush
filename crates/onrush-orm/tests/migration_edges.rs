//! Migration edges on SQLite (R4-2, R4-3, R4-4): NULL-ability changes rebuild the table, a
//! changed `ON DELETE` action is planned, `mark-applied` checks both. The cases live in
//! `common/migration_edge_cases.rs`; `postgres.rs` runs them on PostgreSQL.

#[path = "common/migration_edge_cases.rs"]
mod cases;

#[path = "common/migration_owner_cases.rs"]
mod owner_cases;

fn file_url(tag: &str) -> (String, std::path::PathBuf) {
    let path = onrush_test::unique_temp_dir(tag).with_extension("sqlite");
    (format!("sqlite:{}", path.display()), path)
}

fn cleanup(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.to_path_buf().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn a_column_that_changes_null_ability_is_rebuilt() {
    let (url, path) = file_url("me-null");
    cases::tighten_and_relax(&url, false).await;
    cleanup(&path);
}

/// R7-6: a NOT NULL owner column with a key, on a table with rows, is added nullable.
#[tokio::test]
async fn a_required_owner_column_is_added_nullable_and_tightened_later() {
    let (url, path) = file_url("mo-owner");
    owner_cases::owner_column(&url, false).await;
    cleanup(&path);
}

/// R7-10: a boot refusal prints as plain advice.
#[tokio::test]
async fn a_boot_refusal_prints_as_plain_advice() {
    let (url, path) = file_url("mo-boot");
    owner_cases::boot_refusal_is_plain(&url).await;
    cleanup(&path);
}

/// R7-7: the rebuild for a new NOT NULL column uses the declared default.
#[tokio::test]
async fn a_tightened_column_takes_the_declared_default() {
    let (url, path) = file_url("mo-tighten");
    owner_cases::tighten_with_default(&url, false).await;
    cleanup(&path);
}

#[tokio::test]
async fn a_key_that_changes_its_delete_action_is_planned() {
    let (url, path) = file_url("me-action");
    cases::key_action_drift(&url, false).await;
    cleanup(&path);
}

#[tokio::test]
async fn an_action_alone_is_drift_too() {
    let (url, path) = file_url("me-action-only");
    cases::key_action_only(&url, false).await;
    cleanup(&path);
}

#[tokio::test]
async fn mark_applied_checks_null_ability_and_keys() {
    let (url, path) = file_url("me-mark");
    cases::mark_applied_checks_constraints(&url, false).await;
    cleanup(&path);
}

#[tokio::test]
async fn a_table_that_cannot_be_rebuilt_says_so() {
    let (url, path) = file_url("me-blocked");
    cases::sqlite_blocked_rebuild_says_so(&url).await;
    cleanup(&path);
}

#[tokio::test]
async fn mark_applied_accepts_a_sync_schema_database() {
    let (url, path) = file_url("me-mark-sync");
    cases::mark_applied_accepts_a_sync_schema_database(&url).await;
    cleanup(&path);
}

/// R4-B1: a hand-written file (`rush gen migration`, no `-- dialect:` header) does not block the
/// baseline of a second dialect. The headers that exist decide, so the baseline goes to its own
/// directory, and `migrate` then applies it there.
#[tokio::test]
async fn a_header_less_file_does_not_block_the_second_dialect_baseline() {
    use onrush_orm::{Repo, migrations};
    let root = onrush_test::unique_temp_dir("me-dialect-move");
    let flat = root.join("migrations");
    std::fs::create_dir_all(&flat).unwrap();
    std::fs::write(
        flat.join("1_baseline.sql"),
        "-- dialect: postgres\nCREATE TABLE a (id INTEGER);\n",
    )
    .unwrap();
    // What `rush gen migration x` wrote before it recorded the dialect.
    std::fs::write(
        flat.join("2_x.sql"),
        "-- Migration `2_x` — hand-written SQL.\nALTER TABLE a ADD COLUMN b INTEGER;\n",
    )
    .unwrap();
    let sub = migrations::resolve_dir(&root, "sqlite", true);
    assert_eq!(sub, root.join("migrations/sqlite"));
    // Plain `migrate` has the same answer once the directory exists: it picks it on its own.
    let (url, path) = file_url("me-dialect-move-db");
    let repo = Repo::builder()
        .register::<cases::MeOwner>()
        .connect(&url)
        .await
        .unwrap();
    let report = migrations::baseline(&repo, &sub, "baseline", false)
        .await
        .unwrap();
    assert!(report.path.starts_with(&sub), "{:?}", report.path);
    assert_eq!(migrations::resolve_dir(&root, "sqlite", false), sub);
    migrations::migrate(&repo, &sub).await.unwrap();
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    // The files of the other dialect stay where they were.
    assert!(flat.join("2_x.sql").exists());
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&path);
}

/// R4-B1: when no file has a header, the directory is not decided. The baseline refuses and says
/// what to do (a directory per dialect, or a header).
#[tokio::test]
async fn a_directory_of_header_less_files_refuses_with_the_way_out() {
    use onrush_orm::{Repo, migrations};
    let root = onrush_test::unique_temp_dir("me-dialect-none");
    let flat = root.join("migrations");
    std::fs::create_dir_all(&flat).unwrap();
    std::fs::write(flat.join("1_x.sql"), "-- by hand\nSELECT 1;\n").unwrap();
    assert_eq!(migrations::resolve_dir(&root, "postgres", true), flat);
    let (url, path) = file_url("me-dialect-none-db");
    let repo = Repo::builder()
        .register::<cases::MeOwner>()
        .connect(&url)
        .await
        .unwrap();
    let err = migrations::baseline(&repo, &flat, "baseline", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("migrations/<dialect>"), "{err}");
    assert!(err.contains("-- dialect: <name>"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
    cleanup(&path);
}

/// R4-22: a `postgres://` URL in a build with no PostgreSQL driver is a named error that says
/// which feature to enable, not Toasty's bare "feature not enabled".
#[cfg(not(feature = "postgres"))]
#[tokio::test]
async fn a_postgres_url_without_the_driver_names_the_feature() {
    let Err(e) = onrush_orm::Repo::builder()
        .connect("postgres://u:p@127.0.0.1:1/db")
        .await
    else {
        panic!("a build without the postgres feature cannot connect to PostgreSQL");
    };
    let err = e.to_string();
    assert!(err.contains("`postgres` feature of onrush"), "{err}");
    // The test lanes that skip on a build without the driver look for this text.
    assert!(err.contains("feature not enabled"), "{err}");
}
