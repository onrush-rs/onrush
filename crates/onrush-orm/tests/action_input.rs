//! Struct-form action arguments at the data layer, on SQLite. The cases live in
//! `common/action_input_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same
//! assertions.

#[path = "common/action_input_cases.rs"]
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
    case_casts_and_reads_every_field,
    case_optional_fields_are_none_when_absent_or_blank,
    case_absent_or_blank_required_is_missing,
    case_every_error_comes_at_once_with_field_keys,
    case_a_failed_call_changes_nothing,
    case_column_and_input_errors_are_one_422,
    case_the_context_gives_the_same_value,
    case_a_wrong_context_read_is_a_500_naming_both_types,
    case_run_many_casts_once_and_runs_each_id,
    case_a_collection_action_takes_an_input,
    case_prepare_reads_the_input_and_the_secret,
    case_the_struct_hook_runs_after_the_field_rules,
    case_input_rules_match_column_rules,
    case_the_schema_lists_the_input_fields,
    case_an_enum_field_takes_its_wire_name,
    case_an_unknown_enum_name_is_the_one_of_error,
    case_a_hook_cannot_write_a_name_the_enum_lacks,
    case_an_optional_enum_is_none_when_absent_or_blank,
    case_the_schema_lists_the_enum_values,
    case_run_with_runs_the_typed_input,
    case_run_with_still_validates_the_rules,
    case_run_with_the_actor_and_many_and_collection_forms,
    case_run_with_prepares_and_keeps_the_secret,
    case_run_with_round_trips_every_type,
    case_input_params_zero_their_secrets,
);
