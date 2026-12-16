//! A write of a soft-deleted row, on purpose (ADR 0052), on SQLite. The cases live in
//! `common/trashed_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same assertions.

#[path = "common/trashed_cases.rs"]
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
    case_a_trusted_write_of_a_trashed_row_keeps_the_plain_404,
    case_with_trashed_writes_a_trashed_row_and_keeps_it_trashed,
    case_a_trashed_write_keeps_the_hook_the_rules_the_audit_and_the_notice,
    case_with_trashed_in_a_transaction_locks_reads_and_writes,
    case_an_action_restocks_a_trashed_product,
    case_an_actor_writes_a_trashed_row_under_the_same_rules,
    case_a_scoped_transaction_writes_a_trashed_row_under_the_same_rules,
    case_a_child_is_written_only_under_its_parent,
    case_destroy_hides_a_parent_that_a_hard_delete_would_keep,
    case_a_trashed_write_cannot_move_the_marker,
    case_the_hook_sees_the_marker_of_a_trashed_row,
    case_a_scoped_trashed_write_keeps_the_gates_of_the_actor,
);
