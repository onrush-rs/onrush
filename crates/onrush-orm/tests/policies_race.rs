//! The write policy is checked **inside the write's transaction**, on the locked row.
//!
//! `Gate`'s update rule is "its owner, while it is not `closed`". A slow typed action
//! (`slow_bump`) bumps `count`; a concurrent trusted writer closes the gate at the same time.
//! Whatever the interleaving, the two must be serializable:
//!
//! * the bump committed  => the closer saw `count == 1` (the bump landed before the close), or
//! * the bump was refused => the closer saw `count == 0`.
//!
//! A bump that commits *after* the close (checked against a stale pre-image) breaks the
//! equivalence `bump_ok == (closer_saw == 1)`. On SQLite the race runs on a **file** database
//! (an in-memory one gives every pooled connection its own database and hides it); the
//! PostgreSQL variant runs with `--features postgres` and `TEST_DATABASE_URL`.

use std::sync::Arc;
use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty,
};
use tokio::sync::Barrier;

#[derive(Clone, toasty::Model, Resource)]
#[table = "pol_gates"]
struct Gate {
    #[key]
    #[auto]
    id: Uuid,
    count: i64,
    #[rush(readonly)]
    closed: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Gate {
    #[policy(update)]
    fn open_and_mine(actor: &Actor) -> Filter<Gate> {
        Filter::owned_by(actor).and(Gate::CLOSED.eq(false))
    }

    #[policy(read)]
    fn mine(actor: &Actor) -> Filter<Gate> {
        Filter::owned_by(actor)
    }

    /// Widen the window between "read the stored row" and "write it".
    #[action]
    async fn slow_bump(&self, _ctx: &ActionContext) -> Result<Changeset<Self>> {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(Changeset::new().put(Gate::COUNT, self.count + 1))
    }
}

const ME: i64 = 7;

fn iterations() -> usize {
    std::env::var("POLICY_RACE_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40)
}

/// Returns how many iterations broke `bump_ok == (closer_saw == 1)`.
async fn race(repo: Repo, n: usize) -> usize {
    repo.sync_schema().await.unwrap();
    let row = repo
        .create_with::<Gate>(
            Changeset::new()
                .put(Gate::COUNT, 0_i64)
                .put(Gate::CLOSED, false)
                .put(Gate::OWNER_ID, ME),
        )
        .await
        .unwrap();
    let mut broken = 0;
    for _ in 0..n {
        repo.update_with::<Gate>(
            row.id,
            Changeset::new()
                .put(Gate::COUNT, 0_i64)
                .put(Gate::CLOSED, false),
        )
        .await
        .unwrap();
        let gate = Arc::new(Barrier::new(2));
        let bump = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                repo.as_actor(Actor::user(ME))
                    .run(Gate::ACTION_SLOW_BUMP, row.id)
                    .await
            })
        };
        let close = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                // Land inside the bump's slow window.
                tokio::time::sleep(Duration::from_millis(2)).await;
                repo.transaction(async |tx| {
                    tx.update_with::<Gate>(row.id, Changeset::new().put(Gate::CLOSED, true))
                        .await?;
                    Ok(tx.fetch_or_404::<Gate>(row.id).await?.count)
                })
                .await
                .unwrap()
            })
        };
        let bump_ok = match bump.await.unwrap() {
            Ok(_) => true,
            Err(e) => {
                assert_eq!(
                    e.status_code(),
                    403,
                    "a refused bump on a readable row is a 403"
                );
                false
            }
        };
        let closer_saw = close.await.unwrap();
        if bump_ok != (closer_saw == 1) {
            broken += 1;
        }
        // The stored count never moves after the close committed.
        let end = repo.fetch_or_404::<Gate>(row.id).await.unwrap();
        assert!(end.closed);
        assert_eq!(end.count, i64::from(bump_ok));
    }
    broken
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_gate_is_never_bumped_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-policy-race");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = Repo::builder()
        .register::<Gate>()
        .connect(&url)
        .await
        .unwrap();
    let n = iterations();
    let broken = race(repo, n).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        broken, 0,
        "{broken}/{n} bumps committed after the gate closed"
    );
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_gate_is_never_bumped_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres policy race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = Repo::builder()
        .register::<Gate>()
        .connect(&url)
        .await
        .unwrap();
    let n = iterations();
    let broken = race(repo, n).await;
    assert_eq!(
        broken, 0,
        "{broken}/{n} bumps committed after the gate closed"
    );
}
