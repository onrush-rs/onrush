//! A bulk delete changes exactly what the same rows deleted one at a time change, on SQLite.
//! The cases live in `common/bulk_cascade_cases.rs`; `postgres.rs` runs them on PostgreSQL.

#[path = "common/bulk_cascade_cases.rs"]
mod cases;

/// Without a change sink the cascade reads only whether a path reaches a row; with one it
/// reads the ids for the notices. Both must write the same.
#[tokio::test]
async fn a_bulk_delete_matches_single_deletes() {
    let repo = cases::sqlite_repo().await;
    let ran = cases::differential(&repo).await;
    assert_eq!(ran.len(), cases::cases().len());
    let _log = onrush_test::ChangeLog::attach_repo(&repo);
    let ran = cases::differential(&repo).await;
    assert_eq!(ran.len(), cases::cases().len());
}
