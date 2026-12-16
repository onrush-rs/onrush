//! A `#[policy]` on a `#[rush(parent)]` child that takes the parent row:
//! `fn(&Actor, &Payment, &Order) -> Access` (ADR 0046).
//!
//! The rule judges the write with the parent locked in the write's transaction, on every path
//! that writes a child: `ActorRepo::under(..)`, a scoped transaction in an action, `run_many`,
//! and the member operations (update, destroy, typed actions). The race at the end runs on a
//! file SQLite database; the PostgreSQL variant needs `--features postgres` and
//! `TEST_DATABASE_URL` (SQLite serializes every writer, so only PostgreSQL proves the lock).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Action, ActionContext, Actor, Changeset, Filter, Repo, Resource, Result, actions,
    toasty,
};
use tokio::sync::Barrier;

const ALICE: i64 = 1;
const BOB: i64 = 2;

/// An order: open until it is closed.
#[derive(Clone, toasty::Model, Resource)]
pub struct PpOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(readonly)]
    pub status: String,
    /// How many payments the order held when it closed.
    #[rush(readonly)]
    pub payments_at_close: i64,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub payments: onrush_orm::HasMany<PpPayment>,
}

#[actions]
impl PpOrder {
    /// Close the order. The pause between the read and the write is the window of the race.
    #[action]
    async fn close(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let held = ctx
            .unscoped_tx()
            .await
            .count_where::<PpPayment>(PpPayment::PP_ORDER_ID.eq(self.id))
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(Changeset::new()
            .put(PpOrder::STATUS, "closed".to_string())
            .put(PpOrder::PAYMENTS_AT_CLOSE, i64::try_from(held).unwrap()))
    }

    /// Void every payment: the action holds the order, then writes the payments.
    #[action]
    async fn void_payments(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        tokio::time::sleep(Duration::from_millis(15)).await;
        let mut tx = ctx.unscoped_tx().await;
        tx.query::<PpPayment>()
            .filter(PpPayment::PP_ORDER_ID.eq(self.id))
            .update_all(Changeset::new().put(PpPayment::VOIDED, true))
            .await?;
        Ok(Changeset::unchanged())
    }

    /// Close the order, then add a payment in the same transaction: the rule of the payment
    /// reads the order as this transaction left it.
    #[action]
    async fn close_then_pay(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.unscoped_tx()
            .await
            .update_with::<PpOrder>(
                self.id,
                Changeset::new().put(PpOrder::STATUS, "closed".to_string()),
            )
            .await?;
        let mut tx = ctx.tx().await;
        let mut under = tx.under::<PpOrder>(self.id).await?;
        under
            .create_with(Changeset::new().put(PpPayment::AMOUNT, 5_i64))
            .await?;
        Ok(Changeset::unchanged())
    }

    /// Add a payment from inside an action, as the actor.
    #[action]
    async fn add_payment(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut under = tx.under::<PpOrder>(self.id).await?;
        under
            .create_with(Changeset::new().put(PpPayment::AMOUNT, 5_i64))
            .await?;
        Ok(Changeset::unchanged())
    }
}

/// A payment on an order. Nobody may write one on a closed order.
#[derive(Clone, toasty::Model, Resource)]
pub struct PpPayment {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub amount: i64,
    #[rush(readonly)]
    pub voided: bool,
    #[rush(parent)]
    #[index]
    pub pp_order_id: Uuid,
    #[belongs_to(key = pp_order_id, references = id)]
    pub pp_order: onrush_orm::BelongsTo<PpOrder>,
}

/// A till rings up a payment on an order from an action of its own: the only lock of the order
/// in that transaction is the one that `ScopedTx::create_with` takes.
#[derive(Clone, toasty::Model, Resource)]
pub struct PpTill {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(readonly)]
    pub order_id: Uuid,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl PpTill {
    /// Ring up a payment on the order of the till.
    #[action]
    async fn ring(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut under = tx.under::<PpOrder>(self.order_id).await?;
        under
            .create_with(Changeset::new().put(PpPayment::AMOUNT, 5_i64))
            .await?;
        Ok(Changeset::unchanged())
    }
}

fn while_open(order: &PpOrder) -> Access {
    Access::require(order.status == "open", "the order is closed")
}

#[actions]
impl PpPayment {
    /// Void a payment.
    #[action]
    fn void(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(PpPayment::VOIDED, true))
    }

    /// Void a payment slowly: the rule decides before the pause, the write lands after it.
    /// It has no policy of its own, so the `update` rule judges it.
    #[action]
    async fn void_slowly(&self, _ctx: &ActionContext) -> Result<Changeset<Self>> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(Changeset::new().put(PpPayment::VOIDED, true))
    }

    /// A tip of one: a collection action creates through the create path.
    #[action]
    fn tip() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(PpPayment::AMOUNT, 1_i64))
    }

    #[policy(action = tip)]
    fn may_tip(_actor: &Actor) -> Access {
        Access::allow()
    }

    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<PpPayment> {
        Filter::always()
    }

    #[policy(create)]
    fn may_add(_actor: &Actor, _payment: &PpPayment, order: &PpOrder) -> Access {
        while_open(order)
    }

    #[policy(update)]
    fn may_edit(_actor: &Actor, _payment: &PpPayment, order: &PpOrder) -> Access {
        while_open(order)
    }

    #[policy(destroy)]
    fn may_remove(_actor: &Actor, _payment: &PpPayment, order: &PpOrder) -> Access {
        while_open(order)
    }

    #[policy(action = void)]
    fn may_void(_actor: &Actor, _payment: &PpPayment, order: &PpOrder) -> Access {
        while_open(order)
    }
}

async fn repo_on(url: &str) -> Repo {
    let repo = Repo::builder()
        .register::<PpOrder>()
        .register::<PpPayment>()
        .register::<PpTill>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn new_order(repo: &Repo, owner: i64) -> PpOrder {
    repo.create_with::<PpOrder>(
        Changeset::new()
            .put(PpOrder::STATUS, "open".to_string())
            .put(PpOrder::PAYMENTS_AT_CLOSE, 0_i64)
            .put(PpOrder::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn close_order(repo: &Repo, order: &PpOrder) {
    repo.update_with::<PpOrder>(
        order.id,
        Changeset::new().put(PpOrder::STATUS, "closed".to_string()),
    )
    .await
    .unwrap();
}

fn amount(n: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("amount".to_string(), n.to_string())])
}

async fn add_trusted(repo: &Repo, order: &PpOrder) -> PpPayment {
    repo.as_actor(Actor::System)
        .under::<PpOrder>(order.id)
        .await
        .unwrap()
        .create::<PpPayment>(&amount("3"))
        .await
        .unwrap()
}

fn status(e: &onrush_orm::Error) -> u16 {
    e.status_code()
}

#[tokio::test]
async fn a_create_sees_the_parent_it_is_written_under() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let alice = repo.as_actor(Actor::user(ALICE));

    let under = alice.under::<PpOrder>(order.id).await.unwrap();
    let paid = under.create::<PpPayment>(&amount("10")).await.unwrap();
    assert_eq!(paid.pp_order_id, order.id);

    close_order(&repo, &order).await;
    let under = alice.under::<PpOrder>(order.id).await.unwrap();
    let refused = under.create::<PpPayment>(&amount("10")).await.unwrap_err();
    assert_eq!(status(&refused), 403);
    assert!(
        refused.to_string().contains("the order is closed"),
        "{refused}"
    );
    // Nothing was written: the refused row rolled back.
    assert_eq!(repo.count::<PpPayment>().await.unwrap(), 1);
}

#[tokio::test]
async fn create_with_and_the_system_actor() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    close_order(&repo, &order).await;
    let under = repo
        .as_actor(Actor::user(ALICE))
        .under::<PpOrder>(order.id)
        .await
        .unwrap();
    let refused = under
        .create_with::<PpPayment>(Changeset::new().put(PpPayment::AMOUNT, 1_i64))
        .await
        .unwrap_err();
    assert_eq!(status(&refused), 403);
    // `System` skips policies, as everywhere.
    let kept = add_trusted(&repo, &order).await;
    assert_eq!(kept.pp_order_id, order.id);
}

#[tokio::test]
async fn a_hidden_parent_stays_a_404() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let err = match repo
        .as_actor(Actor::user(BOB))
        .under::<PpOrder>(order.id)
        .await
    {
        Ok(_) => panic!("bob reached alice's order"),
        Err(e) => e,
    };
    assert_eq!(status(&err), 404);
}

#[tokio::test]
async fn update_destroy_and_actions_see_the_parent() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let open_one = add_trusted(&repo, &order).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let under = alice.under::<PpOrder>(order.id).await.unwrap();

    // Open: every operation passes.
    under
        .update_with::<PpPayment>(open_one.id, Changeset::new().put(PpPayment::AMOUNT, 4_i64))
        .await
        .unwrap();
    assert!(under.may(Action::Update, &open_one).await.unwrap());
    assert!(under.may(Action::Destroy, &open_one).await.unwrap());
    assert!(under.may(Action::Custom("void"), &open_one).await.unwrap());

    close_order(&repo, &order).await;
    let under = alice.under::<PpOrder>(order.id).await.unwrap();
    let row = under.fetch_or_404::<PpPayment>(open_one.id).await.unwrap();
    // The UX answers follow the rule.
    assert!(!under.may(Action::Update, &row).await.unwrap());
    assert!(!under.may(Action::Destroy, &row).await.unwrap());
    assert!(!under.may(Action::Custom("void"), &row).await.unwrap());
    // The writes refuse.
    let e = under
        .update_with::<PpPayment>(row.id, Changeset::new().put(PpPayment::AMOUNT, 9_i64))
        .await
        .unwrap_err();
    assert_eq!(status(&e), 403);
    let e = under.run(PpPayment::ACTION_VOID, row.id).await.unwrap_err();
    assert_eq!(status(&e), 403);
    let e = under.destroy::<PpPayment>(row.id).await.unwrap_err();
    assert_eq!(status(&e), 403);
    let e = under
        .query::<PpPayment>()
        .unwrap()
        .update_all(Changeset::new().put(PpPayment::AMOUNT, 1_i64))
        .await
        .unwrap_err();
    assert_eq!(status(&e), 403, "a bulk write cannot run a per-record rule");
    let kept = repo.fetch_or_404::<PpPayment>(row.id).await.unwrap();
    assert_eq!((kept.amount, kept.voided), (4, false));
}

#[tokio::test]
async fn run_many_under_a_parent_is_all_or_nothing() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let a = add_trusted(&repo, &order).await;
    let b = add_trusted(&repo, &order).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let under = alice.under::<PpOrder>(order.id).await.unwrap();
    let done = under
        .run_many(PpPayment::ACTION_VOID, &[a.id])
        .await
        .unwrap();
    assert!(done[0].voided);

    close_order(&repo, &order).await;
    let under = alice.under::<PpOrder>(order.id).await.unwrap();
    let e = under
        .run_many(PpPayment::ACTION_VOID, &[b.id])
        .await
        .unwrap_err();
    assert_eq!(status(&e), 403);
    assert!(!repo.fetch_or_404::<PpPayment>(b.id).await.unwrap().voided);
}

#[tokio::test]
async fn a_scoped_transaction_in_an_action_sees_the_parent() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    alice
        .run(PpOrder::ACTION_ADD_PAYMENT, order.id)
        .await
        .unwrap();
    assert_eq!(repo.count::<PpPayment>().await.unwrap(), 1);

    close_order(&repo, &order).await;
    let e = alice
        .run(PpOrder::ACTION_ADD_PAYMENT, order.id)
        .await
        .unwrap_err();
    assert_eq!(status(&e), 403);
    assert_eq!(repo.count::<PpPayment>().await.unwrap(), 1);
}

#[tokio::test]
async fn a_rule_reads_the_parent_as_the_transaction_left_it() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let e = repo
        .as_actor(Actor::user(ALICE))
        .run(PpOrder::ACTION_CLOSE_THEN_PAY, order.id)
        .await
        .unwrap_err();
    assert_eq!(status(&e), 403, "{e}");
    // The whole action rolled back.
    assert_eq!(
        repo.fetch_or_404::<PpOrder>(order.id).await.unwrap().status,
        "open"
    );
    assert_eq!(repo.count::<PpPayment>().await.unwrap(), 0);
}

#[tokio::test]
async fn a_collection_action_of_the_child_meets_the_create_rule() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo, ALICE).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let tip = alice
        .under::<PpOrder>(order.id)
        .await
        .unwrap()
        .run_collection(PpPayment::ACTION_TIP)
        .await
        .unwrap();
    assert_eq!(tip.pp_order_id, order.id);

    close_order(&repo, &order).await;
    let e = alice
        .under::<PpOrder>(order.id)
        .await
        .unwrap()
        .run_collection(PpPayment::ACTION_TIP)
        .await
        .unwrap_err();
    assert_eq!(status(&e), 403, "{e}");
    assert_eq!(repo.count::<PpPayment>().await.unwrap(), 1);
}

/// The rule asks for the parent the column names.
#[tokio::test]
async fn the_parent_row_is_the_one_the_child_names() {
    let repo = repo_on("sqlite::memory:").await;
    let closed = new_order(&repo, ALICE).await;
    let open = new_order(&repo, ALICE).await;
    close_order(&repo, &closed).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    assert!(
        alice
            .under::<PpOrder>(open.id)
            .await
            .unwrap()
            .create::<PpPayment>(&amount("1"))
            .await
            .is_ok()
    );
    assert!(
        alice
            .under::<PpOrder>(closed.id)
            .await
            .unwrap()
            .create::<PpPayment>(&amount("1"))
            .await
            .is_err()
    );
}

// ---- the race ----------------------------------------------------------------------------

fn iterations() -> usize {
    std::env::var("POLICY_RACE_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
}

/// "Close the order" races "add a payment". The close counts the payments and stores the count
/// in the order. A payment that lands after the close, judged against the stale open order,
/// makes the stored count differ from the rows. Returns how many iterations broke that.
/// How the racing payment is written.
#[derive(Clone, Copy)]
enum AddVia {
    /// `ActorRepo::under(..).create`.
    Create,
    /// A collection action of the payment (the create path of the engine).
    Collection,
    /// `ctx.tx().under(..).create_with` in an action of another resource.
    Till,
}

async fn race(repo: Repo, n: usize, via_action: bool, via: AddVia) -> usize {
    let mut broken = 0;
    let mut created_total = 0;
    for round in 0..n {
        let order = new_order(&repo, ALICE).await;
        let till = repo
            .create_with::<PpTill>(
                Changeset::new()
                    .put(PpTill::ORDER_ID, order.id)
                    .put(PpTill::OWNER_ID, ALICE),
            )
            .await
            .unwrap();
        let gate = Arc::new(Barrier::new(2));
        // Land before, inside and after the close's slow window.
        let lag = [-10_i64, -4, 0, 4, 12, 30][round % 6];
        let close_lag = if lag < 0 { lag.unsigned_abs() } else { 0 };
        let close = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                // A negative lag starts the close later than the payment.
                tokio::time::sleep(Duration::from_millis(close_lag)).await;
                if via_action {
                    // The action locks the order row `FOR UPDATE` first.
                    repo.as_actor(Actor::user(ALICE))
                        .run(PpOrder::ACTION_CLOSE, order.id)
                        .await
                        .map(|_| ())
                } else {
                    // A plain write takes no such lock: only the payment's own lock on the
                    // order keeps the two apart.
                    repo.transaction(async |tx| {
                        tx.update_with::<PpOrder>(
                            order.id,
                            Changeset::new().put(PpOrder::STATUS, "closed".to_string()),
                        )
                        .await?;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let held = tx
                            .count_where::<PpPayment>(PpPayment::PP_ORDER_ID.eq(order.id))
                            .await?;
                        tx.update_with::<PpOrder>(
                            order.id,
                            Changeset::new()
                                .put(PpOrder::PAYMENTS_AT_CLOSE, i64::try_from(held).unwrap()),
                        )
                        .await?;
                        Ok(())
                    })
                    .await
                }
            })
        };
        let add = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(lag.max(0).unsigned_abs())).await;
                let alice = repo.as_actor(Actor::user(ALICE));
                match via {
                    AddVia::Create => alice
                        .under::<PpOrder>(order.id)
                        .await?
                        .create::<PpPayment>(&amount("5"))
                        .await
                        .map(|_| ()),
                    AddVia::Collection => alice
                        .under::<PpOrder>(order.id)
                        .await?
                        .run_collection(PpPayment::ACTION_TIP)
                        .await
                        .map(|_| ()),
                    AddVia::Till => alice.run(PpTill::ACTION_RING, till.id).await.map(|_| ()),
                }
            })
        };
        close.await.unwrap().unwrap();
        let added = add.await.unwrap();
        if let Err(e) = &added {
            assert_eq!(e.status_code(), 403, "a refused payment is a 403: {e}");
        } else {
            created_total += 1;
        }
        let end = repo.fetch_or_404::<PpOrder>(order.id).await.unwrap();
        let rows = repo
            .query::<PpPayment>()
            .filter(PpPayment::PP_ORDER_ID.eq(order.id))
            .count()
            .await
            .unwrap();
        assert_eq!(end.status, "closed");
        if i64::try_from(rows).unwrap() != end.payments_at_close {
            broken += 1;
        }
    }
    eprintln!("{created_total}/{n} payments landed before the close");
    broken
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payment_never_lands_after_the_close_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-parent-policy-race");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = repo_on(&url).await;
    let n = iterations();
    let mut broken = 0;
    for (via_action, via) in [
        (true, AddVia::Create),
        (false, AddVia::Create),
        (false, AddVia::Collection),
        (false, AddVia::Till),
    ] {
        broken += race(repo.clone(), n, via_action, via).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(broken, 0, "{broken}/{n} payments landed after the close");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payment_never_lands_after_the_close_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres parent-policy race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let n = iterations();
    let mut broken = 0;
    for (via_action, via) in [
        (true, AddVia::Create),
        (false, AddVia::Create),
        (false, AddVia::Collection),
        (false, AddVia::Till),
    ] {
        broken += race(repo.clone(), n, via_action, via).await;
    }
    assert_eq!(broken, 0, "{broken}/{n} payments landed after the close");
}

/// Two creates and a close, all at once: the locks are taken parent first, so no pair of
/// writes waits for the other. PostgreSQL reports a deadlock as `503`.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_and_a_member_write_do_not_deadlock_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres parent-policy deadlock test: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    for _ in 0..iterations() {
        let order = new_order(&repo, ALICE).await;
        let first = add_trusted(&repo, &order).await;
        let gate = Arc::new(Barrier::new(4));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let (repo, gate) = (repo.clone(), gate.clone());
            tasks.push(tokio::spawn(async move {
                gate.wait().await;
                repo.as_actor(Actor::user(ALICE))
                    .under::<PpOrder>(order.id)
                    .await?
                    .create::<PpPayment>(&amount("5"))
                    .await
                    .map(|_| ())
            }));
        }
        // A member write of a child, and an action on the parent that writes the children.
        let (repo_a, gate_a) = (repo.clone(), gate.clone());
        tasks.push(tokio::spawn(async move {
            gate_a.wait().await;
            repo_a
                .as_actor(Actor::user(ALICE))
                .under::<PpOrder>(order.id)
                .await?
                .run(PpPayment::ACTION_VOID, first.id)
                .await
                .map(|_| ())
        }));
        let (repo_b, gate_b) = (repo.clone(), gate.clone());
        tasks.push(tokio::spawn(async move {
            gate_b.wait().await;
            repo_b
                .as_actor(Actor::user(ALICE))
                .run(PpOrder::ACTION_VOID_PAYMENTS, order.id)
                .await
                .map(|_| ())
        }));
        for t in tasks {
            if let Err(e) = t.await.unwrap() {
                assert_ne!(e.status_code(), 503, "a deadlock: {e}");
            }
        }
    }
}

/// "Close the order" races "void a payment" (a write of a child that exists). The close counts
/// the voided payments and stores the count. A void that was judged against the order before the
/// close and lands after it makes the count differ. Only the lock of the parent before the lock
/// of the child (`lock_parent_first`) keeps them apart. Returns how many iterations broke that.
async fn member_race(repo: Repo, n: usize) -> usize {
    let mut broken = 0;
    for round in 0..n {
        let order = new_order(&repo, ALICE).await;
        let payment = add_trusted(&repo, &order).await;
        let gate = Arc::new(Barrier::new(2));
        let lag = [0_u64, 2, 5, 10][round % 4];
        let close = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                repo.transaction(async |tx| {
                    tx.update_with::<PpOrder>(
                        order.id,
                        Changeset::new().put(PpOrder::STATUS, "closed".to_string()),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let voided = tx
                        .count_where::<PpPayment>(
                            PpPayment::PP_ORDER_ID
                                .eq(order.id)
                                .and(PpPayment::VOIDED.eq(true)),
                        )
                        .await?;
                    tx.update_with::<PpOrder>(
                        order.id,
                        Changeset::new()
                            .put(PpOrder::PAYMENTS_AT_CLOSE, i64::try_from(voided).unwrap()),
                    )
                    .await?;
                    Ok(())
                })
                .await
            })
        };
        let void = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(lag)).await;
                repo.as_actor(Actor::user(ALICE))
                    .under::<PpOrder>(order.id)
                    .await?
                    .run(PpPayment::ACTION_VOID_SLOWLY, payment.id)
                    .await
            })
        };
        close.await.unwrap().unwrap();
        if let Err(e) = void.await.unwrap() {
            assert_eq!(e.status_code(), 403, "a refused void is a 403: {e}");
        }
        let end = repo.fetch_or_404::<PpOrder>(order.id).await.unwrap();
        let voided = repo
            .fetch_or_404::<PpPayment>(payment.id)
            .await
            .unwrap()
            .voided;
        if i64::from(voided) != end.payments_at_close {
            broken += 1;
        }
    }
    broken
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_void_never_lands_after_the_close_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-parent-policy-member-race");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = repo_on(&url).await;
    let n = iterations();
    let broken = member_race(repo, n).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(broken, 0, "{broken}/{n} voids landed after the close");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_void_never_lands_after_the_close_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres parent-policy member race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let n = iterations();
    let broken = member_race(repo, n).await;
    assert_eq!(broken, 0, "{broken}/{n} voids landed after the close");
}
