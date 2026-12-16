//! `after_commit` at the data layer, on SQLite. The cases live in `common/after_commit_cases.rs`
//! so the PostgreSQL lane (`postgres.rs`) runs the same assertions.

#[path = "common/after_commit_cases.rs"]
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
    case_runs_after_commit_in_order,
    case_callbacks_run_after_the_notices,
    case_a_rollback_runs_none,
    case_savepoints_keep_or_drop_their_callbacks,
    case_a_panicking_callback_does_not_undo_the_commit,
    case_an_action_callback_runs_after_the_action_commits,
    case_a_failed_action_runs_no_callback,
    case_an_action_callback_works_with_a_live_guard,
);
