//! The transactional outbox: a job enqueued on a transaction (or in an action) commits and rolls
//! back with it. Shared by the SQLite test (`in_tx.rs`) and the PostgreSQL lane.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use onrush_core::{Error, Result};
use onrush_jobs::testing::enqueued;
use onrush_jobs::{ActionJobs, Job, JobContext, TxJobs, UniqueEnqueue};
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Changeset, Repo, Resource, actions, toasty};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ping {
    pub n: i64,
}

impl Job for Ping {
    const NAME: &'static str = "in_tx_ping";
    async fn perform(self, _ctx: &JobContext) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone, toasty::Model, Resource)]
pub struct Parcel {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 8)]
    pub name: String,
    #[rush(readonly)]
    pub state: String,
}

#[actions]
impl Parcel {
    /// Ship it and queue a ping.
    #[action(many)]
    async fn ship(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue(Ping { n: 1 }).await?;
        Ok(Changeset::new().put(Parcel::STATE, "shipped"))
    }

    /// Queue a ping, then the body fails.
    #[action]
    async fn explode(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue(Ping { n: 2 }).await?;
        Err(Error::internal("boom"))
    }

    /// Queue a ping, then return a changeset that the field rules refuse.
    #[action]
    async fn overflow(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue(Ping { n: 3 }).await?;
        Ok(Changeset::new().put(Parcel::NAME, "far too long a name"))
    }

    /// Queue one ping for each parcel, keyed, so a second run adds none.
    #[action]
    async fn once(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue_unique(&format!("once:{}", self.id), Ping { n: 4 })
            .await?;
        Ok(Changeset::new().put(Parcel::STATE, "once"))
    }

    /// Only Rust runs it (a webhook handler would).
    #[action(edges(none))]
    async fn provider_paid(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue_in(Ping { n: 5 }, Duration::from_secs(3600))
            .await?;
        Ok(Changeset::new().put(Parcel::STATE, "paid"))
    }

    /// Queue a ping while an unscoped guard is alive: refused at once.
    #[action]
    async fn held_unscoped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _tx = ctx.unscoped_tx().await;
        ctx.enqueue(Ping { n: 7 }).await?;
        Ok(Changeset::new().put(Parcel::STATE, "held"))
    }

    /// Queue a ping while a scoped guard is alive: refused at once.
    #[action]
    async fn held_scoped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _tx = ctx.tx().await;
        ctx.enqueue_unique("held", Ping { n: 8 }).await?;
        Ok(Changeset::new().put(Parcel::STATE, "held"))
    }

    /// Queue two pings from sibling futures, with no guard of the body: they take turns.
    #[action]
    async fn siblings(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let (a, b) = tokio::join!(ctx.enqueue(Ping { n: 11 }), ctx.enqueue(Ping { n: 12 }));
        a?;
        b?;
        Ok(Changeset::new().put(Parcel::STATE, "siblings"))
    }

    /// Queue a ping through the guard: works.
    #[action]
    async fn guard_verb(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        tx.enqueue(Ping { n: 9 }).await?;
        drop(tx);
        ctx.enqueue(Ping { n: 10 }).await?;
        Ok(Changeset::new().put(Parcel::STATE, "guarded"))
    }

    /// Create a parcel and queue a ping.
    #[action]
    async fn draft(ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.enqueue(Ping { n: 6 }).await?;
        Ok(Changeset::new().put(Parcel::NAME, "drafted"))
    }
}

pub const TABLES: [&str; 1] = ["parcels"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A repo on a file database (SQLite) with an empty jobs table. A file, not memory, so that a
/// second connection can look at the queue while a transaction is open.
pub async fn sqlite_repo(tag: &str) -> (Repo, std::path::PathBuf) {
    let dir = onrush_test::unique_temp_dir(&format!("jobs-in-tx-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .register::<Parcel>()
        .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    (repo, dir)
}

/// Empty the queue and the parcels: the PostgreSQL lane shares one database across cases.
pub async fn clean(repo: &Repo) {
    let mut conn = repo.db().connection().await.unwrap();
    for sql in ["DELETE FROM onrush_jobs", "DELETE FROM parcels"] {
        toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
    }
}

async fn parcel(repo: &Repo, name: &str) -> Parcel {
    repo.create::<Parcel>(&params(&[("name", name)]))
        .await
        .unwrap()
}

async fn pings(repo: &Repo) -> Vec<i64> {
    enqueued::<Ping>(repo)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.n)
        .collect()
}

/// `ctx.enqueue` while a guard of `ctx.tx()` or `ctx.unscoped_tx()` is alive fails at once with
/// an error that names the verb and the fix. It used to wait on its own task's guard.
pub async fn case_enqueue_with_a_live_guard_fails_fast(repo: &Repo) {
    clean(repo).await;
    let p = parcel(repo, "held").await;
    for action in [Parcel::ACTION_HELD_UNSCOPED, Parcel::ACTION_HELD_SCOPED] {
        let out = tokio::time::timeout(Duration::from_secs(5), repo.run(action, p.id))
            .await
            .expect("the call must fail fast, not wait");
        let message = out.expect_err("a live guard").to_string();
        assert!(message.contains("guard"), "{message}");
        assert!(message.contains("enqueue"), "{message}");
    }
    assert!(pings(repo).await.is_empty());
    let after = repo.fetch::<Parcel>(p.id).await.unwrap().unwrap();
    assert_eq!(after.state, "", "the failed action rolled back");

    // The verb on the guard, and `ctx.enqueue` after the guard dropped, both work.
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        repo.run(Parcel::ACTION_GUARD_VERB, p.id),
    )
    .await
    .expect("no wait")
    .unwrap();
    assert_eq!(out.state, "guarded");
    assert_eq!(pings(repo).await, [9, 10]);

    // Two `ctx.enqueue` calls in sibling futures hold no guard of the body: the second waits
    // for the first, it does not fail.
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        repo.run(Parcel::ACTION_SIBLINGS, p.id),
    )
    .await
    .expect("no wait")
    .unwrap();
    assert_eq!(out.state, "siblings");
    let mut got = pings(repo).await;
    got.sort();
    assert_eq!(got, [9, 10, 11, 12]);
}

/// A job enqueued on the transaction exists after the commit, and not before.
pub async fn case_the_job_commits_with_the_write(repo: &Repo) {
    clean(repo).await;
    repo.transaction(async |tx| {
        tx.create::<Parcel>(&params(&[("name", "a")])).await?;
        tx.enqueue(Ping { n: 10 }).await?;
        // The row is invisible to another connection until the commit: no worker can claim it.
        assert!(pings(repo).await.is_empty(), "visible before the commit");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(pings(repo).await, [10]);
    assert_eq!(repo.count::<Parcel>().await.unwrap(), 1);
}

/// A rollback takes the job with it, and so does a failed commit path (an `Err`).
pub async fn case_a_rollback_drops_the_job(repo: &Repo) {
    clean(repo).await;
    let out: Result<()> = repo
        .transaction(async |tx| {
            tx.create::<Parcel>(&params(&[("name", "gone")])).await?;
            tx.enqueue(Ping { n: 11 }).await?;
            Err(Error::internal("abort"))
        })
        .await;
    assert!(out.is_err());
    assert!(pings(repo).await.is_empty());
    assert_eq!(repo.count::<Parcel>().await.unwrap(), 0);
}

/// A rolled-back savepoint drops its jobs. A released one keeps them.
pub async fn case_savepoints_drop_or_keep_their_jobs(repo: &Repo) {
    clean(repo).await;
    repo.transaction(async |tx| {
        tx.enqueue(Ping { n: 20 }).await?;
        tx.transaction(async |sp| {
            sp.enqueue(Ping { n: 21 }).await?;
            Ok(())
        })
        .await?;
        let failed: Result<()> = tx
            .transaction(async |sp| {
                sp.enqueue(Ping { n: 22 }).await?;
                Err(Error::internal("inner failure"))
            })
            .await;
        assert!(failed.is_err());
        // The outer transaction is still usable after the savepoint failed.
        tx.enqueue(Ping { n: 23 }).await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(pings(repo).await, [20, 21, 23]);
}

/// `enqueue_in` and `enqueue_at` park the job as scheduled, and an `enqueue_at` in the past is
/// available now.
pub async fn case_delayed_jobs_are_scheduled(repo: &Repo) {
    clean(repo).await;
    repo.transaction(async |tx| {
        tx.enqueue_in(Ping { n: 30 }, Duration::from_secs(3600))
            .await?;
        tx.enqueue_at(Ping { n: 31 }, jiff::Timestamp::UNIX_EPOCH)
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    let stats = onrush_jobs::stats(repo).await.unwrap();
    assert_eq!((stats.scheduled, stats.available), (1, 1), "{stats:?}");
}

/// `enqueue_unique` on a transaction: the second call with a key skips, the check sees the
/// transaction's own uncommitted job, and a rolled-back key is free again.
pub async fn case_unique_jobs_in_a_transaction(repo: &Repo) {
    clean(repo).await;
    let kinds = repo
        .transaction(async |tx| {
            let first = tx.enqueue_unique("k", Ping { n: 40 }).await?;
            let second = tx.enqueue_unique("k", Ping { n: 41 }).await?;
            // A violation must not poison the transaction (PostgreSQL aborts on a failed statement).
            tx.create::<Parcel>(&params(&[("name", "after")])).await?;
            Ok((first, second))
        })
        .await
        .unwrap();
    assert!(matches!(kinds.0, UniqueEnqueue::Inserted(_)), "{kinds:?}");
    assert_eq!(kinds.1, UniqueEnqueue::Skipped(kinds.0.id()));
    assert_eq!(pings(repo).await, [40]);

    // A committed pending job with the key makes a later transaction skip.
    let third = repo
        .transaction(async |tx| tx.enqueue_unique("k", Ping { n: 42 }).await)
        .await
        .unwrap();
    assert_eq!(third, UniqueEnqueue::Skipped(kinds.0.id()));

    // A key taken in a transaction that rolls back is free.
    let out: Result<()> = repo
        .transaction(async |tx| {
            tx.enqueue_unique("fresh", Ping { n: 43 }).await?;
            Err(Error::internal("abort"))
        })
        .await;
    assert!(out.is_err());
    let again = repo
        .transaction(async |tx| tx.enqueue_unique("fresh", Ping { n: 44 }).await)
        .await
        .unwrap();
    assert!(again.inserted(), "{again:?}");
    assert_eq!(pings(repo).await, [40, 44]);
}

/// Two transactions race for one key. Exactly one inserts. The loser skips and its own
/// transaction stays usable. On PostgreSQL the loser's insert waits for the winner and then
/// violates the unique index. On SQLite the writers queue, so the loser sees the committed key.
pub async fn case_a_racing_unique_key_inserts_once(repo: &Repo) {
    clean(repo).await;
    let winner = async {
        repo.transaction(async |tx| {
            let out = tx.enqueue_unique("race", Ping { n: 50 }).await?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(out)
        })
        .await
        .unwrap()
    };
    let loser = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        repo.transaction(async |tx| {
            let out = tx.enqueue_unique("race", Ping { n: 51 }).await?;
            tx.create::<Parcel>(&params(&[("name", "ok")])).await?;
            Ok(out)
        })
        .await
        .unwrap()
    };
    let (a, b) = tokio::join!(winner, loser);
    assert!(a.inserted(), "{a:?}");
    assert_eq!(b, UniqueEnqueue::Skipped(a.id()));
    assert_eq!(pings(repo).await, [50]);
    assert_eq!(repo.count::<Parcel>().await.unwrap(), 1);
}

/// A typed action: the job commits with the action's own update.
pub async fn case_an_action_enqueues_with_its_update(repo: &Repo) {
    clean(repo).await;
    let p = parcel(repo, "p").await;
    let shipped = repo.run(Parcel::ACTION_SHIP, p.id).await.unwrap();
    assert_eq!(shipped.state, "shipped");
    assert_eq!(pings(repo).await, [1]);
}

/// A failing body, a refused changeset and a hidden row leave no job.
pub async fn case_a_failed_action_leaves_no_job(repo: &Repo) {
    clean(repo).await;
    let p = parcel(repo, "p").await;
    assert!(repo.run(Parcel::ACTION_EXPLODE, p.id).await.is_err());
    assert!(repo.run(Parcel::ACTION_OVERFLOW, p.id).await.is_err());
    assert!(
        repo.run(Parcel::ACTION_SHIP, Uuid::from_u128(404))
            .await
            .is_err()
    );
    assert!(pings(repo).await.is_empty(), "{:?}", pings(repo).await);
    let same = repo.fetch::<Parcel>(p.id).await.unwrap().unwrap();
    assert_eq!(same.state, "");
}

/// `run_many` is one transaction: one bad id drops every job, and all good ids queue one each.
pub async fn case_run_many_is_all_or_nothing(repo: &Repo) {
    clean(repo).await;
    let a = parcel(repo, "a").await;
    let b = parcel(repo, "b").await;
    // `run_many` runs the ids in sorted order. The missing id sorts last, so `a` and `b` have
    // queued their jobs in the transaction before it fails.
    let out = repo
        .run_many(
            Parcel::ACTION_SHIP,
            &[a.id, b.id, Uuid::from_u128(u128::MAX)],
        )
        .await;
    assert!(out.is_err());
    assert!(pings(repo).await.is_empty(), "{:?}", pings(repo).await);
    repo.run_many(Parcel::ACTION_SHIP, &[a.id, b.id])
        .await
        .unwrap();
    assert_eq!(pings(repo).await, [1, 1]);
}

/// A collection action creates its row through the create path and queues its job in that
/// transaction. A keyed action twice on one row queues once.
pub async fn case_collection_and_keyed_actions(repo: &Repo) {
    clean(repo).await;
    let made = repo.run_collection(Parcel::ACTION_DRAFT).await.unwrap();
    assert_eq!(made.name, "drafted");
    assert_eq!(pings(repo).await, [6]);

    clean(repo).await;
    let p = parcel(repo, "p").await;
    repo.run(Parcel::ACTION_ONCE, p.id).await.unwrap();
    repo.run(Parcel::ACTION_ONCE, p.id).await.unwrap();
    assert_eq!(pings(repo).await, [4]);
}

/// An `edges(none)` action (the webhook shape) enqueues like any other.
pub async fn case_an_edgeless_action_enqueues(repo: &Repo) {
    clean(repo).await;
    let p = parcel(repo, "p").await;
    let paid = repo.run(Parcel::ACTION_PROVIDER_PAID, p.id).await.unwrap();
    assert_eq!(paid.state, "paid");
    let stats = onrush_jobs::stats(repo).await.unwrap();
    assert_eq!(stats.scheduled, 1, "{stats:?}");
}

static COUNT: AtomicUsize = AtomicUsize::new(0);

pub async fn exercise(repo: &Repo) {
    COUNT.fetch_add(1, Ordering::SeqCst);
    case_the_job_commits_with_the_write(repo).await;
    case_a_rollback_drops_the_job(repo).await;
    case_savepoints_drop_or_keep_their_jobs(repo).await;
    case_delayed_jobs_are_scheduled(repo).await;
    case_unique_jobs_in_a_transaction(repo).await;
    case_a_racing_unique_key_inserts_once(repo).await;
    case_an_action_enqueues_with_its_update(repo).await;
    case_a_failed_action_leaves_no_job(repo).await;
    case_run_many_is_all_or_nothing(repo).await;
    case_collection_and_keyed_actions(repo).await;
    case_an_edgeless_action_enqueues(repo).await;
    case_enqueue_with_a_live_guard_fails_fast(repo).await;
}
