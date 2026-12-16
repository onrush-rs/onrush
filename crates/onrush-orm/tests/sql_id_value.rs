//! K4: `onrush_orm::sql::id_value` in an app's own raw SQL, on SQLite. The cases live in
//! `common/id_value_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same ones.

#[path = "common/id_value_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn id_value_binds_ids_on_sqlite() {
    let path = onrush_test::unique_temp_dir("orm-id-value").with_extension("sqlite");
    let repo = Repo::builder()
        .register::<cases::IvDoc>()
        .register::<cases::IvNum>()
        .connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    cases::uuid_cases(&repo).await;
    // The i64 half: Toasty 0.12 stores an `#[auto] i64` key in 8 bytes on SQLite.
    cases::num_cases(&repo).await;
    drop(repo);
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}
