//! The hook's stored-row read and the write are one transaction.
//!
//! A cross-field rule (`ends_at > starts_at`) is judged against the stored row on a
//! partial update. Without a transaction, two concurrent one-sided updates each read
//! the stale row, each pass, and together commit an invalid state. This test races
//! exactly that on a **file-backed** database (in-memory SQLite gives every pooled
//! connection its own database and hides the race), over many iterations.
//!
//! The Postgres variant runs with `--features postgres` and `TEST_DATABASE_URL`.

use std::collections::BTreeMap;
use std::sync::Arc;

use onrush_orm::{Changeset, FieldRef, Repo, Resource, toasty};
use tokio::sync::Barrier;

fn window_rules<M>(cs: Changeset<M>) -> Changeset<M> {
    let starts_at = FieldRef::<M, i64>::new("starts_at");
    let ends_at = FieldRef::<M, i64>::new("ends_at");
    let (Some(start), Some(end)) = (cs.get(starts_at), cs.get(ends_at)) else {
        return cs;
    };
    if end <= start {
        return cs.add_error(ends_at, "must be after starts_at");
    }
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = window_rules)]
struct RaceWindow {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    starts_at: i64,
    ends_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = window_rules)]
struct OwnedWindow {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(actor)]
    owner_id: i64,
    starts_at: i64,
    ends_at: i64,
}

fn one(k: &str, v: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(k.to_string(), v.to_string())])
}

/// Returns the number of iterations whose final row broke the rule.
async fn race(repo: Repo, iterations: usize, via_changeset: bool) -> usize {
    repo.sync_schema().await.unwrap();
    let row = repo
        .create::<RaceWindow>(&BTreeMap::from([
            ("starts_at".to_string(), "10".to_string()),
            ("ends_at".to_string(), "20".to_string()),
        ]))
        .await
        .unwrap();
    let mut broken = 0;
    for _ in 0..iterations {
        repo.query::<RaceWindow>()
            .update_all_skipping_hook(
                Changeset::new()
                    .put(RaceWindow::STARTS_AT, 10_i64)
                    .put(RaceWindow::ENDS_AT, 20_i64),
            )
            .await
            .unwrap();
        let gate = Arc::new(Barrier::new(2));
        // Alone, each write is valid against (10, 20); together (13, 12) is not.
        let a = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                if via_changeset {
                    repo.update_with::<RaceWindow>(
                        row.id,
                        Changeset::new().put(RaceWindow::ENDS_AT, 12_i64),
                    )
                    .await
                } else {
                    repo.update::<RaceWindow>(row.id, &one("ends_at", "12"))
                        .await
                }
            })
        };
        let b = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                if via_changeset {
                    repo.update_with::<RaceWindow>(
                        row.id,
                        Changeset::new().put(RaceWindow::STARTS_AT, 13_i64),
                    )
                    .await
                } else {
                    repo.update::<RaceWindow>(row.id, &one("starts_at", "13"))
                        .await
                }
            })
        };
        let _ = (a.await.unwrap(), b.await.unwrap());
        let got = repo.fetch::<RaceWindow>(row.id).await.unwrap().unwrap();
        if got.ends_at <= got.starts_at {
            broken += 1;
        }
    }
    broken
}

fn iterations() -> usize {
    std::env::var("HOOK_RACE_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_one_sided_updates_never_break_the_rule_sqlite_file() {
    for via_changeset in [false, true] {
        let dir = onrush_test::unique_temp_dir("orm-hook-race");
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}", dir.join("race.sqlite").display());
        let repo = Repo::builder()
            .register::<RaceWindow>()
            .connect(&url)
            .await
            .unwrap();
        let n = iterations();
        let broken = race(repo, n, via_changeset).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            broken, 0,
            "{broken}/{n} races committed an invalid window (via_changeset={via_changeset})"
        );
    }
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_one_sided_updates_never_break_the_rule_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres hook race: TEST_DATABASE_URL is not set");
        return;
    };
    for via_changeset in [false, true] {
        let repo = Repo::builder()
            .register::<RaceWindow>()
            .connect(&url)
            .await
            .unwrap();
        let n = iterations();
        let broken = race(repo, n, via_changeset).await;
        assert_eq!(
            broken, 0,
            "{broken}/{n} races committed an invalid window (via_changeset={via_changeset})"
        );
    }
}

/// The same race through `ActorRepo` (what the JSON and MCP edges use).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_actor_updates_never_break_the_rule_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-hook-race-actor");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = Repo::builder()
        .register::<OwnedWindow>()
        .connect(&url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let actor = onrush_orm::Actor::user(7);
    let row = repo
        .as_actor(actor)
        .create::<OwnedWindow>(&BTreeMap::from([
            ("starts_at".to_string(), "10".to_string()),
            ("ends_at".to_string(), "20".to_string()),
        ]))
        .await
        .unwrap();
    let n = iterations();
    let mut broken = 0;
    for i in 0..n {
        repo.as_actor(onrush_orm::Actor::System)
            .update_with::<OwnedWindow>(
                row.id,
                Changeset::new()
                    .put(OwnedWindow::STARTS_AT, 10_i64)
                    .put(OwnedWindow::ENDS_AT, 20_i64),
            )
            .await
            .map(|_| ())
            .unwrap_or(());
        let gate = Arc::new(Barrier::new(2));
        let spawn = |key: &'static str, val: &'static str| {
            let (repo, gate, actor) = (repo.clone(), gate.clone(), actor);
            tokio::spawn(async move {
                gate.wait().await;
                // Alternate the params and changeset entry points.
                if i % 2 == 0 {
                    repo.as_actor(actor)
                        .update::<OwnedWindow>(row.id, &one(key, val))
                        .await
                } else {
                    // `key` is a runtime column name: the raw changeset takes it.
                    let cs = Changeset::from_raw(
                        onrush_orm::RawChangeset::new().put(key, val.parse::<i64>().unwrap()),
                    );
                    repo.as_actor(actor)
                        .update_with::<OwnedWindow>(row.id, cs)
                        .await
                }
            })
        };
        let (a, b) = (spawn("ends_at", "12"), spawn("starts_at", "13"));
        let _ = (a.await.unwrap(), b.await.unwrap());
        let got = repo.fetch::<OwnedWindow>(row.id).await.unwrap().unwrap();
        if got.ends_at <= got.starts_at {
            broken += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        broken, 0,
        "{broken}/{n} actor races committed an invalid window"
    );
}
