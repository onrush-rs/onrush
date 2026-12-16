//! U3: `migrate_ids::legacy_id` on SQLite, against a hand-made `onrush_id_map`. The cases
//! live in `common/legacy_id_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! ones.

#[path = "common/legacy_id_cases.rs"]
mod cases;

#[tokio::test]
async fn legacy_id_reads_the_map_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-legacy-id").with_extension("sqlite");
    cases::cases(&format!("sqlite:{}", path.display()), cases::SQLITE).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn stamp_reads_the_migration_table_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-stamp").with_extension("sqlite");
    cases::stamp_cases(&format!("sqlite:{}", path.display())).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
