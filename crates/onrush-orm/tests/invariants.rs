//! `#[invariant]`: a data rule that binds every writer, `System` and the trusted `Repo`
//! included (ADR 0053).
//!
//! "No payment on a closed order" is not a permission. A job, a webhook and a seed must meet it
//! as much as a user does. The race at the end runs on a file SQLite database; the PostgreSQL
//! variant needs `--features postgres` and `TEST_DATABASE_URL` (SQLite serializes every
//! writer, so only PostgreSQL proves the lock).

use std::sync::Arc;
use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Actor, Changeset, Error, Filter, Repo, Resource, Result, actions, toasty,
};
use tokio::sync::Barrier;

const ALICE: i64 = 1;

/// An order: open until it is closed.
#[derive(Clone, toasty::Model, Resource)]
pub struct IvOrder {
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
    pub payments: onrush_orm::HasMany<IvPayment>,
}

#[actions]
impl IvOrder {
    /// Close the order.
    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(IvOrder::STATUS, "closed".to_string()))
    }
}

/// A payment on an order. It never changes on a closed order, whoever writes it.
#[derive(Clone, toasty::Model, Resource)]
pub struct IvPayment {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub amount: i64,
    #[rush(readonly)]
    pub voided: bool,
    #[rush(parent)]
    #[index]
    pub iv_order_id: Uuid,
    #[belongs_to(key = iv_order_id, references = id)]
    pub iv_order: onrush_orm::BelongsTo<IvOrder>,
}

#[actions]
impl IvPayment {
    /// Void a payment.
    #[action]
    fn void(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(IvPayment::VOIDED, true))
    }

    #[policy(read)]
    fn everyone(_actor: &Actor) -> Filter<IvPayment> {
        Filter::always()
    }

    #[policy(create)]
    fn may_add(_actor: &Actor, _payment: &IvPayment) -> Access {
        Access::allow()
    }

    #[policy(update)]
    fn may_edit(_actor: &Actor, _payment: &IvPayment) -> Access {
        Access::allow()
    }

    #[policy(destroy)]
    fn may_remove(_actor: &Actor, _payment: &IvPayment) -> Access {
        Access::allow()
    }

    /// The order must be open.
    #[invariant(create, update, destroy)]
    fn order_is_open(_payment: &IvPayment, order: &IvOrder) -> Result<()> {
        if order.status == "open" {
            Ok(())
        } else {
            Err(Error::invalid("The order is closed."))
        }
    }

    /// A payment is money in: more than nothing.
    #[invariant(create, update)]
    fn positive(payment: &IvPayment) -> Result<()> {
        if payment.amount > 0 {
            Ok(())
        } else {
            Err(Error::invalid("The amount must be positive."))
        }
    }
}

/// A row with no parent: a rule of the row alone.
#[derive(Clone, toasty::Model, Resource)]
pub struct IvNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub body: String,
}

#[actions]
impl IvNote {
    #[invariant(create, update)]
    fn no_shouting(note: &IvNote) -> Result<()> {
        if note.body.chars().any(char::is_lowercase) || note.body.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid("No shouting."))
        }
    }
}

/// An owner resource with no `#[policy]`: the actor verbs may take a path with no transaction.
#[derive(Clone, toasty::Model, Resource)]
pub struct IvTask {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl IvTask {
    #[invariant(create, update, destroy)]
    fn not_bad(task: &IvTask) -> Result<()> {
        if task.title == "bad" {
            Err(Error::invalid("A bad task."))
        } else {
            Ok(())
        }
    }
}

/// An owner resource whose create policy refuses one title: the policy of an actor in a
/// transaction of the app.
#[derive(Clone, toasty::Model, Resource)]
pub struct IvMemo {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl IvMemo {
    #[policy(create)]
    fn not_secret(_actor: &Actor, memo: &IvMemo) -> Access {
        Access::require(memo.title != "secret", "No secret memos.")
    }
}

async fn repo_on(url: &str) -> Repo {
    let repo = Repo::builder()
        .register::<IvMemo>()
        .register::<IvOrder>()
        .register::<IvPayment>()
        .register::<IvNote>()
        .register::<IvTask>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn new_order(repo: &Repo) -> IvOrder {
    repo.create_with::<IvOrder>(
        Changeset::new()
            .put(IvOrder::STATUS, "open".to_string())
            .put(IvOrder::PAYMENTS_AT_CLOSE, 0_i64)
            .put(IvOrder::OWNER_ID, ALICE),
    )
    .await
    .unwrap()
}

async fn close_order(repo: &Repo, order: &IvOrder) {
    repo.update_with::<IvOrder>(
        order.id,
        Changeset::new().put(IvOrder::STATUS, "closed".to_string()),
    )
    .await
    .unwrap();
}

fn pay(order: &IvOrder, amount: i64) -> Changeset<IvPayment> {
    Changeset::new()
        .put(IvPayment::AMOUNT, amount)
        .put(IvPayment::IV_ORDER_ID, order.id)
}

fn assert_refused(e: &Error, text: &str) {
    assert_eq!(e.status_code(), 422, "an invariant refuses with 422: {e}");
    let Error::Validation(errors) = e else {
        panic!("not a validation error: {e}");
    };
    assert_eq!(errors.get("_base"), Some(&[text.to_string()][..]));
}

async fn payments(repo: &Repo, order: &IvOrder) -> u64 {
    repo.query::<IvPayment>()
        .filter(IvPayment::IV_ORDER_ID.eq(order.id))
        .count()
        .await
        .unwrap()
}

#[tokio::test]
async fn the_trusted_repo_meets_the_rule() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let paid = repo.create_with(pay(&order, 5)).await.unwrap();
    close_order(&repo, &order).await;

    // Create, update, destroy and purge: each refused while the order is closed.
    let e = repo.create_with(pay(&order, 5)).await.unwrap_err();
    assert_refused(&e, "The order is closed.");
    let e = repo
        .update_with::<IvPayment>(paid.id, Changeset::new().put(IvPayment::AMOUNT, 9_i64))
        .await
        .unwrap_err();
    assert_refused(&e, "The order is closed.");
    assert_refused(
        &repo.destroy::<IvPayment>(paid.id).await.unwrap_err(),
        "The order is closed.",
    );
    assert_refused(
        &repo.purge::<IvPayment>(paid.id).await.unwrap_err(),
        "The order is closed.",
    );
    // The refused create left no row, the refused writes changed none.
    assert_eq!(payments(&repo, &order).await, 1);
    assert_eq!(
        repo.fetch_or_404::<IvPayment>(paid.id)
            .await
            .unwrap()
            .amount,
        5
    );
}

#[tokio::test]
async fn system_through_an_actor_repo_meets_the_rule() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let paid = repo.create_with(pay(&order, 5)).await.unwrap();
    close_order(&repo, &order).await;

    let system = repo.as_actor(Actor::System);
    let under = system.under::<IvOrder>(order.id).await.unwrap();
    let e = under
        .create_with(Changeset::new().put(IvPayment::AMOUNT, 5_i64))
        .await
        .unwrap_err();
    assert_refused(&e, "The order is closed.");
    // A typed action is an update of the row.
    let e = system
        .run(IvPayment::ACTION_VOID, paid.id)
        .await
        .unwrap_err();
    assert_refused(&e, "The order is closed.");
    assert!(
        !repo
            .fetch_or_404::<IvPayment>(paid.id)
            .await
            .unwrap()
            .voided
    );
}

#[tokio::test]
async fn an_actor_meets_the_rule_after_its_policy() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let under = alice.under::<IvOrder>(order.id).await.unwrap();
    under
        .create_with(Changeset::new().put(IvPayment::AMOUNT, 5_i64))
        .await
        .unwrap();
    close_order(&repo, &order).await;
    let e = under
        .create_with(Changeset::new().put(IvPayment::AMOUNT, 5_i64))
        .await
        .unwrap_err();
    assert_refused(&e, "The order is closed.");
    // `may` and `may_create` ask the permission only: the write decides the data rule.
    assert!(under.may_create::<IvPayment>());
}

#[tokio::test]
async fn a_transaction_meets_the_rule_and_rolls_back() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let paid = repo.create_with(pay(&order, 5)).await.unwrap();
    close_order(&repo, &order).await;

    let result = repo
        .transaction(async |tx| {
            tx.update_with::<IvPayment>(paid.id, Changeset::new().put(IvPayment::AMOUNT, 6_i64))
                .await
        })
        .await;
    assert_refused(&result.unwrap_err(), "The order is closed.");
    let result = repo
        .transaction(async |tx| tx.create_with(pay(&order, 5)).await)
        .await;
    assert_refused(&result.unwrap_err(), "The order is closed.");
    let result = repo
        .transaction(async |tx| tx.destroy::<IvPayment>(paid.id).await)
        .await;
    assert_refused(&result.unwrap_err(), "The order is closed.");
    assert_eq!(payments(&repo, &order).await, 1);
    assert_eq!(
        repo.fetch_or_404::<IvPayment>(paid.id)
            .await
            .unwrap()
            .amount,
        5
    );
}

/// A caller that catches the refusal and commits its transaction commits no broken row: the
/// judged write runs in a savepoint that the refusal rolls back.
#[tokio::test]
async fn a_caught_refusal_commits_no_broken_row() {
    caught_refusal(repo_on("sqlite::memory:").await).await;
}

/// The same on PostgreSQL, where a savepoint is a real subtransaction.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_caught_refusal_commits_no_broken_row_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres caught refusal: TEST_DATABASE_URL is not set");
        return;
    };
    caught_refusal(repo_on(&url).await).await;
}

async fn caught_refusal(repo: Repo) {
    let order = new_order(&repo).await;
    let paid = repo.create_with(pay(&order, 5)).await.unwrap();
    let note = repo
        .create_with(Changeset::<IvNote>::new().put(IvNote::BODY, "calm".to_string()))
        .await
        .unwrap();
    close_order(&repo, &order).await;

    repo.transaction(async |tx| {
        let e = tx.create_with(pay(&order, 5)).await.unwrap_err();
        assert_refused(&e, "The order is closed.");
        let e = tx
            .update_with::<IvPayment>(paid.id, Changeset::new().put(IvPayment::AMOUNT, 9_i64))
            .await
            .unwrap_err();
        assert_refused(&e, "The order is closed.");
        let e = tx
            .update_with::<IvNote>(
                note.id,
                Changeset::new().put(IvNote::BODY, "LOUD".to_string()),
            )
            .await
            .unwrap_err();
        assert_refused(&e, "No shouting.");
        let e = tx
            .create_with(Changeset::<IvNote>::new().put(IvNote::BODY, "LOUD".to_string()))
            .await
            .unwrap_err();
        assert_refused(&e, "No shouting.");
        // The scoped handle of an action body (`ctx.tx().under(..)`), as `System`.
        {
            let mut scoped = tx.as_actor(Actor::System);
            let mut under = scoped.under::<IvOrder>(order.id).await?;
            let e = under
                .create_with(Changeset::new().put(IvPayment::AMOUNT, 5_i64))
                .await
                .unwrap_err();
            assert_refused(&e, "The order is closed.");
        }
        // The transaction goes on after the refusals, and commits.
        tx.create_with(Changeset::<IvNote>::new().put(IvNote::BODY, "after".to_string()))
            .await?;
        Ok(())
    })
    .await
    .unwrap();

    assert_eq!(payments(&repo, &order).await, 1);
    assert_eq!(
        repo.fetch_or_404::<IvPayment>(paid.id)
            .await
            .unwrap()
            .amount,
        5
    );
    assert_eq!(
        repo.fetch_or_404::<IvNote>(note.id).await.unwrap().body,
        "calm"
    );
    let bodies: Vec<String> = repo
        .list::<IvNote>()
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert!(!bodies.iter().any(|b| b == "LOUD"), "{bodies:?}");
    assert!(bodies.iter().any(|b| b == "after"), "{bodies:?}");
}

/// The create policy of an actor in a transaction of the app: a caught refusal commits no row.
#[tokio::test]
async fn a_caught_create_policy_refusal_commits_no_row() {
    let repo = repo_on("sqlite::memory:").await;
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(Actor::user(ALICE));
        let e = scoped
            .create_with(Changeset::<IvMemo>::new().put(IvMemo::TITLE, "secret".to_string()))
            .await
            .unwrap_err();
        assert_eq!(e.status_code(), 403, "{e}");
        scoped
            .create_with(Changeset::<IvMemo>::new().put(IvMemo::TITLE, "plain".to_string()))
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    let titles: Vec<String> = repo
        .list::<IvMemo>()
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.title)
        .collect();
    assert_eq!(titles, vec!["plain".to_string()]);
}

#[tokio::test]
async fn the_rule_judges_the_row_as_the_write_leaves_it() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let e = repo.create_with(pay(&order, 0)).await.unwrap_err();
    assert_refused(&e, "The amount must be positive.");
    let paid = repo.create_with(pay(&order, 5)).await.unwrap();
    // The update leaves a row that breaks the rule.
    let e = repo
        .update_with::<IvPayment>(paid.id, Changeset::new().put(IvPayment::AMOUNT, -1_i64))
        .await
        .unwrap_err();
    assert_refused(&e, "The amount must be positive.");
    assert_eq!(
        repo.fetch_or_404::<IvPayment>(paid.id)
            .await
            .unwrap()
            .amount,
        5
    );
    // `destroy` has no row rule: a payment with a good order goes.
    assert!(repo.destroy::<IvPayment>(paid.id).await.unwrap());
}

#[tokio::test]
async fn a_row_rule_needs_no_parent() {
    let repo = repo_on("sqlite::memory:").await;
    let e = repo
        .create_with(Changeset::<IvNote>::new().put(IvNote::BODY, "LOUD".to_string()))
        .await
        .unwrap_err();
    assert_refused(&e, "No shouting.");
    let note = repo
        .create_with(Changeset::<IvNote>::new().put(IvNote::BODY, "calm".to_string()))
        .await
        .unwrap();
    let e = repo
        .update_with::<IvNote>(
            note.id,
            Changeset::new().put(IvNote::BODY, "LOUD".to_string()),
        )
        .await
        .unwrap_err();
    assert_refused(&e, "No shouting.");
    assert!(repo.destroy::<IvNote>(note.id).await.unwrap());
}

#[tokio::test]
async fn a_bulk_write_is_refused_and_a_repair_goes_through() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let paid = repo.create_with(pay(&order, 5)).await.unwrap();

    let e = repo
        .query::<IvPayment>()
        .update_all(Changeset::new().put(IvPayment::VOIDED, true))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    assert!(e.to_string().contains("without_invariants"), "{e}");
    // The escape from the validate hook is not an escape from an invariant.
    let e = repo
        .query::<IvPayment>()
        .update_all_skipping_hook(Changeset::new().put(IvPayment::VOIDED, true))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("without_invariants"), "{e}");
    assert!(repo.query::<IvPayment>().destroy_all().await.is_err());
    assert!(repo.query::<IvPayment>().purge_all().await.is_err());
    // The same bulk write on a transaction is refused too.
    assert!(
        repo.transaction(async |tx| tx.query::<IvPayment>().destroy_all().await)
            .await
            .is_err()
    );
    assert_eq!(payments(&repo, &order).await, 1);

    // A repair names the switch. It also writes the state that the rule forbids.
    close_order(&repo, &order).await;
    repo.without_invariants(async |tx| {
        tx.query::<IvPayment>()
            .update_all(Changeset::new().put(IvPayment::VOIDED, true))
            .await?;
        tx.create_with(pay(&order, 7)).await?;
        // A savepoint inside the closure keeps the switch.
        tx.transaction(async |inner| inner.create_with(pay(&order, 8)).await)
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(
        repo.fetch_or_404::<IvPayment>(paid.id)
            .await
            .unwrap()
            .voided
    );
    assert_eq!(payments(&repo, &order).await, 3);
    // The switch ended with the closure.
    assert!(repo.create_with(pay(&order, 7)).await.is_err());
}

/// A resource without a declared rule for the operation is not refused: `IvOrder` has none.
#[tokio::test]
async fn an_operation_without_a_rule_is_free() {
    let repo = repo_on("sqlite::memory:").await;
    let order = new_order(&repo).await;
    let n = repo
        .query::<IvOrder>()
        .update_all(Changeset::new().put(IvOrder::PAYMENTS_AT_CLOSE, 3_i64))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        repo.fetch_or_404::<IvOrder>(order.id)
            .await
            .unwrap()
            .payments_at_close,
        3
    );
}

fn iterations() -> usize {
    std::env::var("INVARIANT_RACE_ITERATIONS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(60)
}

/// A close and a payment by the trusted repo (a job) at once. The close counts the payments
/// after it wrote the status: the count must be what the table holds in the end.
async fn race(repo: Repo, n: usize) -> usize {
    let mut broken = 0;
    for round in 0..n {
        let order = new_order(&repo).await;
        let gate = Arc::new(Barrier::new(2));
        let lag = [-10_i64, -4, 0, 4, 12, 30][round % 6];
        let close_lag = if lag < 0 { lag.unsigned_abs() } else { 0 };
        let close = {
            let (repo, gate, order) = (repo.clone(), gate.clone(), order.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(close_lag)).await;
                repo.transaction(async |tx| {
                    tx.update_with::<IvOrder>(
                        order.id,
                        Changeset::new().put(IvOrder::STATUS, "closed".to_string()),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let held = tx
                        .count_where::<IvPayment>(IvPayment::IV_ORDER_ID.eq(order.id))
                        .await?;
                    tx.update_with::<IvOrder>(
                        order.id,
                        Changeset::new()
                            .put(IvOrder::PAYMENTS_AT_CLOSE, i64::try_from(held).unwrap()),
                    )
                    .await?;
                    Ok(())
                })
                .await
            })
        };
        let add = {
            let (repo, gate, order) = (repo.clone(), gate.clone(), order.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(lag.max(0).unsigned_abs())).await;
                // The job: no actor, no policy.
                repo.create_with(pay(&order, 5)).await.map(|_| ())
            })
        };
        close.await.unwrap().unwrap();
        if let Err(e) = add.await.unwrap() {
            assert_eq!(e.status_code(), 422, "a refused payment is a 422: {e}");
        }
        let end = repo.fetch_or_404::<IvOrder>(order.id).await.unwrap();
        assert_eq!(end.status, "closed");
        if i64::try_from(payments(&repo, &order).await).unwrap() != end.payments_at_close {
            broken += 1;
        }
    }
    broken
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_payment_never_lands_after_the_close_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-invariant-race");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = repo_on(&url).await;
    let n = iterations();
    let broken = race(repo, n).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(broken, 0, "{broken}/{n} payments landed after the close");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_payment_never_lands_after_the_close_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres invariant race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let n = iterations();
    let broken = race(repo, n).await;
    assert_eq!(broken, 0, "{broken}/{n} payments landed after the close");
}

/// A close and the void of a payment (a member write of the trusted repo) at once.
#[cfg(feature = "postgres")]
async fn member_race(repo: Repo, n: usize) -> usize {
    let mut broken = 0;
    for round in 0..n {
        let order = new_order(&repo).await;
        let paid = repo.create_with(pay(&order, 5)).await.unwrap();
        let gate = Arc::new(Barrier::new(2));
        let lag = [-10_i64, -4, 0, 4, 12, 30][round % 6];
        let close_lag = if lag < 0 { lag.unsigned_abs() } else { 0 };
        let close = {
            let (repo, gate, order) = (repo.clone(), gate.clone(), order.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(close_lag)).await;
                repo.transaction(async |tx| {
                    tx.update_with::<IvOrder>(
                        order.id,
                        Changeset::new().put(IvOrder::STATUS, "closed".to_string()),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let voided = tx
                        .count_where::<IvPayment>(
                            IvPayment::IV_ORDER_ID
                                .eq(order.id)
                                .and(IvPayment::VOIDED.eq(true)),
                        )
                        .await?;
                    tx.update_with::<IvOrder>(
                        order.id,
                        Changeset::new()
                            .put(IvOrder::PAYMENTS_AT_CLOSE, i64::try_from(voided).unwrap()),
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
                tokio::time::sleep(Duration::from_millis(lag.max(0).unsigned_abs())).await;
                // The rule judges inside the write; the commit comes after a pause.
                repo.transaction(async |tx| {
                    tx.update_with::<IvPayment>(
                        paid.id,
                        Changeset::new().put(IvPayment::VOIDED, true),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(())
                })
                .await
            })
        };
        close.await.unwrap().unwrap();
        if let Err(e) = void.await.unwrap() {
            assert_eq!(e.status_code(), 422, "a refused void is a 422: {e}");
        }
        let end = repo.fetch_or_404::<IvOrder>(order.id).await.unwrap();
        let now = repo.fetch_or_404::<IvPayment>(paid.id).await.unwrap();
        if i64::from(now.voided) != end.payments_at_close {
            broken += 1;
        }
    }
    broken
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_void_never_lands_after_the_close_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres invariant member race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let n = iterations();
    let broken = member_race(repo, n).await;
    assert_eq!(broken, 0, "{broken}/{n} voids landed after the close");
}

/// A close and the destroy of a payment (a job removes it) at once. The close counts the
/// payments after it wrote the status: the count must be what the table holds in the end.
#[cfg(feature = "postgres")]
async fn destroy_race(repo: Repo, n: usize) -> usize {
    let mut broken = 0;
    for round in 0..n {
        let order = new_order(&repo).await;
        let paid = repo.create_with(pay(&order, 5)).await.unwrap();
        let gate = Arc::new(Barrier::new(2));
        let lag = [-10_i64, -4, 0, 4, 12, 30][round % 6];
        let close_lag = if lag < 0 { lag.unsigned_abs() } else { 0 };
        let close = {
            let (repo, gate, order) = (repo.clone(), gate.clone(), order.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(close_lag)).await;
                repo.transaction(async |tx| {
                    tx.update_with::<IvOrder>(
                        order.id,
                        Changeset::new().put(IvOrder::STATUS, "closed".to_string()),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let held = tx
                        .count_where::<IvPayment>(IvPayment::IV_ORDER_ID.eq(order.id))
                        .await?;
                    tx.update_with::<IvOrder>(
                        order.id,
                        Changeset::new()
                            .put(IvOrder::PAYMENTS_AT_CLOSE, i64::try_from(held).unwrap()),
                    )
                    .await?;
                    Ok(())
                })
                .await
            })
        };
        let remove = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                tokio::time::sleep(Duration::from_millis(lag.max(0).unsigned_abs())).await;
                repo.transaction(async |tx| {
                    tx.destroy::<IvPayment>(paid.id).await?;
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(())
                })
                .await
            })
        };
        close.await.unwrap().unwrap();
        if let Err(e) = remove.await.unwrap() {
            assert_eq!(e.status_code(), 422, "a refused destroy is a 422: {e}");
        }
        let end = repo.fetch_or_404::<IvOrder>(order.id).await.unwrap();
        if i64::try_from(payments(&repo, &order).await).unwrap() != end.payments_at_close {
            broken += 1;
        }
    }
    broken
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_destroy_never_lands_after_the_close_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres invariant destroy race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = repo_on(&url).await;
    let n = iterations();
    let broken = destroy_race(repo, n).await;
    assert_eq!(broken, 0, "{broken}/{n} destroys landed after the close");
}
