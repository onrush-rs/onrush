//! K6: uuid owner columns and the kind mismatches, on SQLite. The cases live in
//! `common/uuid_owner_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! assertions.

#[path = "common/uuid_owner_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn uuid_owner_scoping_on_sqlite() {
    let repo = Repo::builder()
        .register::<cases::UoDoc>()
        .register::<cases::UoOld>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    cases::exercise(&repo).await;
}
