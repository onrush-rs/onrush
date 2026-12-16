//! A key that an actor sends must name a row the actor can read (ADR 0015). The cases live in
//! `common/reference_cases.rs`; the PostgreSQL lane (`postgres.rs`) runs the same ones.

#[path = "common/reference_cases.rs"]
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
    case_create_refuses_a_key_the_actor_cannot_read,
    case_a_blank_key_is_no_key,
    case_cast_is_checked_and_put_is_trusted,
    case_system_and_the_trusted_repo_are_unchecked,
    case_references_unchecked_opts_out,
    case_update_judges_only_the_key_it_writes,
    case_a_trusted_target_needs_the_row_to_exist,
    case_a_read_policy_is_the_scope,
    case_a_parent_scoped_target_needs_a_readable_parent,
    case_an_integer_key_is_checked,
    case_every_bad_key_is_reported_at_once,
    case_a_scoped_update_all_refuses_a_cast_key,
    case_an_action_argument_is_checked,
    case_an_input_reference_is_checked,
    case_an_action_put_is_trusted,
    case_a_collection_action_is_checked,
    case_run_many_checks_once_and_all_or_nothing,
    case_trusted_as_checks_the_keys_of_its_caller,
    case_a_trusted_child_checks_the_keys_of_its_caller,
    case_two_targets_of_one_name_are_two_checks,
);
