//! File-backed SQLite concurrency defaults: `connect` switches the database to WAL,
//! and `Repo::transaction` opens `BEGIN IMMEDIATE`, so concurrent read-then-write
//! transactions queue on the write lock instead of failing the lock upgrade with
//! `SQLITE_BUSY` ("database is locked").

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Counter {
    #[key]
    #[auto]
    id: Uuid,
    n: i64,
}

/// A scratch SQLite file in the OS tempdir (plus its WAL side files), removed on drop.
struct TempDb(std::path::PathBuf);

impl TempDb {
    fn new() -> Self {
        TempDb(onrush_test::unique_temp_dir("orm-sqlite-conc").with_extension("sqlite"))
    }

    fn url(&self) -> String {
        format!("sqlite:{}", self.0.display())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
            let mut p = self.0.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn setup(db: &TempDb) -> Repo {
    let repo = Repo::builder()
        .register::<Counter>()
        .connect(&db.url())
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn connect_enables_wal_for_file_databases() {
    let db = TempDb::new();
    let repo = setup(&db).await;
    let mut conn = repo.db().connection().await.unwrap();
    let rows = toasty::sql::query("PRAGMA journal_mode")
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .unwrap();
    assert!(
        format!("{rows:?}").to_ascii_lowercase().contains("wal"),
        "journal_mode: {rows:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_read_then_write_transactions_do_not_fail_busy() {
    let db = TempDb::new();
    let repo = setup(&db).await;
    let counter: Counter = repo
        .create_with(Changeset::new().put(Counter::N, 0_i64))
        .await
        .unwrap();
    let id = counter.id;

    const TASKS: i64 = 12;
    let mut handles = Vec::new();
    for _ in 0..TASKS {
        let repo = repo.clone();
        handles.push(tokio::spawn(async move {
            repo.transaction(async |tx| {
                let c: Counter = tx.fetch_or_404(id).await?;
                // Hold the read long enough for the other tasks to pile up.
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                tx.update_with::<Counter>(id, Changeset::new().put(Counter::N, c.n + 1))
                    .await
            })
            .await
        }));
    }
    for h in handles {
        h.await
            .unwrap()
            .expect("transaction must not hit SQLITE_BUSY");
    }
    let c: Counter = repo.fetch_or_404(id).await.unwrap();
    assert_eq!(c.n, TASKS, "no update may be lost");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repo_transaction_nested_in_another_fails_instead_of_hanging() {
    let db = TempDb::new();
    let repo = Repo::builder()
        .register::<Counter>()
        .write_wait(std::time::Duration::from_millis(200))
        .connect(&db.url())
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let outer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        repo.transaction(async |_tx| {
            // The outer transaction holds the write gate, so this can never start.
            repo.transaction(async |_inner| Ok(())).await
        }),
    )
    .await
    .expect("a nested Repo::transaction must not hang");
    assert!(
        matches!(outer, Err(onrush_orm::Error::ServiceUnavailable(_))),
        "expected a retryable 503, got {outer:?}"
    );
    // The gate is released afterwards.
    repo.transaction(async |_tx| Ok(())).await.unwrap();
}

/// An autocommit write through the outer repo inside a transaction queues on the write gate
/// that the transaction holds: a `503` after `write_wait`, not a thread blocked in the busy
/// handler for the 5 s busy timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outer_autocommit_write_inside_a_transaction_fails_after_write_wait() {
    let db = TempDb::new();
    let repo = Repo::builder()
        .register::<Counter>()
        .write_wait(std::time::Duration::from_millis(200))
        .connect(&db.url())
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let started = std::time::Instant::now();
    let outer = repo
        .transaction(async |_tx| {
            repo.create_with(Changeset::<Counter>::new().put(Counter::N, 1))
                .await
                .map(drop)
        })
        .await;
    assert!(
        matches!(outer, Err(onrush_orm::Error::ServiceUnavailable(_))),
        "expected a retryable 503, got {outer:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "the write waited {:?}: the busy timeout, not the gate",
        started.elapsed()
    );
    assert_eq!(repo.count::<Counter>().await.unwrap(), 0);
}
