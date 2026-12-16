//! The merged view of the update hook holds the key and the managed columns (ADR 0006, P3),
//! on SQLite. The cases live in `common/hook_merged_cases.rs`; the PostgreSQL lane
//! (`postgres.rs`) runs the same ones.

#[path = "common/hook_merged_cases.rs"]
mod cases;

use onrush_orm::Repo;

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<cases::HmPost>()
        .register::<cases::HmIntPost>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn create_reads_none() {
    cases::case_create_reads_none(&repo().await).await;
}

#[tokio::test]
async fn update_reads_the_stored_key_and_managed_columns() {
    cases::case_update_reads_stored(&repo().await).await;
}

#[tokio::test]
async fn a_rule_over_created_at() {
    cases::case_created_at_rule(&repo().await).await;
}

#[tokio::test]
async fn update_with_and_a_typed_action_read_the_same_view() {
    cases::case_update_with_and_action(&repo().await).await;
}

#[tokio::test]
async fn a_transaction_update_reads_the_stored_row() {
    cases::case_transaction_update(&repo().await).await;
}

#[tokio::test]
async fn an_update_with_no_change_is_still_invalid() {
    cases::case_no_change_still_invalid(&repo().await).await;
}

#[tokio::test]
async fn private_stays_none() {
    cases::case_private_stays_none(&repo().await).await;
}

#[tokio::test]
async fn an_i64_key_reads_as_i64() {
    cases::case_int_key(&repo().await).await;
}
