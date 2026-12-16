//! The transactional outbox on SQLite. The cases live in `common/in_tx_cases.rs` so the
//! PostgreSQL lane (`postgres_in_tx` below) runs the same assertions.

#[path = "common/in_tx_cases.rs"]
mod cases;

use onrush_jobs::TxJobs;

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let (repo, dir) = cases::sqlite_repo(stringify!($name)).await;
            cases::$name(&repo).await;
            let _ = std::fs::remove_dir_all(dir);
        }
    )*};
}

sqlite_case!(
    case_the_job_commits_with_the_write,
    case_a_rollback_drops_the_job,
    case_savepoints_drop_or_keep_their_jobs,
    case_delayed_jobs_are_scheduled,
    case_unique_jobs_in_a_transaction,
    case_a_racing_unique_key_inserts_once,
    case_an_action_enqueues_with_its_update,
    case_a_failed_action_leaves_no_job,
    case_run_many_is_all_or_nothing,
    case_collection_and_keyed_actions,
    case_an_edgeless_action_enqueues,
    case_enqueue_with_a_live_guard_fails_fast,
);

/// Without the jobs table the error names the fix, as the plain `enqueue` does.
#[tokio::test]
async fn a_missing_jobs_table_names_sync_schema() {
    let repo = onrush_orm::Repo::builder()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let out = repo
        .transaction(async |tx| tx.enqueue(cases::Ping { n: 1 }).await)
        .await;
    let text = out.unwrap_err().to_string();
    assert!(text.contains("onrush_jobs::sync_schema"), "{text}");
}

/// The same cases on real PostgreSQL. Opt in with `TEST_DATABASE_URL`, and build with
/// `--features onrush-orm/postgres`.
#[tokio::test(flavor = "multi_thread")]
async fn postgres_in_tx() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_in_tx: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = onrush_orm::Repo::builder()
        .register::<cases::Parcel>()
        .connect(&url)
        .await
        .expect("connect");
    {
        let mut conn = repo.db().connection().await.unwrap();
        for t in cases::TABLES {
            let _ = onrush_orm::toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
                .exec(&mut conn)
                .await;
        }
    }
    repo.sync_schema().await.expect("sync_schema on Postgres");
    onrush_jobs::sync_schema(&repo).await.expect("jobs table");
    cases::exercise(&repo).await;
}
