//! `#[rush(scale = N)]` on SQLite. The cases live in `common/decimal_scale_cases.rs`.

#[path = "common/decimal_scale_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn decimal_scale_on_sqlite() {
    cases::schema_cases();
    let repo = Repo::builder()
        .register::<cases::ScaledItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    cases::exercise(&repo).await;
    cases::exercise_legacy_rows(&repo).await;
}
