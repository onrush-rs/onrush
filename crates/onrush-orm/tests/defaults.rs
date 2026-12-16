//! `#[rush(default = ..)]` on SQLite. The cases live in `common/default_cases.rs`.

#[path = "common/default_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn column_defaults_on_sqlite() {
    cases::schema_cases();
    let repo = Repo::builder()
        .register::<cases::DefItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    cases::exercise(&repo).await;
}
