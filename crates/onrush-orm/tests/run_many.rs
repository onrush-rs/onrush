//! `run_many` at the data layer, on SQLite. The cases live in `common/run_many_cases.rs` so the
//! PostgreSQL lane (`postgres.rs`) runs the same assertions.

#[path = "common/run_many_cases.rs"]
mod cases;

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            let repo = cases::sqlite_repo().await;
            cases::$name(&repo).await;
        }
    )*};
}

sqlite_case!(
    case_runs_all_in_input_order,
    case_foreign_id_is_404_and_rolls_back,
    case_policy_refusal_is_403_and_rolls_back,
    case_validation_names_the_id_and_rolls_back,
    case_the_cap_holds,
    case_duplicates_run_once_and_empty_is_empty,
    case_arguments_apply_to_every_id,
    case_collection_actions_are_refused,
    case_plain_resource_is_trusted_only,
    case_nested_run_is_scoped_to_the_parent,
    case_may_run_many,
);
