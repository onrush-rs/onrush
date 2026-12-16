//! D6/B4: nullability drift errors at boot (warns when lenient) and the differ plans the fix, on SQLite. The cases
//! live in `common/nullability_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the
//! same assertions.

#[path = "common/nullability_cases.rs"]
mod cases;

#[tokio::test]
async fn nullability_drift_warns_and_diffs_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-nullability").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::cases(&url, false).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn sqlite_primary_key_columns_are_not_nullability_drift() {
    let path = onrush_test::unique_temp_dir("orm-nullability-pk").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::sqlite_key_cases(&url).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
