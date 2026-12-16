//! `migrations::migrate` and the other ledger writers take a cross-process lock (R7-1).
//! Several callers that start together on one database all succeed, and a file runs once.
//! Shared by `migrations.rs` (SQLite file) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::path::Path;

use onrush_orm::{Repo, migrations, toasty};

/// Three files: a table, an insert, and an insert that runs outside a transaction.
fn write_files(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("20270101000001_counter.sql"),
        "CREATE TABLE ml_counter (n INTEGER NOT NULL);",
    )
    .unwrap();
    std::fs::write(
        dir.join("20270101000002_one.sql"),
        "INSERT INTO ml_counter (n) VALUES (1);",
    )
    .unwrap();
    std::fs::write(
        dir.join("20270101000003_two.sql"),
        "-- rush:no-transaction\nINSERT INTO ml_counter (n) VALUES (2);",
    )
    .unwrap();
}

async fn rows_of_counter(repo: &Repo) -> usize {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query("SELECT n FROM ml_counter".to_string())
        .column_types([toasty::stmt::Type::I64])
        .exec(&mut conn)
        .await
        .unwrap()
        .len()
}

/// Six callers migrate one fresh database at once. All succeed. Each file runs once.
pub async fn concurrent_migrate(url: &str, dir: &Path) {
    write_files(dir);
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let (url, dir) = (url.to_string(), dir.to_path_buf());
        tasks.push(tokio::spawn(async move {
            let repo = Repo::builder().connect(&url).await.unwrap();
            migrations::migrate(&repo, &dir).await
        }));
    }
    let mut applied = 0;
    for task in tasks {
        let report = task
            .await
            .unwrap()
            .expect("every concurrent migrate succeeds: the loser waits and finds nothing to do");
        applied += report.applied.len();
    }
    assert_eq!(applied, 3, "each file is applied by exactly one caller");

    let repo = Repo::builder().connect(url).await.unwrap();
    assert_eq!(rows_of_counter(&repo).await, 2, "no file ran twice");
    let again = migrations::migrate(&repo, dir).await.unwrap();
    assert!(again.applied.is_empty());
    assert_eq!(again.previously_applied, 3);
}

/// A failing run, a cancelled run and a rollback free the lock: a later call does not hang.
pub async fn lock_is_released(url: &str, dir: &Path) {
    use std::time::Duration;
    let within = |secs| Duration::from_secs(secs);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("20270201000001_ok.sql"),
        "CREATE TABLE ml_ok (n INTEGER);",
    )
    .unwrap();
    std::fs::write(dir.join("20270201000001_ok.down.sql"), "DROP TABLE ml_ok;").unwrap();
    std::fs::write(
        dir.join("20270201000002_bad.sql"),
        "SELECT * FROM no_such_table_ml;",
    )
    .unwrap();
    let repo = Repo::builder().connect(url).await.unwrap();

    // The error path.
    let err = tokio::time::timeout(within(30), migrations::migrate(&repo, dir))
        .await
        .expect("a failing migrate returns")
        .unwrap_err();
    assert!(err.to_string().contains("20270201000002_bad"), "{err}");

    // The cancelled path: the future is dropped at its first await.
    let repo2 = Repo::builder().connect(url).await.unwrap();
    let cancelled = tokio::time::timeout(Duration::ZERO, migrations::migrate(&repo2, dir)).await;
    assert!(cancelled.is_err() || cancelled.unwrap().is_err());

    // Neither left the lock held. The other ledger writers and a third migrate still run.
    let rolled = tokio::time::timeout(within(30), migrations::rollback(&repo, dir, 1))
        .await
        .expect("rollback does not wait for a lock that nobody holds")
        .unwrap();
    assert_eq!(rolled.rolled_back, ["20270201000001_ok"]);
    let again = tokio::time::timeout(within(30), migrations::migrate(&repo, dir))
        .await
        .expect("migrate does not wait for a lock that nobody holds");
    assert!(again.is_err(), "the bad file still fails");
}

/// A caller that is cancelled while its run is in the middle of a slow file does not cut the
/// run short. The run finishes the file on its own task, records it, and frees the lock. The
/// next caller (a repo with its own pool) waits for it and finds the file applied. Before,
/// the statement went on after the lock was free, and its connection went back to the pool
/// with an open transaction: the next run failed (`database is locked`) or hung.
pub async fn lock_is_released_when_cancelled_mid_run(url: &str, dir: &Path, slow_sql: &str) {
    use std::time::Duration;
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("20270301000001_slow.sql"), slow_sql).unwrap();
    let repo = Repo::builder().connect(url).await.unwrap();
    let cancelled =
        tokio::time::timeout(Duration::from_millis(400), migrations::migrate(&repo, dir)).await;
    assert!(
        cancelled.is_err(),
        "the slow file outlasts the timeout, so the caller is cancelled while the run holds the lock"
    );
    let other = Repo::builder().connect(url).await.unwrap();
    let report = tokio::time::timeout(Duration::from_secs(60), migrations::migrate(&other, dir))
        .await
        .expect("the cancelled run ends and frees the lock")
        .unwrap_or_else(|e| panic!("{}", migrations::cli_message(&e)));
    assert!(report.applied.is_empty(), "{:?}", report.applied);
    assert_eq!(
        report.previously_applied, 1,
        "the cancelled caller's run applied the file"
    );
    // Its connection went back to the pool clean: the first repo migrates again.
    let again = tokio::time::timeout(Duration::from_secs(30), migrations::migrate(&repo, dir))
        .await
        .expect("no connection of the first repo holds a transaction")
        .unwrap();
    assert!(again.applied.is_empty());
}
