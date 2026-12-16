//! After-commit change notices at the data layer, on SQLite. The cases live in
//! `common/change_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same assertions.
//! The write-funnel source scan is a unit test in `src/write.rs`.

#[path = "common/change_cases.rs"]
mod cases;

use onrush_orm::{ChangeKind, Repo};
use onrush_test::ChangeLog;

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
    case_autocommit_writes_emit_once,
    case_a_notice_carries_no_row_data_or_actor,
    case_notices_publish_only_after_commit,
    case_rollback_emits_nothing,
    case_savepoints_merge_or_drop,
    case_a_no_op_write_emits_nothing,
    case_typed_actions_name_the_action,
    case_actor_paths_emit_once,
    case_bulk_writes_name_their_ids,
    case_bulk_ids_stop_at_the_cap,
    case_parent_bulk_writes,
    case_a_moved_row_tells_both_parents,
    case_a_flood_collapses_into_one_bulk,
    case_manual_notices,
    case_an_unparented_child_notice_reaches_parent_views,
    case_a_cascade_notifies_every_level,
    case_a_rolled_back_cascade_sends_nothing,
    case_a_cascade_stops_naming_ids_at_the_cap,
    case_a_soft_delete_cascades_nothing,
    case_a_detached_child_is_an_update,
    case_a_detached_subtree_is_an_update,
    case_a_required_has_one_removes_the_parent,
    case_a_required_belongs_to_deletes_over_a_nullable_key,
    case_a_detached_private_key_is_not_named,
    case_an_autocommit_cascade_is_one_batch,
    case_a_bulk_destroy_cascades_every_level,
    case_a_bulk_destroy_detaches_nullable_children,
    case_a_bulk_cascade_keeps_a_relation_filter_true,
    case_a_soft_bulk_destroy_cascades_nothing,
    case_a_scoped_bulk_destroy_touches_only_its_children,
    case_a_bulk_cascade_stops_naming_ids_at_the_cap,
    case_delete_unless_last_cascades,
);

/// A failure in the middle of a bulk cascade changes nothing (SQLite triggers).
#[tokio::test]
async fn case_a_bulk_cascade_that_fails_changes_nothing() {
    let repo = cases::sqlite_repo().await;
    cases::case_a_bulk_cascade_that_fails_changes_nothing(&repo, false).await;
}

/// The kill switch silences notices, not the cascade: the children go all the same.
#[tokio::test]
async fn a_bulk_cascade_runs_with_notices_off() {
    let repo = cases::register(Repo::builder().change_notices(false))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let board = repo
        .as_actor(onrush_orm::Actor::user(1))
        .create::<cases::CnBoard>(&[("name".to_string(), "b".to_string())].into())
        .await
        .unwrap();
    let card = repo
        .create_with::<cases::CnCard>(
            onrush_orm::Changeset::new()
                .put(cases::CnCard::TITLE, "c")
                .put(cases::CnCard::CN_BOARD_ID, board.id)
                .put(cases::CnCard::WRITER_ID, 1_i64),
        )
        .await
        .unwrap();
    let n = repo
        .query::<cases::CnBoard>()
        .filter(cases::CnBoard::ID.eq(board.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(
        repo.fetch::<cases::CnCard>(card.id)
            .await
            .unwrap()
            .is_none()
    );
}

/// E5: `change_notices(false)` records and publishes nothing, on the repo and its clones.
#[tokio::test]
async fn the_kill_switch_silences_every_write() {
    let repo = cases::register(Repo::builder().change_notices(false))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let log = ChangeLog::attach_repo(&repo);
    let clone = repo.clone();
    clone
        .create::<cases::CnNote>(&[("title".to_string(), "quiet".to_string())].into())
        .await
        .unwrap();
    repo.transaction(async |tx| {
        tx.create::<cases::CnNote>(&[("title".to_string(), "quiet-tx".to_string())].into())
            .await?;
        tx.notify_changed::<cases::CnNote>(ChangeKind::Updated, [])?;
        Ok(())
    })
    .await
    .unwrap();
    repo.notify_changed_now::<cases::CnNote>(ChangeKind::Updated, [])
        .unwrap();
    log.assert_nothing();
}

/// A repo cloned before a sink was installed publishes to it too (the sinks are shared).
#[tokio::test]
async fn a_clone_made_before_the_sink_still_publishes() {
    let repo = cases::sqlite_repo().await;
    let early = repo.clone();
    let log = ChangeLog::attach_repo(&repo);
    early
        .create::<cases::CnNote>(&[("title".to_string(), "early".to_string())].into())
        .await
        .unwrap();
    assert_eq!(log.notices().len(), 1);
}
