//! Grouping by the local day of a date-time column, on SQLite. The cases live in
//! `common/local_day_cases.rs`; `postgres.rs` runs them too.

#[path = "common/local_day_cases.rs"]
mod local_day_cases;

use local_day_cases::Till;
use onrush_orm::Repo;

#[tokio::test]
async fn group_by_local_day_on_sqlite() {
    let repo = Repo::builder()
        .register::<Till>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    local_day_cases::exercise(&repo).await;
    local_day_cases::exercise_transitions(&repo).await;
}
