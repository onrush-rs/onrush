//! A refused delete counts the rows of a read-gated blocker for an actor whose read rule covers
//! every one of them (a manager), and names the table only for any other actor (R4-17). It never
//! counts rows that the actor cannot read, and a trusted delete (no actor) never counts them.

use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, actions, toasty};

const MANAGER: i64 = 1;
const CASHIER: i64 = 2;

/// Not owner-scoped, but it has policies: a manager deletes it, a cashier does not.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fbs_products"]
pub struct FbsProduct {
    #[key]
    #[auto]
    pub id: Uuid,
    pub sku: String,
}

#[actions]
impl FbsProduct {
    #[policy(read)]
    fn readable(_actor: &Actor) -> Filter<FbsProduct> {
        Filter::always()
    }

    #[policy(destroy)]
    fn removable(actor: &Actor, _product: &FbsProduct) -> Access {
        Access::allow_if(actor.is(MANAGER) || actor.is(CASHIER))
    }
}

/// Owned by a cashier. A manager reads every order, a cashier the own ones.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fbs_orders"]
pub struct FbsOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(actor)]
    pub cashier_id: i64,
    #[has_many]
    pub lines: onrush_orm::HasMany<FbsLine>,
}

#[actions]
impl FbsOrder {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<FbsOrder> {
        if actor.is(MANAGER) {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }
}

/// The blocker: a nested child of the order (gated through its parent) that names the product.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fbs_lines"]
pub struct FbsLine {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(parent)]
    #[index]
    pub fbs_order_id: Uuid,
    #[belongs_to(key = fbs_order_id, references = id)]
    pub fbs_order: onrush_orm::BelongsTo<FbsOrder>,
    #[index]
    pub fbs_product_id: Uuid,
    #[belongs_to(key = fbs_product_id, references = id)]
    pub fbs_product: onrush_orm::BelongsTo<FbsProduct>,
}

/// A blocker with its own read rule that is never "all" for a cashier.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fbs_notes"]
pub struct FbsNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub fbs_product_id: Uuid,
    #[belongs_to(key = fbs_product_id, references = id)]
    pub fbs_product: onrush_orm::BelongsTo<FbsProduct>,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl FbsNote {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<FbsNote> {
        if actor.is(MANAGER) {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }
}

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// SQLite in memory by default; `TEST_DATABASE_URL` (built with `--features postgres`) runs the
/// same checks on PostgreSQL. The tests share one database there, so they take turns.
async fn setup() -> (Repo, FbsProduct, tokio::sync::MutexGuard<'static, ()>) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<FbsProduct>()
        .register::<FbsOrder>()
        .register::<FbsLine>()
        .register::<FbsNote>()
        .connect(&url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.query::<FbsNote>().purge_all().await.unwrap();
    repo.query::<FbsLine>().purge_all().await.unwrap();
    repo.query::<FbsOrder>().purge_all().await.unwrap();
    repo.query::<FbsProduct>().purge_all().await.unwrap();
    let product = repo
        .create_with(Changeset::<FbsProduct>::new().put(FbsProduct::SKU, "tea"))
        .await
        .unwrap();
    // Two orders of two cashiers, a line each, and two notes of the cashier.
    for cashier in [CASHIER, 3] {
        let order = repo
            .create_with(Changeset::<FbsOrder>::new().put(FbsOrder::CASHIER_ID, cashier))
            .await
            .unwrap();
        repo.as_actor(Actor::System)
            .under::<FbsOrder>(order.id)
            .await
            .unwrap()
            .create_with(Changeset::<FbsLine>::new().put(FbsLine::FBS_PRODUCT_ID, product.id))
            .await
            .unwrap();
    }
    for _ in 0..2 {
        repo.create_with(
            Changeset::<FbsNote>::new()
                .put(FbsNote::FBS_PRODUCT_ID, product.id)
                .put(FbsNote::OWNER_ID, CASHIER),
        )
        .await
        .unwrap();
    }
    (repo, product, guard)
}

#[tokio::test]
async fn a_manager_sees_the_count_of_a_blocker_that_the_read_rule_covers() {
    let (repo, product, _guard) = setup().await;
    let err = repo
        .as_actor(Actor::user(MANAGER))
        .destroy::<FbsProduct>(product.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 409, "{err}");
    // A manager reads every order (so every line) and every note: both are counted.
    assert_eq!(
        err.public_detail().unwrap(),
        "FbsProduct is still used by 2 fbs lines, 2 fbs notes"
    );
}

#[tokio::test]
async fn a_cashier_sees_the_table_name_only() {
    let (repo, product, _guard) = setup().await;
    let err = repo
        .as_actor(Actor::user(CASHIER))
        .destroy::<FbsProduct>(product.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 409, "{err}");
    // Some rows belong to another cashier: no count, which would leak them.
    assert_eq!(
        err.public_detail().unwrap(),
        "FbsProduct is still used by fbs lines, fbs notes"
    );
}

#[tokio::test]
async fn a_trusted_delete_never_counts_a_gated_blocker() {
    let (repo, product, _guard) = setup().await;
    let err = repo.destroy::<FbsProduct>(product.id).await.unwrap_err();
    assert_eq!(
        err.public_detail().unwrap(),
        "FbsProduct is still used by fbs lines, fbs notes"
    );
}

#[tokio::test]
async fn scoped_destroy_checks_the_row_rule_before_deleting() {
    let (repo, _, _guard) = setup().await;
    let item = repo
        .create_with(Changeset::new().put(FbsProduct::SKU, "spare"))
        .await
        .unwrap();
    let denied = repo
        .as_actor(Actor::user(3))
        .transaction(async |tx| tx.destroy::<FbsProduct>(item.id).await)
        .await
        .unwrap_err();
    assert_eq!(denied.status_code(), 403);
    assert!(
        repo.as_actor(Actor::user(MANAGER))
            .transaction(async |tx| tx.destroy::<FbsProduct>(item.id).await)
            .await
            .unwrap()
    );
}
