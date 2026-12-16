//! A second `ctx.tx()` or `ctx.unscoped_tx()` while a guard is alive fails at once with a named
//! error. It used to wait for ever (R8-7). Every test has a timeout: a wait fails the test.

use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Actor, Changeset, Error, Repo, Resource, Result, actions, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "tg_crates"]
struct Crate {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    note: String,
}

#[actions]
impl Crate {
    #[action]
    async fn scoped_after_unscoped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _held = ctx.unscoped_tx().await;
        let _second = ctx.tx().await;
        Ok(Changeset::new().put(Crate::NOTE, "unreachable"))
    }

    #[action]
    async fn unscoped_after_scoped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _held = ctx.tx().await;
        let _second = ctx.unscoped_tx().await;
        Ok(Changeset::new().put(Crate::NOTE, "unreachable"))
    }

    #[action]
    async fn unscoped_after_unscoped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _held = ctx.unscoped_tx().await;
        let _second = ctx.unscoped_tx().await;
        Ok(Changeset::new().put(Crate::NOTE, "unreachable"))
    }

    /// A sibling future asks while the other holds a guard across an await: refused too.
    #[action]
    async fn sibling_futures(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        tokio::join!(
            async {
                // The engine may drop this branch in the middle of its read: the
                // transaction must still roll back and free its connection.
                let mut held = ctx.unscoped_tx().await;
                let _ = held.count::<Crate>().await;
                tokio::task::yield_now().await;
                drop(held);
            },
            async {
                let _second = ctx.tx().await;
            }
        );
        Ok(Changeset::new().put(Crate::NOTE, "unreachable"))
    }

    /// A timeout around the second call does not hide the misuse.
    #[action]
    async fn timed_second(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _held = ctx.unscoped_tx().await;
        let _ = tokio::time::timeout(Duration::from_millis(50), ctx.tx()).await;
        Ok(Changeset::new().put(Crate::NOTE, "unreachable"))
    }

    /// The collection engine refuses a second guard as the member engine does.
    #[action]
    async fn fresh(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _held = ctx.tx().await;
        let _second = ctx.unscoped_tx().await;
        Ok(Changeset::new().put(Crate::NOTE, "unreachable"))
    }

    /// The right way: drop first, then ask again.
    #[action]
    async fn dropped_first(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let tx = ctx.unscoped_tx().await;
        drop(tx);
        let _again = ctx.tx().await;
        Ok(Changeset::new().put(Crate::NOTE, "dropped"))
    }

    /// The other right way: read as the actor through the guard that the body holds.
    #[action]
    async fn scoped_from_guard(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        let seen = tx.as_actor(*ctx.actor()).list::<Crate>().await?.len();
        Ok(Changeset::new().put(Crate::NOTE, format!("saw {seen}")))
    }
}

async fn setup() -> (Repo, Crate) {
    // In-memory SQLite has a pool of one connection: a failed run that kept its connection
    // would make every later call in the test wait.
    let repo = Repo::builder()
        .register::<Crate>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    seed(repo).await
}

async fn seed(repo: Repo) -> (Repo, Crate) {
    repo.sync_schema().await.unwrap();
    let row = repo
        .create_with::<Crate>(Changeset::new().put(Crate::NOTE, ""))
        .await
        .unwrap();
    (repo, row)
}

async fn run(
    repo: &Repo,
    id: Uuid,
    action: onrush_orm::ActionRef<Crate>,
) -> std::result::Result<Result<Crate>, tokio::time::error::Elapsed> {
    tokio::time::timeout(
        Duration::from_secs(10),
        repo.as_actor(Actor::System).run(action, id),
    )
    .await
}

fn assert_named<T: std::fmt::Debug>(
    result: std::result::Result<Result<T>, tokio::time::error::Elapsed>,
) {
    let err = result
        .expect("the call waited for ever instead of failing")
        .expect_err("a second guard must be refused");
    assert!(matches!(err, Error::Internal(_)), "{err:?}");
    let text = format!("{err:#}");
    assert!(text.contains("Drop the earlier guard first"), "{text}");
}

#[tokio::test]
async fn a_second_guard_fails_at_once_and_names_the_fix() {
    let (repo, row) = setup().await;
    assert_named(run(&repo, row.id, Crate::ACTION_SCOPED_AFTER_UNSCOPED).await);
    assert_named(run(&repo, row.id, Crate::ACTION_UNSCOPED_AFTER_SCOPED).await);
    assert_named(run(&repo, row.id, Crate::ACTION_UNSCOPED_AFTER_UNSCOPED).await);
    // The failed runs rolled back: the row is as it was, and the repo still works.
    assert_eq!(repo.fetch::<Crate>(row.id).await.unwrap().unwrap().note, "");
}

#[tokio::test]
async fn dropping_the_guard_or_using_it_still_works() {
    let (repo, row) = setup().await;
    let done = run(&repo, row.id, Crate::ACTION_DROPPED_FIRST)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.note, "dropped");
    let seen = run(&repo, row.id, Crate::ACTION_SCOPED_FROM_GUARD)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seen.note, "saw 1");
}

#[tokio::test]
async fn siblings_a_timeout_collections_and_run_many_fail_at_once() {
    let (repo, row) = setup().await;
    assert_named(run(&repo, row.id, Crate::ACTION_SIBLING_FUTURES).await);
    assert_named(run(&repo, row.id, Crate::ACTION_TIMED_SECOND).await);
    assert_named(
        tokio::time::timeout(
            Duration::from_secs(10),
            repo.run_collection(Crate::ACTION_FRESH),
        )
        .await,
    );
    let other = repo
        .create_with::<Crate>(Changeset::new().put(Crate::NOTE, ""))
        .await
        .unwrap();
    assert_named(
        tokio::time::timeout(
            Duration::from_secs(10),
            repo.run_many(Crate::ACTION_SCOPED_AFTER_UNSCOPED, &[row.id, other.id]),
        )
        .await,
    );
    // Nothing committed, and the one pooled connection came back.
    assert_eq!(repo.count::<Crate>().await.unwrap(), 2);
    assert_eq!(repo.fetch::<Crate>(row.id).await.unwrap().unwrap().note, "");
}

/// PostgreSQL with a pool of one connection: a failed run must roll back and give its
/// connection back, or the next call waits for the pool.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_second_guard_frees_the_connection_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping the postgres guard test: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = Repo::builder()
        .register::<Crate>()
        .pool(onrush_orm::PoolOptions {
            max_size: Some(1),
            ..Default::default()
        })
        .connect(&url)
        .await
        .unwrap();
    let (repo, row) = seed(repo).await;
    for _ in 0..3 {
        assert_named(run(&repo, row.id, Crate::ACTION_SCOPED_AFTER_UNSCOPED).await);
        assert_named(run(&repo, row.id, Crate::ACTION_SIBLING_FUTURES).await);
    }
    assert_eq!(repo.fetch::<Crate>(row.id).await.unwrap().unwrap().note, "");
    let done = run(&repo, row.id, Crate::ACTION_DROPPED_FIRST)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.note, "dropped");
}
