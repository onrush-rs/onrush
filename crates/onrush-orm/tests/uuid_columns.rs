//! K2: `Uuid` as an ordinary (non-key) column and a nullable reference column, on SQLite.
//! The cases live in `common/uuid_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs
//! exactly the same assertions.

#[path = "common/uuid_cases.rs"]
mod uuid_cases;

use onrush_orm::Repo;
use uuid_cases::{AliasedUuid, UuidThing, exercise, exercise_alias};

#[tokio::test]
async fn uuid_columns_on_sqlite() {
    let repo = Repo::builder()
        .register::<UuidThing>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.expect("catalog probe passes");
    exercise(&repo).await;
}

#[tokio::test]
async fn aliased_uuid_columns_on_sqlite() {
    let repo = Repo::builder()
        .register::<AliasedUuid>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    exercise_alias(&repo).await;
}
