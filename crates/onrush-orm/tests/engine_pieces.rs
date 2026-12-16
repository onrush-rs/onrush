//! `edges(none)`, `#[action(prepare = ..)]` and `Filter::is_actor`, on SQLite. The cases live in
//! `common/engine_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same assertions.
//!
//! The cases that read `PREPARE_CALLS` share one process-wide log, so they run on one test thread.

#[path = "common/engine_cases.rs"]
mod cases;

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            let _serial = SERIAL.lock().await;
            let repo = cases::sqlite_repo().await;
            cases::$name(&repo).await;
        }
    )*};
}

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

sqlite_case!(
    case_edges_none_runs_from_rust,
    case_edges_none_is_no_edge,
    case_prepare_runs_outside_the_transaction,
    case_prepare_never_runs_for_a_caller_the_rule_refuses,
    case_prepare_reads_a_child_under_its_parent,
    case_prepare_sees_the_scope_of_the_actor,
    case_prepare_for_a_collection_action,
    case_prepare_error_is_a_422_and_writes_nothing,
    case_prepared_value_errors_name_the_action,
    case_prepare_runs_once_for_each_distinct_id,
    case_is_actor_uuid_key,
    case_is_actor_i64_key,
    case_is_actor_composes,
);
