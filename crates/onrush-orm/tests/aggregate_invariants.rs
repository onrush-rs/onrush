//! `#[invariant(aggregate, ..)]`: a rule over sibling rows that binds every writer (ADR 0060).
//!
//! "The order total equals the sum of its lines", "a payment never exceeds the order total" and
//! "at most three open orders per cashier" need rows that the writer does not hold. The engine
//! judges them once for each touched subject, before the commit, and locks the subject (or the
//! scope) before the write. The races run on a file SQLite database; the PostgreSQL variants
//! need `--features postgres` and `TEST_DATABASE_URL` (SQLite serializes every writer, so only
//! PostgreSQL proves the lock).

use std::sync::Arc;

use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Actor, Changeset, Error, Repo, Resource, Result, actions, toasty};
use onrush_orm::{InvariantCtx, TxRepo};
use tokio::sync::Barrier;

const CASHIER: i64 = 7;
const OTHER: i64 = 8;

/// An order: a total, lines that make it up, payments that cover it.
#[derive(Clone, toasty::Model, Resource)]
pub struct AgOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(readonly)]
    pub status: String,
    #[rush(readonly)]
    pub total: i64,
    #[rush(actor)]
    pub cashier_id: i64,
    #[has_many]
    pub lines: onrush_orm::HasMany<AgLine>,
    #[has_many]
    pub payments: onrush_orm::HasMany<AgPayment>,
}

#[actions]
impl AgOrder {
    /// Add a line of 5 and the 5 to the total.
    #[action]
    async fn add_five(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.tx()
            .await
            .under::<AgOrder>(self.id)
            .await?
            .create_with(line(self.id, 5))
            .await?;
        Ok(Changeset::new().put(AgOrder::TOTAL, self.total + 5))
    }

    /// The total is what the lines add up to.
    #[invariant(aggregate, touched_by(AgLine))]
    async fn total_is_the_lines(order: &AgOrder, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let lines = ctx
            .query::<AgLine>()
            .filter(AgLine::AG_ORDER_ID.eq(order.id))
            .sum(AgLine::AMOUNT)
            .await?
            .unwrap_or(0);
        if lines == order.total {
            Ok(())
        } else {
            Err(Error::invalid("The total is not the sum of the lines."))
        }
    }

    /// Payments never exceed the total.
    #[invariant(aggregate, touched_by(AgPayment, AgLine))]
    async fn never_overpaid(order: &AgOrder, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        let paid = ctx
            .query::<AgPayment>()
            .filter(AgPayment::AG_ORDER_ID.eq(order.id))
            .sum(AgPayment::AMOUNT)
            .await?
            .unwrap_or(0);
        if paid <= order.total {
            Ok(())
        } else {
            Err(Error::invalid("The payments exceed the total."))
        }
    }

    /// A cashier has at most three open orders.
    #[invariant(aggregate, scope = cashier_id)]
    async fn three_open_at_most(order: &AgOrder, ctx: &mut InvariantCtx<'_>) -> Result<()> {
        // A slow rule widens the window of a race: every writer is past its insert when the
        // first one counts.
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        let open = ctx
            .query::<AgOrder>()
            .filter(AgOrder::CASHIER_ID.eq(order.cashier_id))
            .filter(AgOrder::STATUS.eq("open".to_string()))
            .count()
            .await?;
        if open <= 3 {
            Ok(())
        } else {
            Err(Error::invalid("A cashier has at most three open orders."))
        }
    }
}

/// A line of an order.
#[derive(Clone, toasty::Model, Resource)]
pub struct AgLine {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub amount: i64,
    #[rush(parent)]
    #[index]
    pub ag_order_id: Uuid,
    #[belongs_to(key = ag_order_id, references = id)]
    pub ag_order: onrush_orm::BelongsTo<AgOrder>,
}

#[actions]
impl AgLine {
    /// A plain invariant of the child: a refusal of it must leave no touch behind.
    #[invariant(create)]
    fn never_negative(line: &AgLine) -> Result<()> {
        if line.amount < 0 {
            return Err(Error::invalid(NEGATIVE));
        }
        Ok(())
    }

    /// A line of 13 is never taken away.
    #[invariant(destroy)]
    fn thirteen_stays(line: &AgLine) -> Result<()> {
        if line.amount == 13 {
            return Err(Error::invalid(LOCKED));
        }
        Ok(())
    }
}

/// A payment on an order.
#[derive(Clone, toasty::Model, Resource)]
pub struct AgPayment {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub amount: i64,
    #[rush(parent)]
    #[index]
    pub ag_order_id: Uuid,
    #[belongs_to(key = ag_order_id, references = id)]
    pub ag_order: onrush_orm::BelongsTo<AgOrder>,
}

async fn repo_on(url: &str) -> Repo {
    let repo = Repo::builder()
        .register::<AgOrder>()
        .register::<AgLine>()
        .register::<AgPayment>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn order_of(cashier: i64, total: i64) -> Changeset<AgOrder> {
    Changeset::new()
        .put(AgOrder::STATUS, "open".to_string())
        .put(AgOrder::TOTAL, total)
        .put(AgOrder::CASHIER_ID, cashier)
}

fn line(order: Uuid, amount: i64) -> Changeset<AgLine> {
    Changeset::new()
        .put(AgLine::AMOUNT, amount)
        .put(AgLine::AG_ORDER_ID, order)
}

fn pay(order: Uuid, amount: i64) -> Changeset<AgPayment> {
    Changeset::new()
        .put(AgPayment::AMOUNT, amount)
        .put(AgPayment::AG_ORDER_ID, order)
}

fn assert_refused(e: &Error, text: &str) {
    assert_eq!(e.status_code(), 422, "an invariant refuses with 422: {e}");
    let Error::Validation(errors) = e else {
        panic!("not a validation error: {e}");
    };
    assert_eq!(errors.get("_base"), Some(&[text.to_string()][..]));
}

const NOT_LINES: &str = "The total is not the sum of the lines.";
const OVERPAID: &str = "The payments exceed the total.";
const THREE: &str = "A cashier has at most three open orders.";
const NEGATIVE: &str = "A line is never negative.";
const LOCKED: &str = "This line is locked.";

/// An order whose total is the one line of 10.
async fn priced_order(repo: &Repo, cashier: i64) -> AgOrder {
    repo.transaction(async |tx| {
        let order = tx.create_with(order_of(cashier, 10)).await;
        // The create alone breaks the rule (total 10, no lines): the line makes it whole.
        let order = order?;
        tx.create_with(line(order.id, 10)).await?;
        Ok(order)
    })
    .await
    .unwrap()
}

async fn count<R: Resource>(repo: &Repo) -> u64 {
    repo.count::<R>().await.unwrap()
}

#[tokio::test]
async fn a_line_alone_breaks_the_total_for_the_trusted_repo() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    // A plain `Repo` verb opens its own transaction and is judged at its end.
    let e = repo.create_with(line(order.id, 5)).await.unwrap_err();
    assert_refused(&e, NOT_LINES);
    assert_eq!(
        count::<AgLine>(&repo).await,
        1,
        "the refused line is rolled back"
    );
}

#[tokio::test]
async fn the_total_and_the_line_change_together() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    // One transaction, two writes: the rule judges the end state, not each write.
    repo.transaction(async |tx| {
        tx.create_with(line(order.id, 5)).await?;
        tx.update_with::<AgOrder>(order.id, Changeset::new().put(AgOrder::TOTAL, 15_i64))
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count::<AgLine>(&repo).await, 2);
}

#[tokio::test]
async fn a_total_alone_and_a_removed_line_break_the_rule_too() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    let e = repo
        .update_with::<AgOrder>(order.id, Changeset::new().put(AgOrder::TOTAL, 99_i64))
        .await
        .unwrap_err();
    assert_refused(&e, NOT_LINES);
    let stored = repo.query::<AgLine>().first().await.unwrap().unwrap();
    let e = repo.destroy::<AgLine>(stored.id).await.unwrap_err();
    assert_refused(&e, NOT_LINES);
    assert_eq!(count::<AgLine>(&repo).await, 1);
}

#[tokio::test]
async fn system_and_the_actor_meet_the_rule() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    let e = repo
        .as_actor(Actor::System)
        .under::<AgOrder>(order.id)
        .await
        .unwrap()
        .create_with(line(order.id, 5))
        .await
        .unwrap_err();
    assert_refused(&e, NOT_LINES);
    let e = repo
        .as_actor(Actor::user(CASHIER))
        .under::<AgOrder>(order.id)
        .await
        .unwrap()
        .create_with(line(order.id, 5))
        .await
        .unwrap_err();
    assert_refused(&e, NOT_LINES);
}

#[tokio::test]
async fn a_payment_never_exceeds_the_total() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    repo.create_with(pay(order.id, 6)).await.unwrap();
    let e = repo.create_with(pay(order.id, 5)).await.unwrap_err();
    assert_refused(&e, OVERPAID);
    repo.create_with(pay(order.id, 4)).await.unwrap();
    // The same rule through a transaction, through System, and when a line is taken away.
    let e = repo
        .transaction(async |tx: &mut TxRepo<'_>| tx.create_with(pay(order.id, 1)).await)
        .await
        .unwrap_err();
    assert_refused(&e, OVERPAID);
    let e = repo
        .as_actor(Actor::System)
        .under::<AgOrder>(order.id)
        .await
        .unwrap()
        .create_with(pay(order.id, 1))
        .await
        .unwrap_err();
    assert_refused(&e, OVERPAID);
    assert_eq!(count::<AgPayment>(&repo).await, 2);
}

#[tokio::test]
async fn at_most_three_open_orders_for_a_cashier() {
    let repo = repo_on("sqlite::memory:").await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(repo.create_with(order_of(CASHIER, 0)).await.unwrap().id);
    }
    let e = repo.create_with(order_of(CASHIER, 0)).await.unwrap_err();
    assert_refused(&e, THREE);
    let e = repo
        .as_actor(Actor::user(CASHIER))
        .create_with(order_of(CASHIER, 0))
        .await
        .unwrap_err();
    assert_refused(&e, THREE);
    // Another cashier has a count of its own.
    repo.create_with(order_of(OTHER, 0)).await.unwrap();
    // Closing one frees a place. The update is judged too: it keeps the count at three.
    repo.update_with::<AgOrder>(
        ids[0],
        Changeset::new().put(AgOrder::STATUS, "paid".to_string()),
    )
    .await
    .unwrap();
    repo.create_with(order_of(CASHIER, 0)).await.unwrap();
    // Opening a closed order again counts it.
    let e = repo
        .update_with::<AgOrder>(
            ids[0],
            Changeset::new().put(AgOrder::STATUS, "open".to_string()),
        )
        .await
        .unwrap_err();
    assert_refused(&e, THREE);
}

#[tokio::test]
async fn without_invariants_repairs_what_a_rule_forbids() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    repo.without_invariants(async |tx| {
        tx.create_with(line(order.id, 5)).await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count::<AgLine>(&repo).await, 2);
    // A rule judges a subject when a write touches it. The payment does not touch the rule of
    // the lines, but the next line does, and it says so.
    repo.create_with(pay(order.id, 1)).await.unwrap();
    let e = repo.create_with(line(order.id, 1)).await.unwrap_err();
    assert_refused(&e, NOT_LINES);
}

#[tokio::test]
async fn a_bulk_write_over_an_aggregate_rule_is_refused() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    let e = repo
        .query::<AgLine>()
        .filter(AgLine::AG_ORDER_ID.eq(order.id))
        .destroy_all()
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    assert!(e.to_string().contains("without_invariants"), "{e}");
    let e = repo
        .query::<AgOrder>()
        .update_all(Changeset::new().put(AgOrder::TOTAL, 1_i64))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    // `destroy_all` of the subject has no rule to judge: the order is gone.
    repo.without_invariants(async |tx| tx.query::<AgLine>().destroy_all().await.map(|_| ()))
        .await
        .unwrap();
    assert_eq!(count::<AgLine>(&repo).await, 0);
}

#[tokio::test]
async fn a_rolled_back_savepoint_touches_nothing() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    // A repair leaves the order broken on purpose: lines 15, total 10.
    repo.without_invariants(async |tx| tx.create_with(line(order.id, 5)).await.map(|_| ()))
        .await
        .unwrap();
    // A savepoint that touches the order and rolls back leaves no touch behind, so the outer
    // transaction commits (it judges nothing). A touch that leaked would refuse it.
    repo.transaction(async |tx| {
        let inner: Result<()> = tx
            .transaction(async |sp| {
                sp.create_with(line(order.id, 1)).await?;
                Err(Error::invalid("changed my mind"))
            })
            .await;
        assert!(inner.is_err());
        Ok(())
    })
    .await
    .unwrap();
    // A savepoint that releases hands its touch to the outer transaction, which judges it.
    let e = repo
        .transaction(async |tx| {
            tx.transaction(async |sp| sp.create_with(line(order.id, 1)).await.map(|_| ()))
                .await
        })
        .await
        .unwrap_err();
    assert_refused(&e, NOT_LINES);
    assert_eq!(count::<AgLine>(&repo).await, 2);
}

#[tokio::test]
async fn a_refused_write_leaves_no_touch_behind() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    // A repair leaves the order broken on purpose: lines 10 + 13, total 10.
    let locked = repo
        .without_invariants(async |tx| tx.create_with(line(order.id, 13)).await)
        .await
        .unwrap();
    // A write that a plain invariant refuses changes nothing. The caller catches the error and
    // commits: the order was not touched, so the aggregate rule does not judge it.
    repo.transaction(async |tx| {
        let e = tx.create_with(line(order.id, -1)).await.unwrap_err();
        assert_refused(&e, NEGATIVE);
        let e = tx.destroy::<AgLine>(locked.id).await.unwrap_err();
        assert_refused(&e, LOCKED);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count::<AgLine>(&repo).await, 2);
}

#[tokio::test]
async fn a_typed_action_writes_the_line_then_the_total() {
    let repo = repo_on("sqlite::memory:").await;
    let order = priced_order(&repo, CASHIER).await;
    // The action creates the line first and the engine then writes the total: the state in the
    // middle breaks the rule, the end state keeps it.
    let order = repo
        .as_actor(Actor::user(CASHIER))
        .run(AgOrder::ACTION_ADD_FIVE, order.id)
        .await
        .unwrap();
    assert_eq!(order.total, 15);
    assert_eq!(count::<AgLine>(&repo).await, 2);
}

/// `n` payments of `each` race for a total of 10. At most `10 / each` may stay.
async fn pay_race(repo: Repo, each: i64, n: usize, rounds: usize) -> (usize, usize) {
    let (mut broken, mut wrong_count) = (0, 0);
    for _ in 0..rounds {
        let order = priced_order(&repo, fresh_cashier()).await;
        let gate = Arc::new(Barrier::new(n));
        let tasks: Vec<_> = (0..n)
            .map(|_| {
                let (repo, gate) = (repo.clone(), gate.clone());
                tokio::spawn(async move {
                    gate.wait().await;
                    repo.create_with(pay(order.id, each)).await.map(|_| ())
                })
            })
            .collect();
        let mut won = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(()) => won += 1,
                Err(e) => assert_eq!(e.status_code(), 422, "a loser is refused: {e}"),
            }
        }
        let paid = repo
            .query::<AgPayment>()
            .filter(AgPayment::AG_ORDER_ID.eq(order.id))
            .sum(AgPayment::AMOUNT)
            .await
            .unwrap()
            .unwrap_or(0);
        if paid > 10 {
            broken += 1;
        }
        if won != usize::try_from(10 / each).unwrap() {
            wrong_count += 1;
        }
    }
    (broken, wrong_count)
}

/// `n` creates of an open order for one cashier race. Exactly three may stay.
async fn open_race(repo: Repo, n: usize, rounds: usize) -> usize {
    let mut broken = 0;
    for _ in 0..rounds {
        let cashier = fresh_cashier();
        let gate = Arc::new(Barrier::new(n));
        let tasks: Vec<_> = (0..n)
            .map(|_| {
                let (repo, gate) = (repo.clone(), gate.clone());
                tokio::spawn(async move {
                    gate.wait().await;
                    repo.create_with(order_of(cashier, 0)).await.map(|_| ())
                })
            })
            .collect();
        for task in tasks {
            if let Err(e) = task.await.unwrap() {
                assert_eq!(e.status_code(), 422, "a loser is refused: {e}");
            }
        }
        let open = repo
            .query::<AgOrder>()
            .filter(AgOrder::CASHIER_ID.eq(cashier))
            .count()
            .await
            .unwrap();
        if open != 3 {
            broken += 1;
        }
    }
    broken
}

/// Typed actions on an order (the row lock, then the scope lock of the update) race with plain
/// updates of it. Every writer takes the locks in one order, so none deadlocks.
async fn mixed_race(repo: Repo, rounds: usize) -> usize {
    let mut failed = 0;
    for _ in 0..rounds {
        let cashier = fresh_cashier();
        let order = priced_order(&repo, cashier).await;
        let gate = Arc::new(Barrier::new(4));
        let tasks: Vec<_> = (0..4)
            .map(|i| {
                let (repo, gate) = (repo.clone(), gate.clone());
                tokio::spawn(async move {
                    gate.wait().await;
                    if i % 2 == 0 {
                        repo.as_actor(Actor::user(cashier))
                            .run(AgOrder::ACTION_ADD_FIVE, order.id)
                            .await
                            .map(|_| ())
                    } else {
                        repo.update_with::<AgOrder>(
                            order.id,
                            Changeset::new().put(AgOrder::STATUS, "open".to_string()),
                        )
                        .await
                        .map(|_| ())
                    }
                })
            })
            .collect();
        for task in tasks {
            if let Err(e) = task.await.unwrap() {
                eprintln!("mixed race: {e}");
                failed += 1;
            }
        }
    }
    failed
}

/// A cashier id no earlier run of a shared database used.
fn fresh_cashier() -> i64 {
    i64::try_from(Uuid::new_v4().as_u128() % 1_000_000_000_000).unwrap() + 1000
}

fn rounds() -> usize {
    std::env::var("INVARIANT_RACE_ITERATIONS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(25)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_payments_never_overpay_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-aggregate-race");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = repo_on(&url).await;
    let (broken, wrong) = pay_race(repo.clone(), 4, 5, rounds()).await;
    let open = open_race(repo, 6, rounds()).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!((broken, wrong, open), (0, 0, 0));
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_payments_never_overpay_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres aggregate race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let (broken, wrong) = pay_race(repo, 4, 5, rounds()).await;
    assert_eq!((broken, wrong), (0, 0), "payments overran the total");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_open_orders_stop_at_three_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres scope race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let broken = open_race(repo, 6, rounds()).await;
    assert_eq!(
        broken, 0,
        "a cashier ended with another number than three open orders"
    );
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actions_and_updates_of_a_scoped_order_never_deadlock_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres lock-order race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let failed = mixed_race(repo, rounds()).await;
    assert_eq!(failed, 0, "a writer failed (a deadlock is a 503)");
}
