//! Collection actions at the data layer, on SQLite. The cases live in
//! `common/collection_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same assertions.

#[path = "common/collection_cases.rs"]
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
    case_creates_stamped_row,
    case_anonymous_is_refused_before_the_body,
    case_action_policy_cannot_widen_the_create_rule,
    case_plain_resource_is_trusted_only,
    case_policy_denial_runs_no_body,
    case_create_policy_judges_the_inserted_row,
    case_validation_rolls_back,
    case_foreign_owner_put_is_forbidden,
    case_body_sees_the_actor_and_scoped_reads,
    case_nested_stamps_and_guards_the_parent,
    case_action_context_knows_its_parent,
    case_string_dispatch,
    case_schema_lists_it_as_a_collection_action,
);
