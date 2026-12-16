//! `Decimal` action inputs on SQLite. The cases live in `common/decimal_action_cases.rs`.

#[path = "common/decimal_action_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn decimal_action_inputs_on_sqlite() {
    let repo = Repo::builder()
        .register::<cases::DecOrder>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    cases::exercise(&repo).await;
}
