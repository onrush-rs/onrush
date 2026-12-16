//! `TxRepo::after_commit` and `ActionContext::after_commit`: a callback runs once, after the
//! commit, and never on a rollback. Shared by the SQLite test (`after_commit.rs`) and the
//! PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Changeset, Error, Repo, Resource, Result, actions, toasty};

/// Callbacks append their tag here, so a test sees which ran and in what order.
type Log = Arc<Mutex<Vec<String>>>;

fn log() -> Log {
    Log::default()
}

fn seen(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

fn tag(log: &Log, name: &'static str) -> impl FnOnce() + Send + 'static {
    let log = Arc::clone(log);
    move || log.lock().unwrap().push(name.to_string())
}

/// The log that the next action call writes to: a body cannot take a parameter. The action cases
/// run one at a time (`ACTION_GATE`), so two of them never swap the log under each other.
static ACTION_LOG: Mutex<Option<Log>> = Mutex::new(None);
static ACTION_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn action_log() -> Log {
    ACTION_LOG
        .lock()
        .unwrap()
        .clone()
        .expect("the test set the log")
}

#[derive(Clone, toasty::Model, Resource)]
pub struct AcItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 8)]
    pub name: String,
    #[rush(readonly)]
    pub state: String,
}

#[actions]
impl AcItem {
    /// Registers a callback and succeeds.
    #[action(many)]
    async fn ship(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.after_commit(tag(&action_log(), "ship")).await;
        Ok(Changeset::new().put(AcItem::STATE, "shipped"))
    }

    /// Registers callbacks while guards of the action's transaction are alive.
    #[action]
    async fn ship_held(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        ctx.after_commit(tag(&action_log(), "held")).await;
        tx.after_commit(tag(&action_log(), "on-guard"));
        drop(tx);
        let scoped = ctx.tx().await;
        ctx.after_commit(tag(&action_log(), "held-scoped")).await;
        drop(scoped);
        ctx.after_commit(tag(&action_log(), "free")).await;
        Ok(Changeset::new().put(AcItem::STATE, "shipped"))
    }

    /// Registers a callback with a guard alive, then the body fails.
    #[action]
    async fn explode_held(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _tx = ctx.unscoped_tx().await;
        ctx.after_commit(tag(&action_log(), "explode-held")).await;
        Err(Error::internal("boom"))
    }

    /// Registers a callback, then the body fails.
    #[action]
    async fn explode(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.after_commit(tag(&action_log(), "explode")).await;
        Err(Error::internal("boom"))
    }

    /// Registers a callback, then returns a changeset that the field rules refuse.
    #[action]
    async fn overflow(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.after_commit(tag(&action_log(), "overflow")).await;
        Ok(Changeset::new().put(AcItem::NAME, "far too long a name"))
    }
}

pub const TABLES: [&str; 1] = ["ac_items"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register::<AcItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn item(repo: &Repo, name: &str) -> AcItem {
    repo.create::<AcItem>(&params(&[("name", name)]))
        .await
        .unwrap()
}

/// Callbacks run after the closure returned, once each, in registration order.
pub async fn case_runs_after_commit_in_order(repo: &Repo) {
    let log = log();
    let inside = repo
        .transaction(async |tx| {
            tx.after_commit(tag(&log, "first"));
            tx.after_commit(tag(&log, "second"));
            tx.create::<AcItem>(&params(&[("name", "a")])).await?;
            // The transaction is still open: nothing ran yet.
            Ok(seen(&log))
        })
        .await
        .unwrap();
    assert!(inside.is_empty(), "ran before the commit: {inside:?}");
    assert_eq!(seen(&log), ["first", "second"]);
}

/// An `Err` rolls back, and no callback runs.
pub async fn case_a_rollback_runs_none(repo: &Repo) {
    let log = log();
    let before = repo.count::<AcItem>().await.unwrap();
    let out: Result<()> = repo
        .transaction(async |tx| {
            tx.after_commit(tag(&log, "never"));
            tx.create::<AcItem>(&params(&[("name", "gone")])).await?;
            Err(Error::internal("abort"))
        })
        .await;
    assert!(out.is_err());
    assert!(seen(&log).is_empty(), "{:?}", seen(&log));
    assert_eq!(repo.count::<AcItem>().await.unwrap(), before);
}

/// A savepoint that releases hands its callbacks to the enclosing transaction. A savepoint that
/// rolls back drops its own, and the outer commit keeps the rest.
pub async fn case_savepoints_keep_or_drop_their_callbacks(repo: &Repo) {
    let log = log();
    repo.transaction(async |tx| {
        tx.after_commit(tag(&log, "outer"));
        tx.transaction(async |sp| {
            sp.after_commit(tag(&log, "kept"));
            Ok(())
        })
        .await?;
        let dropped: Result<()> = tx
            .transaction(async |sp| {
                sp.after_commit(tag(&log, "dropped"));
                Err(Error::internal("inner failure"))
            })
            .await;
        assert!(dropped.is_err());
        // Nothing ran yet, inside the open transaction.
        assert!(seen(&log).is_empty());
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(seen(&log), ["outer", "kept"]);

    // A released savepoint inside a transaction that then rolls back runs nothing.
    let log = self::log();
    let out: Result<()> = repo
        .transaction(async |tx| {
            tx.transaction(async |sp| {
                sp.after_commit(tag(&log, "released"));
                Ok(())
            })
            .await?;
            Err(Error::internal("outer failure"))
        })
        .await;
    assert!(out.is_err());
    assert!(seen(&log).is_empty(), "{:?}", seen(&log));
}

/// A panicking callback is logged. The commit stands and the next callback still runs.
pub async fn case_a_panicking_callback_does_not_undo_the_commit(repo: &Repo) {
    let log = log();
    let before = repo.count::<AcItem>().await.unwrap();
    repo.transaction(async |tx| {
        tx.after_commit(|| panic!("callback bug"));
        tx.after_commit(tag(&log, "after the panic"));
        tx.create::<AcItem>(&params(&[("name", "kept")])).await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(seen(&log), ["after the panic"]);
    assert_eq!(repo.count::<AcItem>().await.unwrap(), before + 1);
}

/// An action's callback runs once, after its own update committed.
pub async fn case_an_action_callback_runs_after_the_action_commits(repo: &Repo) {
    let _gate = ACTION_GATE.lock().await;
    let log = log();
    *ACTION_LOG.lock().unwrap() = Some(Arc::clone(&log));
    let it = item(repo, "ok").await;
    let shipped = repo.run(AcItem::ACTION_SHIP, it.id).await.unwrap();
    assert_eq!(shipped.state, "shipped");
    assert_eq!(seen(&log), ["ship"]);
}

/// `ctx.after_commit` while a guard of `ctx.tx()` or `ctx.unscoped_tx()` is alive does not
/// hang: the callback waits and runs after the commit. A failed action runs none.
pub async fn case_an_action_callback_works_with_a_live_guard(repo: &Repo) {
    let _gate = ACTION_GATE.lock().await;
    let log = log();
    *ACTION_LOG.lock().unwrap() = Some(Arc::clone(&log));
    let it = item(repo, "held").await;
    let run = repo.run(AcItem::ACTION_SHIP_HELD, it.id);
    let shipped = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("the action must not wait for its own guard")
        .unwrap();
    assert_eq!(shipped.state, "shipped");
    let mut got = seen(&log);
    got.sort();
    assert_eq!(got, ["free", "held", "held-scoped", "on-guard"]);

    log.lock().unwrap().clear();
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        repo.run(AcItem::ACTION_EXPLODE_HELD, it.id),
    )
    .await
    .expect("no wait");
    assert!(out.is_err());
    assert!(seen(&log).is_empty(), "{:?}", seen(&log));
}

/// A failing body, a refused changeset and a rolled-back `run_many` run no callback.
pub async fn case_a_failed_action_runs_no_callback(repo: &Repo) {
    let _gate = ACTION_GATE.lock().await;
    let log = log();
    *ACTION_LOG.lock().unwrap() = Some(Arc::clone(&log));
    let it = item(repo, "bad").await;
    assert!(repo.run(AcItem::ACTION_EXPLODE, it.id).await.is_err());
    assert!(repo.run(AcItem::ACTION_OVERFLOW, it.id).await.is_err());
    assert!(seen(&log).is_empty(), "{:?}", seen(&log));

    // `run_many`: the second id does not exist, so the first id's callback must not run.
    // `run_many` runs the ids in sorted order, and the missing id sorts last: the first id
    // registers its callback before the run fails.
    let one = item(repo, "one").await;
    let out = repo
        .run_many(AcItem::ACTION_SHIP, &[one.id, Uuid::from_u128(u128::MAX)])
        .await;
    assert!(out.is_err());
    assert!(seen(&log).is_empty(), "{:?}", seen(&log));
    let unchanged = repo.fetch::<AcItem>(one.id).await.unwrap().unwrap();
    assert_eq!(unchanged.state, "");

    // The same ids that exist all run: one callback for each, after the commit.
    let two = item(repo, "two").await;
    repo.run_many(AcItem::ACTION_SHIP, &[one.id, two.id])
        .await
        .unwrap();
    assert_eq!(seen(&log), ["ship", "ship"]);
}

/// Records each committed batch into the log, so a test sees notices and callbacks in one order.
struct LogSink(Log);

impl onrush_orm::ChangeSink for LogSink {
    fn publish(&self, _batch: &[onrush_orm::ChangeNotice]) {
        self.0.lock().unwrap().push("notices".to_string());
    }
}

/// The callbacks run after the commit published its change notices (which happens only once
/// `COMMIT` returned `Ok`).
pub async fn case_callbacks_run_after_the_notices(repo: &Repo) {
    let log = log();
    repo.add_change_sink(Arc::new(LogSink(Arc::clone(&log))));
    repo.transaction(async |tx| {
        tx.after_commit(tag(&log, "callback"));
        tx.create::<AcItem>(&params(&[("name", "n")])).await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(seen(&log), ["notices", "callback"]);
}

pub async fn exercise(repo: &Repo) {
    case_runs_after_commit_in_order(repo).await;
    case_callbacks_run_after_the_notices(repo).await;
    case_a_rollback_runs_none(repo).await;
    case_savepoints_keep_or_drop_their_callbacks(repo).await;
    case_a_panicking_callback_does_not_undo_the_commit(repo).await;
    case_an_action_callback_runs_after_the_action_commits(repo).await;
    case_a_failed_action_runs_no_callback(repo).await;
    case_an_action_callback_works_with_a_live_guard(repo).await;
}
