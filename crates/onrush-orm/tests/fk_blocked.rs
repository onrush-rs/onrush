//! R3-B2 on SQLite: see `common/fk_blocked_cases.rs`.
#[path = "common/fk_blocked_cases.rs"]
mod cases;

use onrush_orm::Repo;

#[tokio::test]
async fn a_blocked_delete_is_a_409_that_names_the_blocker() {
    let repo = cases::register(Repo::builder())
        .connect("sqlite::memory:")
        .await
        .unwrap();
    cases::cases(&repo).await;
}
