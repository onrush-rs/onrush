//! The windows of a streamed export on SQLite. The cases live in `common/export_cases.rs`.

#[path = "common/export_cases.rs"]
mod cases;

#[tokio::test]
async fn export_windows_page_by_key_on_sqlite() {
    let repo = onrush_orm::Repo::builder()
        .register::<cases::ExRow>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    cases::exercise(&repo).await;
}
