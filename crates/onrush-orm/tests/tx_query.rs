//! The query builder inside a transaction, on SQLite. The cases live in
//! `common/tx_query_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same assertions.

#[path = "common/tx_query_cases.rs"]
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
    case_trusted_query_runs_the_whole_builder,
    case_trusted_query_sees_the_transactions_own_writes_and_soft_delete,
    case_bulk_writes_commit_and_roll_back_with_the_transaction,
    case_a_cascading_bulk_delete_in_a_transaction_is_a_savepoint,
    case_a_failed_savepoint_undoes_only_its_own_bulk_write,
    case_bulk_notices_wait_for_the_commit,
    case_delete_unless_last_runs_in_a_transaction,
    case_lock_rows,
    case_fetch_locked_reads_and_hides,
    case_fetch_locked_keeps_relation_parent_and_soft_delete_scopes,
    case_a_hooked_resource_refuses_update_all_in_a_transaction,
    case_scoped_tx_reads_as_the_actor,
    case_scoped_tx_follows_declared_policies,
    case_scoped_tx_reaches_children_only_under_their_parent,
    case_scoped_tx_walks_a_parent_chain,
    case_actions_query_children_in_their_transaction,
    case_an_action_creates_a_child_as_the_actor,
    case_scoped_tx_terminals_keep_the_scope,
    case_scoped_tx_refuses_unscoped_joins,
    case_scoped_tx_with_unresolved_claims_fails_loud,
    case_bulk_notices_leave_before_after_commit_callbacks,
    case_decimal_queries_run_on_the_transaction_and_keep_the_scope,
);

/// A deferred SQLite transaction cannot lock rows: it does not hold the write lock.
#[tokio::test]
async fn a_deferred_transaction_refuses_lock_rows() {
    use onrush_orm::{TransactionMode, TxOptions};
    let repo = cases::sqlite_repo().await;
    let options = TxOptions {
        mode: Some(TransactionMode::Deferred),
        ..TxOptions::default()
    };
    let refused = repo
        .transaction_with(options, async |tx| {
            tx.query::<cases::TqPlain>().lock_rows().await
        })
        .await;
    let message = refused.expect_err("deferred").to_string();
    assert!(message.contains("write lock"), "{message}");
}

/// `fetch_locked` (trusted and scoped) and `lock_row` refuse a deferred SQLite transaction with
/// a message that names the call, never a silent unlocked read.
#[tokio::test]
async fn a_deferred_transaction_refuses_fetch_locked() {
    use onrush_orm::{Actor, TransactionMode, TxOptions};
    let repo = cases::sqlite_repo().await;
    let options = || TxOptions {
        mode: Some(TransactionMode::Deferred),
        ..TxOptions::default()
    };
    let id = onrush_orm::uuid::Uuid::now_v7();
    let trusted = repo
        .transaction_with(options(), async |tx| {
            tx.fetch_locked::<cases::TqPlain>(id).await
        })
        .await;
    let message = trusted.expect_err("deferred").to_string();
    assert!(message.contains("`fetch_locked`"), "{message}");
    assert!(message.contains("Immediate"), "{message}");
    let lock = repo
        .transaction_with(options(), async |tx| {
            tx.lock_row::<cases::TqPlain>(id).await
        })
        .await;
    assert!(
        lock.expect_err("deferred")
            .to_string()
            .contains("`lock_row`")
    );
    let scoped = repo
        .transaction_with(options(), async |tx| {
            tx.as_actor(Actor::user(1i64))
                .fetch_locked::<cases::TqNote>(id)
                .await
        })
        .await;
    let message = scoped.expect_err("deferred").to_string();
    assert!(message.contains("write lock"), "{message}");
}
