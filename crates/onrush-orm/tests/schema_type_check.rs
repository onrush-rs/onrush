//! K4: the boot schema check compares column types, on SQLite. The cases live in
//! `common/schema_type_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! assertions.

#[path = "common/schema_type_cases.rs"]
mod cases;

#[tokio::test]
async fn a_type_drifted_table_fails_boot_with_a_named_error_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-schema-type").with_extension("sqlite");
    let url = format!("sqlite:{}", path.display());
    cases::cases(&url, &cases::SQLITE).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
