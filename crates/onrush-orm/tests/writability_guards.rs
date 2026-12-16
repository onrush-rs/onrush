//! The runtime writability guards (ADR 0006, P0) on SQLite. The cases live in
//! `common/writability_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! assertions.

#[path = "common/writability_cases.rs"]
mod cases;

use onrush_orm::Repo;

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<cases::WgPost>()
        .register::<cases::WgComment>()
        .register::<cases::WgPolicyDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn b1_update_all_refuses_the_key() {
    cases::case_update_all_refuses_the_key(&repo().await).await;
}

#[tokio::test]
async fn b2_update_all_refuses_managed_columns() {
    cases::case_update_all_refuses_managed_columns(&repo().await).await;
}

#[tokio::test]
async fn b3_a_cast_owner_is_dropped() {
    cases::case_a_cast_owner_is_dropped(&repo().await).await;
}

#[tokio::test]
async fn b4_attachment_columns() {
    cases::case_attachment_columns(&repo().await).await;
}

#[tokio::test]
async fn a_policy_attachment_write_stamps_updated_at() {
    cases::case_policy_attachment_write_stamps_updated_at(&repo().await).await;
}
