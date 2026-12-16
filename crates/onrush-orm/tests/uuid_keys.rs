//! K3: a `#[key] #[auto] id: Uuid` resource through `Repo`, `ActorRepo`, `TxRepo`,
//! `Actions`, relations and pagination, on SQLite. The cases live in
//! `common/uuid_key_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! assertions.

#[path = "common/uuid_key_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn uuid_keyed_resource_on_sqlite() {
    let repo = Repo::builder()
        .register::<cases::KrDoc>()
        .register::<cases::KrNote>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.expect("catalog probe passes");
    cases::exercise(&repo).await;
}

#[tokio::test]
async fn text_key_with_uuid_foreign_key_is_refused_on_sqlite() {
    cases::mixed_storage_is_refused("sqlite::memory:").await;
}
