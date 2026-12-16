//! A write of a soft-deleted row, on purpose (ADR 0052): `with_trashed()` on `Repo`, `TxRepo`,
//! `ActorRepo` and `ScopedTx` (`ctx.tx()`). Shared by the SQLite test (`trashed_writes.rs`) and
//! the PostgreSQL lane (`postgres.rs`), so both backends run the same assertions.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use onrush_orm::audit::AuditActor;
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, ActionContext, Actor, ChangeKind, Changeset, Error, Filter, RawChangeset, Repo,
    Resource, Result, Value, actions, toasty,
};
use onrush_test::ChangeLog;

const ALICE: i64 = 1;
const BOB: i64 = 2;

/// What the hook saw of the marker on its last `probe` write: 0 = no probe, 1 = live, 2 = trashed.
static HOOK_SAW: AtomicU8 = AtomicU8::new(0);

fn hook(cs: Changeset<TwItem>) -> Changeset<TwItem> {
    if cs.change(TwItem::NAME).is_some_and(|n| n == "probe") {
        let seen = if cs.get(TwItem::DELETED_AT).is_some() {
            2
        } else {
            1
        };
        HOOK_SAW.store(seen, Ordering::SeqCst);
    }
    if cs.get(TwItem::STOCK).is_some_and(|stock| stock > 1000) {
        return cs.add_error(TwItem::STOCK, "is more than the shelf holds");
    }
    cs
}

/// A product that the shop can delist: audited, with a hook and a field rule.
#[derive(Clone, toasty::Model, Resource)]
#[rush(audited, validate = hook)]
pub struct TwItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(min = 0)]
    pub stock: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[rush(updated_at)]
    pub updated_at: i64,
}

/// A product with no hook and no audit: the plain write path.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwPlain {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    pub stock: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// An owned record. Its update rule refuses a frozen record.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwOwned {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(readonly)]
    pub frozen: bool,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

#[actions]
impl TwOwned {
    /// A frozen record cannot change.
    #[policy(update)]
    fn not_frozen(_actor: &Actor, row: &TwOwned) -> Access {
        Access::require(!row.frozen, "This record is frozen.")
    }
}

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

/// Everybody reads it and may update it, but only a signed-in actor reaches it. Audited, with a
/// column that only a manager reads.
#[derive(Clone, toasty::Model, Resource)]
#[rush(sign_in_required, audited)]
pub struct TwGated {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(read_if = managers)]
    pub note: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

#[actions]
impl TwGated {
    #[policy(read)]
    fn everybody(_actor: &Actor) -> Filter<TwGated> {
        Filter::always()
    }

    #[policy(update)]
    fn anybody(_actor: &Actor, _row: &TwGated) -> Access {
        Access::allow()
    }
}

/// An owned parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwBox {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub things: onrush_orm::HasMany<TwThing>,
}

/// A child of a box: soft-deletable, reachable only under its box.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwThing {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    pub qty: i64,
    #[rush(parent)]
    #[index]
    pub tw_box_id: Uuid,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[belongs_to(key = tw_box_id, references = id)]
    pub tw_box: onrush_orm::BelongsTo<TwBox>,
}

/// A parent with a child that blocks a hard delete: the R7-20 case.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwShop {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

#[actions]
impl TwShop {
    /// Hide the shop, unless a sale still points at it: the guard that a soft `destroy` skips.
    #[action]
    async fn delist(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        let sales = tx
            .query::<TwSale>()
            .filter(TwSale::SHOP_ID.eq(self.id))
            .count()
            .await?;
        if sales > 0 {
            return Err(Error::invalid("The shop still has sales."));
        }
        tx.destroy::<TwShop>(self.id).await?;
        Ok(Changeset::unchanged())
    }
}

/// A row that points at a `TwShop`, with no `has_many` on the shop.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwSale {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub shop_id: Uuid,
    #[belongs_to(key = shop_id, references = id)]
    pub shop: onrush_orm::BelongsTo<TwShop>,
}

/// An action that restocks a product that left the catalogue, through the trusted transaction.
#[derive(Clone, toasty::Model, Resource)]
pub struct TwOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub status: String,
    pub item_id: Uuid,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl TwOrder {
    /// Give the unit back, whether or not the product is still listed.
    #[action]
    async fn refund(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        let item = tx
            .with_trashed()
            .fetch_locked::<TwItem>(self.item_id)
            .await?
            .ok_or_else(|| Error::invalid("The product is gone."))?;
        tx.with_trashed()
            .update_with::<TwItem>(item.id, Changeset::new().put(TwItem::STOCK, item.stock + 1))
            .await?;
        Ok(Changeset::new().put(TwOrder::STATUS, "refunded".to_string()))
    }

    /// The same, written the old way: a plain write of the product.
    #[action]
    async fn refund_plain(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.unscoped_tx().await;
        let item = tx.fetch_locked::<TwItem>(self.item_id).await?;
        let stock = item.map_or(0, |i| i.stock);
        tx.update_with::<TwItem>(self.item_id, Changeset::new().put(TwItem::STOCK, stock + 1))
            .await?;
        Ok(Changeset::new().put(TwOrder::STATUS, "refunded".to_string()))
    }
}

pub fn builder() -> onrush_orm::RepoBuilder {
    Repo::builder()
        .register::<TwItem>()
        .register::<TwPlain>()
        .register::<TwOwned>()
        .register::<TwBox>()
        .register::<TwThing>()
        .register::<TwShop>()
        .register::<TwSale>()
        .register::<TwOrder>()
        .register::<TwGated>()
        .audit_trail()
}

pub fn tables() -> Vec<&'static str> {
    use onrush_orm::changes::table_key;
    vec![
        table_key::<TwItem>(),
        table_key::<TwPlain>(),
        table_key::<TwOwned>(),
        table_key::<TwBox>(),
        table_key::<TwThing>(),
        table_key::<TwShop>(),
        table_key::<TwSale>(),
        table_key::<TwOrder>(),
        table_key::<TwGated>(),
        "onrush_audit",
    ]
}

pub async fn sqlite_repo() -> Repo {
    let repo = builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

pub async fn exercise(repo: &Repo) {
    case_a_trusted_write_of_a_trashed_row_keeps_the_plain_404(repo).await;
    case_with_trashed_writes_a_trashed_row_and_keeps_it_trashed(repo).await;
    case_a_trashed_write_keeps_the_hook_the_rules_the_audit_and_the_notice(repo).await;
    case_with_trashed_in_a_transaction_locks_reads_and_writes(repo).await;
    case_an_action_restocks_a_trashed_product(repo).await;
    case_an_actor_writes_a_trashed_row_under_the_same_rules(repo).await;
    case_a_scoped_transaction_writes_a_trashed_row_under_the_same_rules(repo).await;
    case_a_child_is_written_only_under_its_parent(repo).await;
    case_destroy_hides_a_parent_that_a_hard_delete_would_keep(repo).await;
    case_a_trashed_write_cannot_move_the_marker(repo).await;
    case_the_hook_sees_the_marker_of_a_trashed_row(repo).await;
    case_a_scoped_trashed_write_keeps_the_gates_of_the_actor(repo).await;
}

async fn clean(repo: &Repo) {
    repo.query::<TwThing>().purge_all().await.unwrap();
    repo.query::<TwBox>().purge_all().await.unwrap();
    repo.query::<TwSale>().purge_all().await.unwrap();
    repo.query::<TwShop>().purge_all().await.unwrap();
    repo.query::<TwOrder>().purge_all().await.unwrap();
    repo.query::<TwOwned>().purge_all().await.unwrap();
    repo.query::<TwPlain>().purge_all().await.unwrap();
    repo.query::<TwItem>().purge_all().await.unwrap();
    repo.query::<TwGated>().purge_all().await.unwrap();
}

async fn item(repo: &Repo, name: &str, stock: i64) -> TwItem {
    repo.create_with::<TwItem>(
        Changeset::new()
            .put(TwItem::NAME, name.to_string())
            .put(TwItem::STOCK, stock),
    )
    .await
    .unwrap()
}

async fn plain(repo: &Repo, name: &str, stock: i64) -> TwPlain {
    repo.create_with::<TwPlain>(
        Changeset::new()
            .put(TwPlain::NAME, name.to_string())
            .put(TwPlain::STOCK, stock),
    )
    .await
    .unwrap()
}

async fn owned(repo: &Repo, owner: i64, label: &str) -> TwOwned {
    repo.as_actor(Actor::user(owner))
        .create_with::<TwOwned>(Changeset::new().put(TwOwned::LABEL, label.to_string()))
        .await
        .unwrap()
}

fn text(e: &Error) -> String {
    e.to_string()
}

pub async fn case_a_trusted_write_of_a_trashed_row_keeps_the_plain_404(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "mug", 3).await;
    let h = item(repo, "cup", 3).await;
    repo.destroy::<TwPlain>(p.id).await.unwrap();
    repo.destroy::<TwItem>(h.id).await.unwrap();

    // The plain path, the hooked-and-audited path and the transaction give the plain text:
    // a client that chose the id learns nothing about a hidden row.
    let e = repo
        .update_with::<TwPlain>(p.id, Changeset::new().put(TwPlain::STOCK, 4_i64))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404, "{e}");
    assert!(text(&e).contains("TwPlain not found"), "{e}");
    assert!(!text(&e).contains("deleted"), "{e}");
    let e = repo
        .update_with::<TwItem>(h.id, Changeset::new().put(TwItem::STOCK, 4_i64))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404, "{e}");
    assert!(text(&e).contains("TwItem not found"), "{e}");
    let e = repo
        .transaction(async |tx| {
            tx.update_with::<TwItem>(h.id, Changeset::new().put(TwItem::STOCK, 4_i64))
                .await
        })
        .await
        .unwrap_err();
    assert!(text(&e).contains("TwItem not found"), "{e}");

    // A row that never existed stays a plain "not found": nothing says "deleted".
    let e = repo
        .update_with::<TwPlain>(Uuid::new_v4(), Changeset::new().put(TwPlain::STOCK, 4_i64))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404);
    assert!(!text(&e).contains("deleted"), "{e}");
    let e = repo
        .update_with::<TwItem>(Uuid::new_v4(), Changeset::new().put(TwItem::STOCK, 4_i64))
        .await
        .unwrap_err();
    assert!(!text(&e).contains("deleted"), "{e}");

    // Nothing was written, and the default reads still hide both rows.
    assert!(repo.fetch::<TwPlain>(p.id).await.unwrap().is_none());
    assert!(repo.fetch::<TwItem>(h.id).await.unwrap().is_none());
    let seen = repo
        .with_trashed()
        .fetch_or_404::<TwPlain>(p.id)
        .await
        .unwrap();
    assert_eq!(seen.stock, 3);
}

pub async fn case_with_trashed_writes_a_trashed_row_and_keeps_it_trashed(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "mug", 3).await;
    repo.destroy::<TwPlain>(p.id).await.unwrap();

    let written = repo
        .with_trashed()
        .update_with::<TwPlain>(p.id, Changeset::new().put(TwPlain::STOCK, 9_i64))
        .await
        .unwrap();
    assert_eq!(written.stock, 9);
    assert!(written.deleted_at.is_some(), "the row stays soft-deleted");
    // Still hidden for every default read, and the new value is stored.
    assert!(repo.fetch::<TwPlain>(p.id).await.unwrap().is_none());
    assert_eq!(repo.count::<TwPlain>().await.unwrap(), 0);
    let stored = repo
        .with_trashed()
        .fetch::<TwPlain>(p.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.stock, 9);

    // A missing id is a plain 404 on this handle too.
    let e = repo
        .with_trashed()
        .update_with::<TwPlain>(Uuid::new_v4(), Changeset::new().put(TwPlain::STOCK, 1_i64))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404);
    assert!(
        repo.with_trashed()
            .fetch::<TwPlain>(Uuid::new_v4())
            .await
            .unwrap()
            .is_none()
    );

    // A live row writes through the same handle: it is a superset, not another path.
    let live = plain(repo, "pan", 1).await;
    let w = repo
        .with_trashed()
        .update_with::<TwPlain>(live.id, Changeset::new().put(TwPlain::STOCK, 2_i64))
        .await
        .unwrap();
    assert_eq!((w.stock, w.deleted_at), (2, None));

    // A restore brings the written row back.
    assert!(repo.restore::<TwPlain>(p.id).await.unwrap());
    assert_eq!(repo.fetch_or_404::<TwPlain>(p.id).await.unwrap().stock, 9);
}

pub async fn case_a_trashed_write_keeps_the_hook_the_rules_the_audit_and_the_notice(repo: &Repo) {
    clean(repo).await;
    let h = item(repo, "cup", 3).await;
    repo.destroy::<TwItem>(h.id).await.unwrap();
    let log = ChangeLog::attach_repo(repo);

    // The field rule (`min = 0`) and the hook both judge the write.
    let e = repo
        .with_trashed()
        .update_with::<TwItem>(h.id, Changeset::new().put(TwItem::STOCK, -1_i64))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Validation(_)), "{e}");
    let e = repo
        .with_trashed()
        .update_with::<TwItem>(h.id, Changeset::new().put(TwItem::STOCK, 5000_i64))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Validation(_)), "{e}");
    assert!(
        log.for_resource::<TwItem>()
            .iter()
            .all(|n| !matches!(n.kind, ChangeKind::Updated))
    );

    // A good write: audited with before and after, one `Updated` notice, `updated_at` stamped.
    repo.with_trashed()
        .update_with::<TwItem>(h.id, Changeset::new().put(TwItem::STOCK, 8_i64))
        .await
        .unwrap();
    let trail = repo.audit_log::<TwItem>(h.id).await.unwrap();
    let ops: Vec<_> = trail.iter().map(|e| e.operation.as_str()).collect();
    assert_eq!(ops, ["create", "destroy", "update"], "{ops:?}");
    let update = trail.last().unwrap();
    let stock = update.changes.iter().find(|c| c.field == "stock").unwrap();
    assert_eq!(stock.before, Some(serde_json::json!(3)), "{stock:?}");
    assert_eq!(stock.after, Some(serde_json::json!(8)), "{stock:?}");
    let updated: Vec<_> = log
        .for_resource::<TwItem>()
        .into_iter()
        .filter(|n| matches!(n.kind, ChangeKind::Updated))
        .collect();
    assert_eq!(updated.len(), 1, "{updated:?}");
    assert_eq!(updated[0].ids.len(), 1);
    let row = repo
        .with_trashed()
        .fetch_or_404::<TwItem>(h.id)
        .await
        .unwrap();
    assert!(row.updated_at > 0 && row.deleted_at.is_some());
}

pub async fn case_with_trashed_in_a_transaction_locks_reads_and_writes(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "mug", 3).await;
    repo.destroy::<TwPlain>(p.id).await.unwrap();
    let ghost = Uuid::new_v4();
    repo.transaction(async |tx| {
        // `fetch_locked` hides a trashed row, `with_trashed().fetch_locked` reads it.
        assert!(tx.fetch_locked::<TwPlain>(p.id).await?.is_none());
        let row = tx
            .with_trashed()
            .fetch_locked::<TwPlain>(p.id)
            .await?
            .unwrap();
        assert_eq!(row.stock, 3);
        assert!(
            tx.with_trashed()
                .fetch_locked::<TwPlain>(ghost)
                .await?
                .is_none()
        );
        tx.with_trashed()
            .update_with::<TwPlain>(p.id, Changeset::new().put(TwPlain::STOCK, row.stock + 1))
            .await?;
        // The transaction sees its own write.
        assert_eq!(
            tx.with_trashed().fetch_or_404::<TwPlain>(p.id).await?.stock,
            4
        );
        // The default write is still refused, inside the same transaction.
        let e = tx
            .update_with::<TwPlain>(p.id, Changeset::new().put(TwPlain::STOCK, 0_i64))
            .await
            .unwrap_err();
        assert!(text(&e).contains("not found"), "{e}");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        repo.with_trashed()
            .fetch_or_404::<TwPlain>(p.id)
            .await
            .unwrap()
            .stock,
        4
    );

    // A rollback undoes it, like any write.
    let rolled: Result<()> = repo
        .transaction(async |tx| {
            tx.with_trashed()
                .update_with::<TwPlain>(p.id, Changeset::new().put(TwPlain::STOCK, 99_i64))
                .await?;
            Err(Error::invalid("stop"))
        })
        .await;
    assert!(rolled.is_err());
    assert_eq!(
        repo.with_trashed()
            .fetch_or_404::<TwPlain>(p.id)
            .await
            .unwrap()
            .stock,
        4
    );
}

pub async fn case_an_action_restocks_a_trashed_product(repo: &Repo) {
    clean(repo).await;
    let h = item(repo, "cup", 3).await;
    let alice = Actor::user(ALICE);
    let order = repo
        .as_actor(alice)
        .create_with::<TwOrder>(
            Changeset::new()
                .put(TwOrder::STATUS, "paid".to_string())
                .put(TwOrder::ITEM_ID, h.id),
        )
        .await
        .unwrap();
    repo.destroy::<TwItem>(h.id).await.unwrap();

    // The old way fails, and it names the item, not the order. The text stays plain.
    let e = repo
        .as_actor(alice)
        .run(TwOrder::ACTION_REFUND_PLAIN, order.id)
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404, "{e}");
    assert!(text(&e).contains("TwItem not found"), "{e}");
    assert!(!text(&e).contains("TwOrder not found"), "{e}");
    assert_eq!(
        repo.fetch_or_404::<TwOrder>(order.id).await.unwrap().status,
        "paid"
    );

    // With `with_trashed` the refund restocks the product and closes the order.
    let done = repo
        .as_actor(alice)
        .run(TwOrder::ACTION_REFUND, order.id)
        .await
        .unwrap();
    assert_eq!(done.status, "refunded");
    let stock = repo
        .with_trashed()
        .fetch_or_404::<TwItem>(h.id)
        .await
        .unwrap();
    assert_eq!(stock.stock, 4);
    assert!(stock.deleted_at.is_some());
}

pub async fn case_an_actor_writes_a_trashed_row_under_the_same_rules(repo: &Repo) {
    clean(repo).await;
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    let mine = owned(repo, ALICE, "mine").await;
    repo.destroy::<TwOwned>(mine.id).await.unwrap();

    // The plain actor write of a trashed row is the plain 404, as before.
    let e = repo
        .as_actor(alice)
        .update_with::<TwOwned>(
            mine.id,
            Changeset::new().put(TwOwned::LABEL, "x".to_string()),
        )
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404);
    assert!(!text(&e).contains("deleted"), "{e}");
    assert!(
        repo.as_actor(alice)
            .fetch::<TwOwned>(mine.id)
            .await
            .unwrap()
            .is_none()
    );

    // The owner reads and writes it on purpose.
    let owner = repo.as_actor(alice);
    assert!(
        owner
            .with_trashed()
            .fetch::<TwOwned>(mine.id)
            .await
            .unwrap()
            .is_some()
    );
    let w = owner
        .with_trashed()
        .update_with::<TwOwned>(
            mine.id,
            Changeset::new().put(TwOwned::LABEL, "renamed".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(w.label, "renamed");
    assert!(w.deleted_at.is_some());
    assert!(
        repo.as_actor(alice)
            .fetch::<TwOwned>(mine.id)
            .await
            .unwrap()
            .is_none()
    );

    // A foreign actor, a missing row and the same row are alike: a plain 404, never "deleted".
    let stranger = repo.as_actor(bob);
    assert!(
        stranger
            .with_trashed()
            .fetch::<TwOwned>(mine.id)
            .await
            .unwrap()
            .is_none()
    );
    for id in [mine.id, Uuid::new_v4()] {
        let e = stranger
            .with_trashed()
            .update_with::<TwOwned>(id, Changeset::new().put(TwOwned::LABEL, "x".to_string()))
            .await
            .unwrap_err();
        assert_eq!(e.status_code(), 404, "{e}");
        assert!(!text(&e).contains("deleted"), "{e}");
    }
    assert_eq!(
        repo.with_trashed()
            .fetch_or_404::<TwOwned>(mine.id)
            .await
            .unwrap()
            .label,
        "renamed"
    );

    // The update rule judges a trashed row as it judges a live one: 403 for a frozen row.
    let frozen = repo
        .create_with::<TwOwned>(
            Changeset::new()
                .put(TwOwned::LABEL, "ice".to_string())
                .put(TwOwned::FROZEN, true)
                .put(TwOwned::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    repo.destroy::<TwOwned>(frozen.id).await.unwrap();
    let e = repo
        .as_actor(alice)
        .with_trashed()
        .update_with::<TwOwned>(
            frozen.id,
            Changeset::new().put(TwOwned::LABEL, "x".to_string()),
        )
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 403, "{e}");
    assert!(text(&e).contains("frozen"), "{e}");

    // The owner column cannot move: 403, as for a live row.
    let e = repo
        .as_actor(alice)
        .with_trashed()
        .update_with::<TwOwned>(mine.id, Changeset::new().put(TwOwned::OWNER_ID, BOB))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 403, "{e}");

    // System writes it trusted.
    let w = repo
        .as_actor(Actor::System)
        .with_trashed()
        .update_with::<TwOwned>(
            mine.id,
            Changeset::new().put(TwOwned::LABEL, "sys".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(w.label, "sys");
}

pub async fn case_a_scoped_transaction_writes_a_trashed_row_under_the_same_rules(repo: &Repo) {
    clean(repo).await;
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    let mine = owned(repo, ALICE, "mine").await;
    repo.destroy::<TwOwned>(mine.id).await.unwrap();
    let frozen = repo
        .create_with::<TwOwned>(
            Changeset::new()
                .put(TwOwned::LABEL, "ice".to_string())
                .put(TwOwned::FROZEN, true)
                .put(TwOwned::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    repo.destroy::<TwOwned>(frozen.id).await.unwrap();
    let log = ChangeLog::attach_repo(repo);

    repo.transaction(async |tx| {
        {
            let mut scoped = tx.as_actor(alice);
            // The default scoped reads hide the row. `with_trashed` reaches it and locks it.
            assert!(scoped.fetch_locked::<TwOwned>(mine.id).await?.is_none());
            let row = scoped
                .with_trashed()
                .fetch_locked::<TwOwned>(mine.id)
                .await?
                .unwrap();
            assert_eq!(row.label, "mine");
            let w = scoped
                .with_trashed()
                .update_with::<TwOwned>(
                    mine.id,
                    Changeset::new().put(TwOwned::LABEL, "in a tx".to_string()),
                )
                .await?;
            assert!(w.deleted_at.is_some());
            // The rule of the resource refuses a frozen row (403), and the owner is fixed.
            let e = scoped
                .with_trashed()
                .update_with::<TwOwned>(
                    frozen.id,
                    Changeset::new().put(TwOwned::LABEL, "x".to_string()),
                )
                .await
                .unwrap_err();
            assert_eq!(e.status_code(), 403, "{e}");
            let e = scoped
                .with_trashed()
                .update_with::<TwOwned>(mine.id, Changeset::new().put(TwOwned::OWNER_ID, BOB))
                .await
                .unwrap_err();
            assert_eq!(e.status_code(), 403, "{e}");
        }
        {
            // Another actor: the row is hidden, so nothing is locked and the write is a plain 404.
            let mut scoped = tx.as_actor(bob);
            assert!(
                scoped
                    .with_trashed()
                    .fetch_locked::<TwOwned>(mine.id)
                    .await?
                    .is_none()
            );
            let e = scoped
                .with_trashed()
                .update_with::<TwOwned>(
                    mine.id,
                    Changeset::new().put(TwOwned::LABEL, "x".to_string()),
                )
                .await
                .unwrap_err();
            assert_eq!(e.status_code(), 404, "{e}");
            assert!(!text(&e).contains("deleted"), "{e}");
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        repo.with_trashed()
            .fetch_or_404::<TwOwned>(mine.id)
            .await
            .unwrap()
            .label,
        "in a tx"
    );
    let updated = log
        .for_resource::<TwOwned>()
        .into_iter()
        .filter(|n| matches!(n.kind, ChangeKind::Updated))
        .count();
    assert_eq!(updated, 1);

    // The notice and the write wait for the commit: a rollback leaves neither.
    log.clear();
    let rolled: Result<()> = repo
        .transaction(async |tx| {
            tx.as_actor(alice)
                .with_trashed()
                .update_with::<TwOwned>(
                    mine.id,
                    Changeset::new().put(TwOwned::LABEL, "lost".to_string()),
                )
                .await?;
            Err(Error::invalid("stop"))
        })
        .await;
    assert!(rolled.is_err());
    assert_eq!(
        repo.with_trashed()
            .fetch_or_404::<TwOwned>(mine.id)
            .await
            .unwrap()
            .label,
        "in a tx"
    );
    assert!(log.for_resource::<TwOwned>().is_empty());
}

pub async fn case_a_child_is_written_only_under_its_parent(repo: &Repo) {
    clean(repo).await;
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    let mk = |owner: i64, name: &str| {
        let name = name.to_string();
        async move {
            repo.as_actor(Actor::user(owner))
                .create_with::<TwBox>(Changeset::new().put(TwBox::NAME, name))
                .await
                .unwrap()
        }
    };
    let (b1, b2) = (mk(ALICE, "one").await, mk(ALICE, "two").await);
    let thing = repo
        .as_actor(alice)
        .under::<TwBox>(b1.id)
        .await
        .unwrap()
        .create_with::<TwThing>(
            Changeset::new()
                .put(TwThing::LABEL, "t".to_string())
                .put(TwThing::QTY, 1_i64),
        )
        .await
        .unwrap();
    let under1 = repo.as_actor(alice).under::<TwBox>(b1.id).await.unwrap();
    assert!(under1.destroy::<TwThing>(thing.id).await.unwrap());
    assert!(under1.fetch::<TwThing>(thing.id).await.unwrap().is_none());

    // Under its own box, the trashed child is read and written.
    assert!(
        under1
            .with_trashed()
            .fetch::<TwThing>(thing.id)
            .await
            .unwrap()
            .is_some()
    );
    let w = under1
        .with_trashed()
        .update_with::<TwThing>(thing.id, Changeset::new().put(TwThing::QTY, 5_i64))
        .await
        .unwrap();
    assert_eq!((w.qty, w.deleted_at.is_some()), (5, true));

    // Under another box of the same owner it is not found, for a read and for a write.
    let under2 = repo.as_actor(alice).under::<TwBox>(b2.id).await.unwrap();
    assert!(
        under2
            .with_trashed()
            .fetch::<TwThing>(thing.id)
            .await
            .unwrap()
            .is_none()
    );
    let e = under2
        .with_trashed()
        .update_with::<TwThing>(thing.id, Changeset::new().put(TwThing::QTY, 6_i64))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404, "{e}");
    // The parent key cannot move.
    let e = under1
        .with_trashed()
        .update_with::<TwThing>(thing.id, Changeset::new().put(TwThing::TW_BOX_ID, b2.id))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 403, "{e}");
    // A hidden parent is a 404 before any child is reached.
    assert_eq!(
        repo.as_actor(bob)
            .under::<TwBox>(b1.id)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    // The same holds inside a transaction.
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(alice);
        {
            let mut one = scoped.under::<TwBox>(b1.id).await?;
            let row = one
                .with_trashed()
                .fetch_locked::<TwThing>(thing.id)
                .await?
                .unwrap();
            one.with_trashed()
                .update_with::<TwThing>(thing.id, Changeset::new().put(TwThing::QTY, row.qty + 1))
                .await?;
        }
        let mut two = scoped.under::<TwBox>(b2.id).await?;
        assert!(
            two.with_trashed()
                .fetch_locked::<TwThing>(thing.id)
                .await?
                .is_none()
        );
        let e = two
            .with_trashed()
            .update_with::<TwThing>(thing.id, Changeset::new().put(TwThing::QTY, 0_i64))
            .await
            .unwrap_err();
        assert_eq!(e.status_code(), 404, "{e}");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        repo.with_trashed()
            .fetch_or_404::<TwThing>(thing.id)
            .await
            .unwrap()
            .qty,
        6
    );
}

/// R7-20: with `soft_delete`, `destroy` hides a parent that still has children (no 409);
/// only `purge` meets the "still used by" guard.
pub async fn case_destroy_hides_a_parent_that_a_hard_delete_would_keep(repo: &Repo) {
    clean(repo).await;
    let shop = repo
        .create_with::<TwShop>(Changeset::new().put(TwShop::NAME, "main".to_string()))
        .await
        .unwrap();
    repo.create_with::<TwSale>(Changeset::new().put(TwSale::SHOP_ID, shop.id))
        .await
        .unwrap();
    // The hide goes through: the sale keeps its key and the shop is out of every default read.
    assert!(repo.destroy::<TwShop>(shop.id).await.unwrap());
    assert!(repo.fetch::<TwShop>(shop.id).await.unwrap().is_none());
    assert_eq!(repo.count::<TwSale>().await.unwrap(), 1);
    // A hard delete keeps the guard, and the guard counts the hidden row.
    let e = repo.purge::<TwShop>(shop.id).await.unwrap_err();
    assert_eq!(e.status_code(), 409, "{e}");
    assert!(text(&e).contains("still used by"), "{e}");
    assert!(repo.restore::<TwShop>(shop.id).await.unwrap());

    // The guard kept by an action that counts the children before it hides the row.
    let e = repo.run(TwShop::ACTION_DELIST, shop.id).await.unwrap_err();
    assert!(matches!(e, Error::Validation(_)), "{e}");
    assert!(repo.fetch::<TwShop>(shop.id).await.unwrap().is_some());
    let empty = repo
        .create_with::<TwShop>(Changeset::new().put(TwShop::NAME, "empty".to_string()))
        .await
        .unwrap();
    repo.run(TwShop::ACTION_DELIST, empty.id).await.unwrap();
    assert!(repo.fetch::<TwShop>(empty.id).await.unwrap().is_none());
    assert!(
        repo.with_trashed()
            .fetch::<TwShop>(empty.id)
            .await
            .unwrap()
            .is_some()
    );
}

/// Two refunds of one delisted product at once: both units come back. Run on PostgreSQL, where a
/// missing lock loses an update (SQLite serializes every write transaction).
pub async fn case_two_restocks_of_a_trashed_product_both_count(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "mug", 0).await;
    repo.destroy::<TwPlain>(p.id).await.unwrap();
    let restock = |repo: Repo| {
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                let row = tx
                    .with_trashed()
                    .fetch_locked::<TwPlain>(p.id)
                    .await?
                    .expect("the row is there");
                // Hold the decision open, so the other refund reads while this one decides.
                tokio::time::sleep(Duration::from_millis(300)).await;
                tx.with_trashed()
                    .update_with::<TwPlain>(
                        p.id,
                        Changeset::new().put(TwPlain::STOCK, row.stock + 1),
                    )
                    .await?;
                Ok(())
            })
            .await
            .unwrap();
        })
    };
    let (a, b) = (restock(repo.clone()), restock(repo.clone()));
    a.await.unwrap();
    b.await.unwrap();
    let stock = repo
        .with_trashed()
        .fetch_or_404::<TwPlain>(p.id)
        .await
        .unwrap()
        .stock;
    assert_eq!(stock, 2, "a refund was lost: the row was not locked");
}

/// No `with_trashed` write moves the marker: a hand-built `put` of the soft-delete column is
/// refused on every handle, and the row stays trashed. `restore` is the one way back.
pub async fn case_a_trashed_write_cannot_move_the_marker(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "mug", 3).await;
    repo.destroy::<TwPlain>(p.id).await.unwrap();
    let mine = owned(repo, ALICE, "mine").await;
    repo.destroy::<TwOwned>(mine.id).await.unwrap();
    let clear = || RawChangeset::new().put("deleted_at", Value::Null);
    let set = || RawChangeset::new().put("deleted_at", Value::Int(1));

    for cs in [clear(), set()] {
        let e = repo
            .with_trashed()
            .update_with::<TwPlain>(p.id, Changeset::from_raw(cs))
            .await
            .unwrap_err();
        assert_eq!(e.status_code(), 500, "{e}");
    }
    let e = repo
        .transaction(async |tx| {
            tx.with_trashed()
                .update_with::<TwPlain>(p.id, Changeset::from_raw(clear()))
                .await
        })
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    let e = repo
        .as_actor(Actor::user(ALICE))
        .with_trashed()
        .update_with::<TwOwned>(mine.id, Changeset::from_raw(clear()))
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    let e = repo
        .transaction(async |tx| {
            tx.as_actor(Actor::user(ALICE))
                .with_trashed()
                .update_with::<TwOwned>(mine.id, Changeset::from_raw(clear()))
                .await
        })
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");

    // Both rows are still trashed, with the marker that `destroy` stamped.
    let row = repo
        .with_trashed()
        .fetch_or_404::<TwPlain>(p.id)
        .await
        .unwrap();
    assert!(
        row.deleted_at.is_some_and(|at| at != 1),
        "{:?}",
        row.deleted_at
    );
    assert!(repo.fetch::<TwPlain>(p.id).await.unwrap().is_none());
    assert!(repo.fetch::<TwOwned>(mine.id).await.unwrap().is_none());
}

/// The hook judges the row as stored: on a trashed row its merged view holds the marker.
pub async fn case_the_hook_sees_the_marker_of_a_trashed_row(repo: &Repo) {
    clean(repo).await;
    let h = item(repo, "cup", 3).await;
    let probe = || Changeset::new().put(TwItem::NAME, "probe".to_string());

    HOOK_SAW.store(0, Ordering::SeqCst);
    repo.update_with::<TwItem>(h.id, probe()).await.unwrap();
    assert_eq!(
        HOOK_SAW.load(Ordering::SeqCst),
        1,
        "a live row has no marker"
    );

    repo.destroy::<TwItem>(h.id).await.unwrap();
    HOOK_SAW.store(0, Ordering::SeqCst);
    repo.with_trashed()
        .update_with::<TwItem>(h.id, probe())
        .await
        .unwrap();
    assert_eq!(
        HOOK_SAW.load(Ordering::SeqCst),
        2,
        "the hook sees the marker"
    );
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A scoped write of a trashed row keeps the gates of a live scoped write: `sign_in_required`
/// refuses an anonymous caller (401) even when the rules allow everyone, a column that the actor
/// may not read (`read_if`) drops the client input, and the audit row names the actor.
pub async fn case_a_scoped_trashed_write_keeps_the_gates_of_the_actor(repo: &Repo) {
    clean(repo).await;
    let alice = Actor::user(ALICE);
    let row = repo
        .create_with::<TwGated>(
            Changeset::new()
                .put(TwGated::LABEL, "one".to_string())
                .put(TwGated::NOTE, "secret".to_string())
                .put(TwGated::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    repo.destroy::<TwGated>(row.id).await.unwrap();
    let rename = || Changeset::new().put(TwGated::LABEL, "anon".to_string());

    // `sign_in_required`: 401 for an anonymous caller, on both scoped handles.
    let e = repo
        .as_actor(Actor::Anonymous)
        .with_trashed()
        .update_with::<TwGated>(row.id, rename())
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 401, "{e}");
    let e = repo
        .transaction(async |tx| {
            tx.as_actor(Actor::Anonymous)
                .with_trashed()
                .update_with::<TwGated>(row.id, rename())
                .await
        })
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 401, "{e}");

    // `read_if`: the client input of `note` is dropped; the label is written.
    let forged = params(&[("label", "two"), ("note", "forged")]);
    let w = repo
        .as_actor(alice)
        .with_trashed()
        .update_with::<TwGated>(
            row.id,
            Changeset::new().cast(&forged, (TwGated::LABEL, TwGated::NOTE)),
        )
        .await
        .unwrap();
    assert_eq!(w.label, "two");
    let forged = params(&[("label", "three"), ("note", "forged")]);
    repo.transaction(async |tx| {
        tx.as_actor(alice)
            .with_trashed()
            .update_with::<TwGated>(
                row.id,
                Changeset::new().cast(&forged, (TwGated::LABEL, TwGated::NOTE)),
            )
            .await
    })
    .await
    .unwrap();
    let stored = repo
        .with_trashed()
        .fetch_or_404::<TwGated>(row.id)
        .await
        .unwrap();
    assert_eq!(stored.note, "secret", "a hidden column took client input");
    assert!(stored.deleted_at.is_some());

    // The audit rows of both scoped writes name the actor, not `system`.
    let trail = repo.audit_log::<TwGated>(row.id).await.unwrap();
    let updates: Vec<_> = trail.iter().filter(|e| e.operation == "update").collect();
    assert_eq!(updates.len(), 2, "{trail:?}");
    for entry in updates {
        assert_eq!(
            entry.actor,
            AuditActor::User(ALICE.to_string()),
            "{entry:?}"
        );
    }
}

/// The scoped form of the race: two refunds lock and restock one trashed child through
/// `tx.as_actor(a).under::<P>(id).with_trashed()`. Run on PostgreSQL.
pub async fn case_two_scoped_restocks_of_a_trashed_child_both_count(repo: &Repo) {
    clean(repo).await;
    let alice = Actor::user(ALICE);
    let b = repo
        .as_actor(alice)
        .create_with::<TwBox>(Changeset::new().put(TwBox::NAME, "box".to_string()))
        .await
        .unwrap();
    let under = repo.as_actor(alice).under::<TwBox>(b.id).await.unwrap();
    let thing = under
        .create_with::<TwThing>(
            Changeset::new()
                .put(TwThing::LABEL, "t".to_string())
                .put(TwThing::QTY, 0_i64),
        )
        .await
        .unwrap();
    assert!(under.destroy::<TwThing>(thing.id).await.unwrap());
    let restock = |repo: Repo| {
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                let mut scoped = tx.as_actor(alice);
                let mut one = scoped.under::<TwBox>(b.id).await?;
                let row = one
                    .with_trashed()
                    .fetch_locked::<TwThing>(thing.id)
                    .await?
                    .expect("the row is there");
                tokio::time::sleep(Duration::from_millis(300)).await;
                one.with_trashed()
                    .update_with::<TwThing>(
                        thing.id,
                        Changeset::new().put(TwThing::QTY, row.qty + 1),
                    )
                    .await?;
                Ok(())
            })
            .await
            .unwrap();
        })
    };
    let (x, y) = (restock(repo.clone()), restock(repo.clone()));
    x.await.unwrap();
    y.await.unwrap();
    let qty = repo
        .with_trashed()
        .fetch_or_404::<TwThing>(thing.id)
        .await
        .unwrap()
        .qty;
    assert_eq!(qty, 2, "a scoped refund was lost: the row was not locked");
}
