//! A value that the validation hook `put`s is held to the per-field rules, on SQLite.
//! The cases live in `common/hook_put_cases.rs`; the PostgreSQL lane (`postgres.rs`) runs
//! the same ones.

#[path = "common/hook_put_cases.rs"]
mod cases;

use onrush_orm::Repo;

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<cases::HpWidget>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn create_refuses_a_re_put_invalid_value() {
    cases::case_create_refuses_a_re_put_invalid_value(&repo().await).await;
}

#[tokio::test]
async fn update_refuses_a_re_put_invalid_value() {
    cases::case_update_refuses_a_re_put_invalid_value(&repo().await).await;
}

#[tokio::test]
async fn a_hook_that_fixes_the_value_succeeds() {
    cases::case_a_hook_that_fixes_the_value_succeeds(&repo().await).await;
}

#[tokio::test]
async fn a_hook_put_on_an_unsent_field_is_refused() {
    cases::case_a_hook_put_on_an_unsent_field_is_refused(&repo().await).await;
}

#[tokio::test]
async fn the_error_is_reported_once() {
    cases::case_no_double_report(&repo().await).await;
}

#[tokio::test]
async fn an_action_value_is_held_to_the_rules() {
    cases::case_an_action_value_is_held_to_the_rules(&repo().await).await;
}

#[tokio::test]
async fn update_all_skipping_hook_is_unchanged() {
    cases::case_update_all_skipping_hook_is_unchanged(&repo().await).await;
}
