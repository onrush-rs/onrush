//! The query builder inside a transaction: the trusted `TxRepo::query`, the scoped
//! `TxRepo::as_actor(..)` / `ctx.tx()`, and the `under` narrowing of a `#[rush(parent)]` child.
//! Shared by the SQLite test (`tx_query.rs`, one `#[tokio::test]` per case) and the PostgreSQL lane
//! (`postgres.rs`, every case on one database), so both backends run the same assertions.

#![allow(dead_code)]

use std::time::{Duration, Instant};

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, ActionContext, Actor, ChangeKind, Changeset, Error, Filter, Repo, Resource, Result,
    SiblingGuard, SortDir, actions, toasty,
};
use onrush_test::ChangeLog;

const ALICE: i64 = 1;
const BOB: i64 = 2;

/// An owner-scoped, soft-deletable record.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(min = 0)]
    pub score: i64,
    #[rush(readonly)]
    pub done: bool,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// An owner-scoped record whose rules are declared policies: readers see their own rows and the
/// public ones, only the owner updates, and the destroy rule is a per-record `Access` fn.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqGate {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(readonly)]
    pub public: bool,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl TqGate {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<TqGate> {
        Filter::owned_by(actor).or(TqGate::PUBLIC.eq(true))
    }

    #[policy(update)]
    fn writable(actor: &Actor) -> Filter<TqGate> {
        Filter::owned_by(actor)
    }

    #[policy(destroy)]
    fn removable(_actor: &Actor, _row: &TqGate) -> Access {
        Access::allow()
    }
}

/// A plain record: not actor-aware, so only trusted access reaches it.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqPlain {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    pub grp: String,
    pub qty: i64,
}

fn no_zero(cs: Changeset<TqHooked>) -> Changeset<TqHooked> {
    if cs.get(TqHooked::QTY) == Some(0) {
        return cs.add_error(TqHooked::QTY, "must not be zero");
    }
    cs
}

/// A record with a validation hook.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = no_zero)]
pub struct TqHooked {
    #[key]
    #[auto]
    pub id: Uuid,
    pub qty: i64,
}

/// An owner-scoped parent with a typed-action surface and `has_many` children.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(readonly)]
    pub line_count: i64,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub lines: onrush_orm::HasMany<TqLine>,
}

#[actions]
impl TqOrder {
    /// Count the lines through the unscoped transaction, with a filtered query.
    #[action]
    async fn count_trusted(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        // The guard is a named type, and `&mut tx` coerces to `&mut TxRepo`.
        let mut tx: onrush_orm::UnscopedTx<'_, '_, '_> = ctx.unscoped_tx().await;
        let n = count_lines(&mut tx, self.id).await?;
        Ok(Changeset::new().put(TqOrder::LINE_COUNT, n as i64))
    }

    /// Count the lines through the scoped transaction, narrowed to this order.
    #[action]
    async fn count_scoped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut lines = tx.under::<TqOrder>(self.id).await?;
        let n = lines.query::<TqLine>()?.count().await?;
        Ok(Changeset::new().put(TqOrder::LINE_COUNT, n as i64))
    }

    /// Remove the lines with a scoped bulk write.
    #[action]
    async fn void(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut lines = tx.under::<TqOrder>(self.id).await?;
        lines.query::<TqLine>()?.destroy_all().await?;
        Ok(Changeset::new().put(TqOrder::LINE_COUNT, 0))
    }

    /// Remove the lines, then fail: the bulk write must roll back with the action.
    #[action]
    async fn void_then_fail(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut lines = tx.under::<TqOrder>(self.id).await?;
        lines.query::<TqLine>()?.destroy_all().await?;
        Err(Error::internal("boom"))
    }

    /// Read the lines without their parent: refused.
    #[action]
    async fn flat(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        tx.query::<TqLine>()?.count().await?;
        Ok(Changeset::new())
    }
}

async fn count_lines(tx: &mut onrush_orm::TxRepo<'_>, order: Uuid) -> Result<u64> {
    tx.query::<TqLine>()
        .filter(TqLine::TQ_ORDER_ID.eq(order))
        .count()
        .await
}

/// A child of `TqOrder` that is not actor-aware: as open as its readable parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqLine {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub sku: String,
    #[rush(min = 0)]
    pub qty: i64,
    #[rush(parent)]
    #[index]
    pub tq_order_id: Uuid,
    #[belongs_to(key = tq_order_id, references = id)]
    pub tq_order: onrush_orm::BelongsTo<TqOrder>,
}

/// A chain `TqShelf` (owned) -> `TqRow` (plain, parent-scoped) -> `TqSlot` (plain,
/// parent-scoped): the parent of a slot is itself a child.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqShelf {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub rows: onrush_orm::HasMany<TqRow>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct TqRow {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(parent)]
    #[index]
    pub tq_shelf_id: Uuid,
    #[belongs_to(key = tq_shelf_id, references = id)]
    pub tq_shelf: onrush_orm::BelongsTo<TqShelf>,
    #[has_many]
    pub slots: onrush_orm::HasMany<TqSlot>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct TqSlot {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(parent)]
    #[index]
    pub tq_row_id: Uuid,
    #[belongs_to(key = tq_row_id, references = id)]
    pub tq_row: onrush_orm::BelongsTo<TqRow>,
}

/// A record whose read and update rules ask for a role: a scoped transaction must refuse an actor
/// whose claims are unresolved (a loud `500`), never answer a silent "no role".
#[derive(Clone, toasty::Model, Resource)]
pub struct TqRole {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub parts: onrush_orm::HasMany<TqRolePart>,
}

#[actions]
impl TqRole {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<TqRole> {
        if actor.has_role("boss") {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }

    #[policy(update)]
    fn writable(actor: &Actor) -> Filter<TqRole> {
        if actor.has_role("boss") {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }
}

/// A child of `TqRole`: its parent is read under the role rule.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqRolePart {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(parent)]
    #[index]
    pub tq_role_id: Uuid,
    #[belongs_to(key = tq_role_id, references = id)]
    pub tq_role: onrush_orm::BelongsTo<TqRole>,
}

/// An owner-scoped, soft-deletable price: on SQLite a `Decimal` query runs in two steps (keys
/// by raw SQL, then rows by Toasty). Both steps must run on the transaction and keep the scope.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqPrice {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(required)]
    pub amount: onrush_orm::Decimal,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[has_many]
    pub parts: onrush_orm::HasMany<TqPricePart>,
}

/// A parent-scoped child of `TqPrice` with a `Decimal` column.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqPricePart {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(required)]
    pub cost: onrush_orm::Decimal,
    #[rush(parent)]
    #[index]
    pub tq_price_id: Uuid,
    #[belongs_to(key = tq_price_id, references = id)]
    pub tq_price: onrush_orm::BelongsTo<TqPrice>,
}

/// An owner-scoped bin whose read rule has a relation predicate: an actor also reads a bin that
/// holds a shared item. A locked read must carry the `EXISTS` subquery under `FOR UPDATE`.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqBin {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(min = 0)]
    pub stock: i64,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub items: onrush_orm::HasMany<TqBinItem>,
}

#[actions]
impl TqBin {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<TqBin> {
        Filter::owned_by(actor).or(TqBin::ITEMS.any(TqBinItem::SHARED.eq(true)))
    }
}

/// A plain item of a bin (not actor-aware, not parent-scoped).
#[derive(Clone, toasty::Model, Resource)]
pub struct TqBinItem {
    #[key]
    #[auto]
    pub id: Uuid,
    pub shared: bool,
    #[index]
    pub tq_bin_id: Uuid,
    #[belongs_to(key = tq_bin_id, references = id)]
    pub tq_bin: onrush_orm::BelongsTo<TqBin>,
}

/// A crate (owner-scoped) with an action that adds an item to itself as the actor.
#[derive(Clone, toasty::Model, Resource)]
pub struct TqCrate {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub items: onrush_orm::HasMany<TqCrateItem>,
}

fn item_qty_positive(cs: Changeset<TqCrateItem>) -> Changeset<TqCrateItem> {
    if cs.get(TqCrateItem::QTY).is_some_and(|q| q < 1) {
        return cs.add_error(TqCrateItem::QTY, "must be positive");
    }
    cs
}

/// An actor-aware child of `TqCrate`, with a field rule, a hook and a create policy.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = item_qty_positive)]
pub struct TqCrateItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 8)]
    pub sku: String,
    pub qty: i64,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(parent)]
    #[index]
    pub tq_crate_id: Uuid,
    #[belongs_to(key = tq_crate_id, references = id)]
    pub tq_crate: onrush_orm::BelongsTo<TqCrate>,
    /// A writable key to an owner-scoped bin: a cast value must name a bin the actor reads.
    #[index]
    pub tq_bin_id: Option<Uuid>,
    #[belongs_to(key = tq_bin_id, references = id)]
    pub tq_bin: onrush_orm::BelongsTo<Option<TqBin>>,
}

#[actions]
impl TqCrateItem {
    #[policy(create)]
    fn may_create(_actor: &Actor, row: &TqCrateItem) -> Access {
        Access::allow_if(row.sku != "banned")
    }
}

#[actions]
impl TqCrate {
    /// Add an item through the scoped transaction.
    #[action(args(TqCrate::LABEL))]
    async fn add_item(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut items = tx.under::<TqCrate>(self.id).await?;
        let sku = ctx.arg(TqCrate::LABEL)?.unwrap_or_else(|| "ok".to_string());
        items
            .create_with::<TqCrateItem>(
                Changeset::new()
                    .put(TqCrateItem::SKU, sku)
                    .put(TqCrateItem::QTY, 2),
            )
            .await?;
        Ok(Changeset::unchanged())
    }

    /// Add an item whose bin comes from client input (the label carries the bin id).
    #[action(args(TqCrate::LABEL))]
    async fn add_binned(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let bin = ctx.arg(TqCrate::LABEL)?.unwrap_or_default();
        let input: std::collections::BTreeMap<String, String> =
            [("tq_bin_id".to_string(), bin)].into();
        let mut tx = ctx.tx().await;
        let mut items = tx.under::<TqCrate>(self.id).await?;
        items
            .create_with::<TqCrateItem>(
                Changeset::new()
                    .put(TqCrateItem::SKU, "b")
                    .put(TqCrateItem::QTY, 1)
                    .cast(&input, (TqCrateItem::TQ_BIN_ID,)),
            )
            .await?;
        Ok(Changeset::unchanged())
    }

    /// Add an item with qty 0: the hook refuses it.
    #[action]
    async fn add_zero(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut items = tx.under::<TqCrate>(self.id).await?;
        items
            .create_with::<TqCrateItem>(
                Changeset::new()
                    .put(TqCrateItem::SKU, "z")
                    .put(TqCrateItem::QTY, 0),
            )
            .await?;
        Ok(Changeset::unchanged())
    }

    /// Add an item, then fail: the item must roll back.
    #[action]
    async fn add_then_fail(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut items = tx.under::<TqCrate>(self.id).await?;
        items
            .create_with::<TqCrateItem>(
                Changeset::new()
                    .put(TqCrateItem::SKU, "gone")
                    .put(TqCrateItem::QTY, 1),
            )
            .await?;
        Err(Error::internal("boom"))
    }

    /// Put another parent key on the item.
    #[action]
    async fn add_elsewhere(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut items = tx.under::<TqCrate>(self.id).await?;
        items
            .create_with::<TqCrateItem>(
                Changeset::new()
                    .put(TqCrateItem::SKU, "x")
                    .put(TqCrateItem::QTY, 1)
                    .put(TqCrateItem::TQ_CRATE_ID, Uuid::from_u128(7)),
            )
            .await?;
        Ok(Changeset::unchanged())
    }

    /// Add an item without `under`: refused, the parent is unknown.
    #[action]
    async fn add_flat(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        tx.create_with::<TqCrateItem>(
            Changeset::new()
                .put(TqCrateItem::SKU, "x")
                .put(TqCrateItem::QTY, 1),
        )
        .await?;
        Ok(Changeset::unchanged())
    }
}

/// The table names of this file's models, for the PostgreSQL lane to drop.
pub fn tables() -> Vec<&'static str> {
    use onrush_orm::changes::table_key;
    vec![
        table_key::<TqNote>(),
        table_key::<TqGate>(),
        table_key::<TqPlain>(),
        table_key::<TqHooked>(),
        table_key::<TqOrder>(),
        table_key::<TqLine>(),
        table_key::<TqShelf>(),
        table_key::<TqRow>(),
        table_key::<TqSlot>(),
        table_key::<TqRole>(),
        table_key::<TqRolePart>(),
        table_key::<TqPrice>(),
        table_key::<TqPricePart>(),
        table_key::<TqBinItem>(),
        table_key::<TqBin>(),
        table_key::<TqCrate>(),
        table_key::<TqCrateItem>(),
    ]
}

pub fn builder() -> onrush_orm::RepoBuilder {
    Repo::builder()
        .register::<TqNote>()
        .register::<TqGate>()
        .register::<TqPlain>()
        .register::<TqHooked>()
        .register::<TqOrder>()
        .register::<TqLine>()
        .register::<TqShelf>()
        .register::<TqRow>()
        .register::<TqSlot>()
        .register::<TqRole>()
        .register::<TqRolePart>()
        .register::<TqPrice>()
        .register::<TqPricePart>()
        .register::<TqBin>()
        .register::<TqBinItem>()
        .register::<TqCrate>()
        .register::<TqCrateItem>()
}

pub async fn sqlite_repo() -> Repo {
    let repo = builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

pub async fn exercise(repo: &Repo) {
    case_trusted_query_runs_the_whole_builder(repo).await;
    case_trusted_query_sees_the_transactions_own_writes_and_soft_delete(repo).await;
    case_bulk_writes_commit_and_roll_back_with_the_transaction(repo).await;
    case_a_cascading_bulk_delete_in_a_transaction_is_a_savepoint(repo).await;
    case_a_failed_savepoint_undoes_only_its_own_bulk_write(repo).await;
    case_bulk_notices_wait_for_the_commit(repo).await;
    case_delete_unless_last_runs_in_a_transaction(repo).await;
    case_lock_rows(repo).await;
    case_fetch_locked_reads_and_hides(repo).await;
    case_fetch_locked_keeps_relation_parent_and_soft_delete_scopes(repo).await;
    case_a_hooked_resource_refuses_update_all_in_a_transaction(repo).await;
    case_scoped_tx_reads_as_the_actor(repo).await;
    case_scoped_tx_follows_declared_policies(repo).await;
    case_scoped_tx_reaches_children_only_under_their_parent(repo).await;
    case_scoped_tx_walks_a_parent_chain(repo).await;
    case_actions_query_children_in_their_transaction(repo).await;
    case_an_action_creates_a_child_as_the_actor(repo).await;
    case_scoped_tx_terminals_keep_the_scope(repo).await;
    case_scoped_tx_refuses_unscoped_joins(repo).await;
    case_scoped_tx_with_unresolved_claims_fails_loud(repo).await;
    case_bulk_notices_leave_before_after_commit_callbacks(repo).await;
    case_decimal_queries_run_on_the_transaction_and_keep_the_scope(repo).await;
}

async fn clean(repo: &Repo) {
    // Children before parents, so nothing is left to cascade.
    repo.query::<TqCrateItem>().purge_all().await.unwrap();
    repo.query::<TqCrate>().purge_all().await.unwrap();
    repo.query::<TqBinItem>().purge_all().await.unwrap();
    repo.query::<TqBin>().purge_all().await.unwrap();
    repo.query::<TqSlot>().purge_all().await.unwrap();
    repo.query::<TqRolePart>().purge_all().await.unwrap();
    repo.query::<TqPricePart>().purge_all().await.unwrap();
    repo.query::<TqPrice>().purge_all().await.unwrap();
    repo.query::<TqRole>().purge_all().await.unwrap();
    repo.query::<TqRow>().purge_all().await.unwrap();
    repo.query::<TqLine>().purge_all().await.unwrap();
    repo.query::<TqShelf>().purge_all().await.unwrap();
    repo.query::<TqOrder>().purge_all().await.unwrap();
    repo.query::<TqNote>().purge_all().await.unwrap();
    repo.query::<TqGate>().purge_all().await.unwrap();
    repo.query::<TqPlain>().purge_all().await.unwrap();
    repo.query::<TqHooked>().purge_all().await.unwrap();
}

async fn note(repo: &Repo, owner: i64, title: &str, score: i64) -> TqNote {
    repo.create_with::<TqNote>(
        Changeset::new()
            .put(TqNote::TITLE, title)
            .put(TqNote::SCORE, score)
            .put(TqNote::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn plain(repo: &Repo, name: &str, grp: &str, qty: i64) -> TqPlain {
    repo.create_with::<TqPlain>(
        Changeset::new()
            .put(TqPlain::NAME, name)
            .put(TqPlain::GRP, grp)
            .put(TqPlain::QTY, qty),
    )
    .await
    .unwrap()
}

async fn order(repo: &Repo, owner: i64, label: &str) -> TqOrder {
    repo.create_with::<TqOrder>(
        Changeset::new()
            .put(TqOrder::LABEL, label)
            .put(TqOrder::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn line(repo: &Repo, order: &TqOrder, sku: &str, qty: i64) -> TqLine {
    repo.create_with::<TqLine>(
        Changeset::new()
            .put(TqLine::SKU, sku)
            .put(TqLine::QTY, qty)
            .put(TqLine::TQ_ORDER_ID, order.id),
    )
    .await
    .unwrap()
}

fn names(rows: Vec<TqPlain>) -> Vec<String> {
    rows.into_iter().map(|r| r.name).collect()
}

fn titles(rows: Vec<TqNote>) -> Vec<String> {
    rows.into_iter().map(|r| r.title).collect()
}

fn status<T>(result: Result<T>) -> u16 {
    match result {
        Ok(_) => panic!("expected an error, got Ok"),
        Err(e) => e.status_code(),
    }
}

fn message<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error, got Ok"),
        Err(e) => e.to_string(),
    }
}

/// The trusted query has the whole builder: filter, order, windows, preload, aggregates, `first`,
/// `count`, `paginate` and `group_count`, all on the transaction.
pub async fn case_trusted_query_runs_the_whole_builder(repo: &Repo) {
    clean(repo).await;
    let o = order(repo, ALICE, "o").await;
    line(repo, &o, "x", 1).await;
    repo.transaction(async |tx| {
        for (name, grp, qty) in [
            ("a", "g1", 5),
            ("b", "g1", 1),
            ("c", "g2", 9),
            ("d", "g2", 3),
        ] {
            tx.create_with::<TqPlain>(
                Changeset::new()
                    .put(TqPlain::NAME, name)
                    .put(TqPlain::GRP, grp)
                    .put(TqPlain::QTY, qty),
            )
            .await?;
        }
        let big = tx
            .query::<TqPlain>()
            .filter(TqPlain::QTY.gt(2))
            .order_by(TqPlain::QTY, SortDir::Desc)
            .all()
            .await?;
        assert_eq!(names(big), ["c", "a", "d"]);
        let window = tx
            .query::<TqPlain>()
            .order_by(TqPlain::QTY, SortDir::Asc)
            .limit(2)
            .offset(1)
            .all()
            .await?;
        assert_eq!(names(window), ["d", "a"]);
        let first = tx
            .query::<TqPlain>()
            .order_by(TqPlain::QTY, SortDir::Desc)
            .first()
            .await?;
        assert_eq!(first.map(|r| r.name), Some("c".to_string()));
        assert_eq!(tx.query::<TqPlain>().count().await?, 4);
        assert_eq!(
            tx.query::<TqPlain>()
                .filter(TqPlain::GRP.eq("g1"))
                .count()
                .await?,
            2
        );
        assert_eq!(tx.query::<TqPlain>().sum(TqPlain::QTY).await?, Some(18));
        assert_eq!(tx.query::<TqPlain>().min(TqPlain::QTY).await?, Some(1));
        assert_eq!(tx.query::<TqPlain>().max(TqPlain::QTY).await?, Some(9));
        assert!(tx.query::<TqPlain>().avg(TqPlain::QTY).await?.is_some());
        let groups = tx.query::<TqPlain>().group_count(TqPlain::GRP).await?;
        assert_eq!(groups, [("g1".to_string(), 2), ("g2".to_string(), 2)]);
        let page = tx
            .query::<TqPlain>()
            .order_by(TqPlain::QTY, SortDir::Asc)
            .paginate(2, 3)
            .await?;
        assert_eq!((page.total, page.items.len(), page.page), (4, 1, 2));
        assert_eq!(page.items[0].name, "c");
        // A constant-false filter answers without a statement.
        let none = tx
            .query::<TqPlain>()
            .filter(TqPlain::NAME.is_in(Vec::<String>::new()))
            .all()
            .await?;
        assert!(none.is_empty());
        // Preload loads the relation in the same execution.
        let orders = tx.query::<TqOrder>().preload(TqOrder::LINES).all().await?;
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].lines.get().len(), 1);
        // A relation predicate runs as SQL on the transaction.
        let with_lines = tx
            .query::<TqOrder>()
            .filter(TqOrder::LINES.any(TqLine::SKU.eq("x")))
            .count()
            .await?;
        assert_eq!(with_lines, 1);
        Ok(())
    })
    .await
    .unwrap();
}

/// A query on the transaction sees its own uncommitted writes, hides soft-deleted rows by
/// default and shows them with `with_trashed`; the same rows are there after the commit.
pub async fn case_trusted_query_sees_the_transactions_own_writes_and_soft_delete(repo: &Repo) {
    clean(repo).await;
    repo.transaction(async |tx| {
        let a = tx
            .create_with::<TqNote>(
                Changeset::new()
                    .put(TqNote::TITLE, "a")
                    .put(TqNote::OWNER_ID, ALICE),
            )
            .await?;
        tx.create_with::<TqNote>(
            Changeset::new()
                .put(TqNote::TITLE, "b")
                .put(TqNote::OWNER_ID, ALICE),
        )
        .await?;
        assert_eq!(tx.query::<TqNote>().count().await?, 2);
        assert!(tx.destroy::<TqNote>(a.id).await?);
        assert_eq!(tx.query::<TqNote>().count().await?, 1);
        assert_eq!(tx.query::<TqNote>().with_trashed().count().await?, 2);
        assert_eq!(tx.query::<TqNote>().sum(TqNote::SCORE).await?, Some(0));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(repo.query::<TqNote>().count().await.unwrap(), 1);
    assert_eq!(
        repo.query::<TqNote>().with_trashed().count().await.unwrap(),
        2
    );
}

/// `update_all`, `destroy_all` and `purge_all` on the transaction commit with it and roll back
/// with it, and their guards still apply.
pub async fn case_bulk_writes_commit_and_roll_back_with_the_transaction(repo: &Repo) {
    clean(repo).await;
    for (name, qty) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
        plain(repo, name, "g", qty).await;
    }
    let failed = repo
        .transaction(async |tx| {
            let n = tx
                .query::<TqPlain>()
                .filter(TqPlain::QTY.lt(3))
                .update_all(Changeset::new().put(TqPlain::QTY, 100))
                .await?;
            assert_eq!(n, 2);
            // The write is visible to the next statement of the transaction.
            assert_eq!(
                tx.query::<TqPlain>()
                    .filter(TqPlain::QTY.eq(100))
                    .count()
                    .await?,
                2
            );
            let gone = tx
                .query::<TqPlain>()
                .filter(TqPlain::QTY.eq(100))
                .purge_all()
                .await?;
            assert_eq!(gone, 2);
            Err::<(), _>(Error::internal("boom"))
        })
        .await;
    assert_eq!(status(failed), 500);
    let kept = repo
        .query::<TqPlain>()
        .order_by(TqPlain::NAME, SortDir::Asc);
    assert_eq!(
        kept.all()
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.name, r.qty))
            .collect::<Vec<_>>(),
        [
            ("a".to_string(), 1),
            ("b".to_string(), 2),
            ("c".to_string(), 3),
            ("d".to_string(), 4)
        ],
        "a rolled-back transaction leaves every row as it was"
    );
    // Committed this time.
    repo.transaction(async |tx| {
        tx.query::<TqPlain>()
            .filter(TqPlain::QTY.lt(3))
            .update_all(Changeset::new().put(TqPlain::QTY, 100))
            .await?;
        tx.query::<TqPlain>()
            .filter(TqPlain::QTY.eq(4))
            .destroy_all()
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(repo.query::<TqPlain>().count().await.unwrap(), 3);
    assert_eq!(
        repo.query::<TqPlain>()
            .filter(TqPlain::QTY.eq(100))
            .count()
            .await
            .unwrap(),
        2
    );
    // The guards of a bulk write hold on a transaction: no order/limit, and a write value that
    // breaks a field rule is a validation error.
    repo.transaction(async |tx| {
        let shaped = tx
            .query::<TqNote>()
            .limit(1)
            .destroy_all()
            .await
            .expect_err("limit on a bulk write");
        assert_eq!(shaped.status_code(), 500);
        let bad = tx
            .query::<TqNote>()
            .update_all(Changeset::new().put(TqNote::SCORE, -1))
            .await
            .expect_err("min = 0");
        assert!(matches!(bad, Error::Validation(_)), "{bad:?}");
        Ok(())
    })
    .await
    .unwrap();
}

/// A bulk delete of a resource with relations cascades inside the caller's transaction (a
/// savepoint), and the whole cascade rolls back with it.
pub async fn case_a_cascading_bulk_delete_in_a_transaction_is_a_savepoint(repo: &Repo) {
    clean(repo).await;
    let o1 = order(repo, ALICE, "one").await;
    let o2 = order(repo, BOB, "two").await;
    line(repo, &o1, "a", 1).await;
    line(repo, &o1, "b", 1).await;
    line(repo, &o2, "c", 1).await;
    let failed = repo
        .transaction(async |tx| {
            let n = tx
                .query::<TqOrder>()
                .filter(TqOrder::LABEL.eq("one"))
                .destroy_all()
                .await?;
            assert_eq!(n, 1);
            assert_eq!(
                tx.query::<TqLine>().count().await?,
                1,
                "the cascade removed the lines of the deleted order, inside the transaction"
            );
            Err::<(), _>(Error::internal("boom"))
        })
        .await;
    assert_eq!(status(failed), 500);
    assert_eq!(repo.query::<TqOrder>().count().await.unwrap(), 2);
    assert_eq!(repo.query::<TqLine>().count().await.unwrap(), 3);
    repo.transaction(async |tx| {
        tx.query::<TqOrder>()
            .filter(TqOrder::LABEL.eq("one"))
            .destroy_all()
            .await?;
        // A second cascade in the same transaction reuses its machinery.
        tx.query::<TqOrder>()
            .filter(TqOrder::LABEL.eq("two"))
            .purge_all()
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(repo.query::<TqOrder>().count().await.unwrap(), 0);
    assert_eq!(repo.query::<TqLine>().count().await.unwrap(), 0);
}

/// A bulk write that fails inside a savepoint of the transaction undoes only itself.
pub async fn case_a_failed_savepoint_undoes_only_its_own_bulk_write(repo: &Repo) {
    clean(repo).await;
    plain(repo, "a", "g", 1).await;
    plain(repo, "b", "g", 2).await;
    repo.transaction(async |tx| {
        tx.query::<TqPlain>()
            .filter(TqPlain::NAME.eq("a"))
            .destroy_all()
            .await?;
        let inner = tx
            .transaction(async |inner| {
                inner.query::<TqPlain>().destroy_all().await?;
                Err::<(), _>(Error::internal("inner"))
            })
            .await;
        assert!(inner.is_err());
        // `a` is still gone (outer write), `b` is back (inner rolled back).
        let left = tx.query::<TqPlain>().all().await?;
        assert_eq!(names(left), ["b"]);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(repo.query::<TqPlain>().count().await.unwrap(), 1);
}

/// The change notices of a bulk write on a transaction leave after the commit, never on a
/// rollback, and a rolled-back savepoint drops its own.
pub async fn case_bulk_notices_wait_for_the_commit(repo: &Repo) {
    clean(repo).await;
    let a = plain(repo, "a", "g", 1).await;
    let b = plain(repo, "b", "g", 2).await;
    let log = ChangeLog::attach_repo(repo);
    let failed = repo
        .transaction(async |tx| {
            tx.query::<TqPlain>()
                .update_all(Changeset::new().put(TqPlain::QTY, 7))
                .await?;
            Err::<(), _>(Error::internal("boom"))
        })
        .await;
    assert_eq!(status(failed), 500);
    log.assert_nothing();
    repo.transaction(async |tx| {
        tx.query::<TqPlain>()
            .filter(TqPlain::NAME.eq("a"))
            .update_all(Changeset::new().put(TqPlain::QTY, 7))
            .await?;
        let _ = tx
            .transaction(async |inner| {
                inner
                    .query::<TqPlain>()
                    .filter(TqPlain::NAME.eq("b"))
                    .destroy_all()
                    .await?;
                Err::<(), _>(Error::internal("inner"))
            })
            .await;
        tx.query::<TqPlain>()
            .filter(TqPlain::NAME.eq("b"))
            .purge_all()
            .await?;
        assert!(
            log.notices().is_empty(),
            "no notice leaves before the commit"
        );
        Ok(())
    })
    .await
    .unwrap();
    let updated = log.assert_emitted::<TqPlain>(ChangeKind::Updated);
    assert_eq!(updated.notices().len(), 1);
    assert_eq!(
        updated.notices()[0].ids,
        vec![onrush_orm::AnyId::Uuid(a.id)]
    );
    let purged = log.assert_emitted::<TqPlain>(ChangeKind::Purged);
    assert_eq!(purged.notices().len(), 1);
    assert_eq!(purged.notices()[0].ids, vec![onrush_orm::AnyId::Uuid(b.id)]);
    assert_eq!(
        log.for_resource::<TqPlain>().len(),
        2,
        "the rolled-back savepoint sent nothing: {:?}",
        log.notices()
    );
}

/// The guarded single-row delete runs in the caller's transaction as a savepoint.
pub async fn case_delete_unless_last_runs_in_a_transaction(repo: &Repo) {
    clean(repo).await;
    let a = plain(repo, "a", "g", 1).await;
    let b = plain(repo, "b", "g", 2).await;
    let key = |id: Uuid| {
        onrush_orm::FilterNode::Cmp(onrush_orm::FilterSpec {
            field: "id",
            op: onrush_orm::FilterOp::Eq,
            value: id.into(),
        })
    };
    repo.transaction(async |tx| {
        let first = tx
            .query::<TqPlain>()
            .filter_dyn(key(a.id))
            .delete_unless_last(SiblingGuard::Require, "grp")
            .await?;
        assert_eq!(first, 1);
        let last = tx
            .query::<TqPlain>()
            .filter_dyn(key(b.id))
            .delete_unless_last(SiblingGuard::Require, "grp")
            .await?;
        assert_eq!(last, 0, "the last sibling stays");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(repo.query::<TqPlain>().count().await.unwrap(), 1);
}

/// `lock_rows` counts the matching rows on a transaction and is an error on the pool.
pub async fn case_lock_rows(repo: &Repo) {
    clean(repo).await;
    plain(repo, "a", "g", 1).await;
    plain(repo, "b", "g", 2).await;
    plain(repo, "c", "h", 3).await;
    let pool = repo.query::<TqPlain>().lock_rows().await;
    assert!(message(pool).contains("needs a transaction"));
    repo.transaction(async |tx| {
        let n = tx
            .query::<TqPlain>()
            .filter(TqPlain::GRP.eq("g"))
            .lock_rows()
            .await?;
        assert_eq!(n, 2);
        let windowed = tx.query::<TqPlain>().limit(1).lock_rows().await;
        assert_eq!(status(windowed), 500);
        let none = tx
            .query::<TqPlain>()
            .filter(TqPlain::GRP.eq("zzz"))
            .lock_rows()
            .await?;
        assert_eq!(none, 0);
        Ok(())
    })
    .await
    .unwrap();
}

/// `fetch_locked` reads the row after it locks it. A missing row is `None`, and `lock_row` on it
/// is `Ok`. The scoped form hides a row the actor cannot read and locks nothing for it.
pub async fn case_fetch_locked_reads_and_hides(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "p", "g", 4).await;
    let a1 = note(repo, ALICE, "a1", 3).await;
    let b1 = note(repo, BOB, "b1", 5).await;
    let missing = Uuid::now_v7();
    repo.transaction(async |tx| {
        let got = tx.fetch_locked::<TqPlain>(p.id).await?.expect("row");
        assert_eq!((got.name.as_str(), got.qty), ("p", 4));
        assert!(tx.fetch_locked::<TqPlain>(missing).await?.is_none());
        // A missing row locks nothing and is no error.
        tx.lock_row::<TqPlain>(missing).await?;
        // The trusted form ignores the actor scope.
        assert!(tx.fetch_locked::<TqNote>(b1.id).await?.is_some());
        {
            let mut alice = tx.as_actor(Actor::user(ALICE));
            assert!(alice.fetch_locked::<TqNote>(a1.id).await?.is_some());
            assert!(alice.fetch_locked::<TqNote>(b1.id).await?.is_none());
            assert!(alice.fetch_locked::<TqNote>(missing).await?.is_none());
            // A resource that is not actor-aware is refused for an actor, as `fetch` is.
            assert_eq!(status(alice.fetch_locked::<TqPlain>(p.id).await), 403);
        }
        let mut system = tx.as_actor(Actor::System);
        assert!(system.fetch_locked::<TqNote>(b1.id).await?.is_some());
        Ok(())
    })
    .await
    .unwrap();
}

async fn bin(repo: &Repo, owner: i64, label: &str, shared: Option<bool>) -> TqBin {
    let bin = repo
        .create_with::<TqBin>(
            Changeset::new()
                .put(TqBin::LABEL, label)
                .put(TqBin::STOCK, 1)
                .put(TqBin::OWNER_ID, owner),
        )
        .await
        .unwrap();
    if let Some(shared) = shared {
        repo.create_with::<TqBinItem>(
            Changeset::new()
                .put(TqBinItem::SHARED, shared)
                .put(TqBinItem::TQ_BIN_ID, bin.id),
        )
        .await
        .unwrap();
    }
    bin
}

/// The scoped `fetch_locked` carries every part of the read scope into its locking query: a
/// policy with a relation predicate (`EXISTS` under `FOR UPDATE` on PostgreSQL), the parent of
/// an `under` handle, up a parent chain, and the soft-delete default.
pub async fn case_fetch_locked_keeps_relation_parent_and_soft_delete_scopes(repo: &Repo) {
    clean(repo).await;
    let mine = bin(repo, ALICE, "mine", None).await;
    let shared = bin(repo, BOB, "shared", Some(true)).await;
    let private = bin(repo, BOB, "private", Some(false)).await;
    let o1 = order(repo, ALICE, "o1").await;
    let o2 = order(repo, ALICE, "o2").await;
    let l1 = line(repo, &o1, "x", 1).await;
    let l2 = line(repo, &o2, "y", 1).await;
    let shelf = repo
        .create_with::<TqShelf>(
            Changeset::new()
                .put(TqShelf::NAME, "s")
                .put(TqShelf::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    let row = repo
        .create_with::<TqRow>(
            Changeset::new()
                .put(TqRow::NAME, "r")
                .put(TqRow::TQ_SHELF_ID, shelf.id),
        )
        .await
        .unwrap();
    let slot = repo
        .create_with::<TqSlot>(
            Changeset::new()
                .put(TqSlot::NAME, "t")
                .put(TqSlot::TQ_ROW_ID, row.id),
        )
        .await
        .unwrap();
    let gone = note(repo, ALICE, "gone", 1).await;
    repo.destroy::<TqNote>(gone.id).await.unwrap();

    repo.transaction(async |tx| {
        let mut alice = tx.as_actor(Actor::user(ALICE));
        // The read rule: own, or a bin with a shared item (an `EXISTS` subquery).
        assert!(alice.fetch_locked::<TqBin>(mine.id).await?.is_some());
        assert!(alice.fetch_locked::<TqBin>(shared.id).await?.is_some());
        assert!(alice.fetch_locked::<TqBin>(private.id).await?.is_none());
        // A parent-scoped child: only under its own parent.
        {
            let mut lines = alice.under::<TqOrder>(o1.id).await?;
            assert!(lines.fetch_locked::<TqLine>(l1.id).await?.is_some());
            assert!(lines.fetch_locked::<TqLine>(l2.id).await?.is_none());
        }
        assert_eq!(status(alice.fetch_locked::<TqLine>(l1.id).await), 500);
        // A parent chain: shelf -> row -> slot.
        {
            let mut rows = alice.under::<TqShelf>(shelf.id).await?;
            let mut slots = rows.under::<TqRow>(row.id).await?;
            assert!(slots.fetch_locked::<TqSlot>(slot.id).await?.is_some());
        }
        // A soft-deleted row is `None` in both forms.
        assert!(alice.fetch_locked::<TqNote>(gone.id).await?.is_none());
        drop(alice);
        assert!(tx.fetch_locked::<TqNote>(gone.id).await?.is_none());
        // Bob reads only his own bins plus the shared one.
        let mut bob = tx.as_actor(Actor::user(BOB));
        assert!(bob.fetch_locked::<TqBin>(mine.id).await?.is_none());
        assert!(bob.fetch_locked::<TqBin>(private.id).await?.is_some());
        Ok(())
    })
    .await
    .unwrap();
}

/// PostgreSQL only: a scoped `fetch_locked` that waits for a writer re-checks the scope. The
/// writer soft-deletes the row, so the waiting call reads `None`.
pub async fn case_scoped_fetch_locked_rechecks_after_the_wait(repo: &Repo) {
    clean(repo).await;
    let n = note(repo, ALICE, "n", 1).await;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let first = tokio::spawn({
        let repo = repo.clone();
        async move {
            repo.transaction(async |tx| {
                tx.lock_row::<TqNote>(n.id).await?;
                let _ = ready_tx.send(());
                tokio::time::sleep(Duration::from_millis(400)).await;
                tx.destroy::<TqNote>(n.id).await?;
                Ok(())
            })
            .await
        }
    });
    ready_rx.await.unwrap();
    let started = Instant::now();
    let seen = repo
        .transaction(async |tx| {
            tx.as_actor(Actor::user(ALICE))
                .fetch_locked::<TqNote>(n.id)
                .await
        })
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(250), "it waited");
    assert!(
        seen.is_none(),
        "the row left the scope while the call waited"
    );
    first.await.unwrap().unwrap();

    // A row that the actor cannot read is never locked, so its lock does not hold the actor back
    // (a trusted lock first would wait here, and show that the row exists).
    let bobs = note(repo, BOB, "b", 1).await;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn({
        let repo = repo.clone();
        async move {
            repo.transaction(async |tx| {
                tx.lock_row::<TqNote>(bobs.id).await?;
                let _ = ready_tx.send(());
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(())
            })
            .await
        }
    });
    ready_rx.await.unwrap();
    let started = Instant::now();
    let hidden = repo
        .transaction(async |tx| {
            tx.as_actor(Actor::user(ALICE))
                .fetch_locked::<TqNote>(bobs.id)
                .await
        })
        .await
        .unwrap();
    assert!(hidden.is_none());
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "a hidden row must not make the actor wait: {:?}",
        started.elapsed()
    );
    holder.await.unwrap().unwrap();
}

/// PostgreSQL only: two transactions that lock two rows in opposite orders deadlock. PostgreSQL
/// ends one of them, and onrush answers a retryable `503`. The other commits.
pub async fn case_opposite_lock_orders_end_one_transaction_with_a_503(repo: &Repo) {
    clean(repo).await;
    let a = plain(repo, "a", "g", 1).await;
    let b = plain(repo, "b", "g", 1).await;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let run = |first: Uuid, second: Uuid| {
        let repo = repo.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                tx.fetch_locked::<TqPlain>(first).await?;
                barrier.wait().await;
                tx.fetch_locked::<TqPlain>(second).await?;
                Ok(())
            })
            .await
        })
    };
    let (x, y) = (run(a.id, b.id), run(b.id, a.id));
    let results = [x.await.unwrap(), y.await.unwrap()];
    let codes: Vec<u16> = results
        .iter()
        .filter_map(|r| r.as_ref().err().map(|e| e.status_code()))
        .collect();
    assert_eq!(codes, vec![503], "{results:?}");

    // One `lock_rows` call locks in key order, so the same two rows never deadlock.
    let run_sorted = || {
        let repo = repo.clone();
        let ids = vec![a.id, b.id];
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                tx.query::<TqPlain>()
                    .filter(TqPlain::ID.is_in(ids))
                    .lock_rows()
                    .await
            })
            .await
        })
    };
    let (x, y) = (run_sorted(), run_sorted());
    assert_eq!(x.await.unwrap().unwrap(), 2);
    assert_eq!(y.await.unwrap().unwrap(), 2);
}

/// PostgreSQL only: under `REPEATABLE READ`, a row that another transaction changed after the
/// snapshot fails the lock with a retryable `503`, never a stale read.
pub async fn case_a_repeatable_read_lock_on_a_changed_row_is_a_503(repo: &Repo) {
    use onrush_orm::{IsolationLevel, TxOptions};
    clean(repo).await;
    let p = plain(repo, "p", "g", 5).await;
    let (snap_tx, snap_rx) = tokio::sync::oneshot::channel::<()>();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let reader = tokio::spawn({
        let repo = repo.clone();
        async move {
            let options = TxOptions {
                isolation: Some(IsolationLevel::RepeatableRead),
                ..TxOptions::default()
            };
            repo.transaction_with(options, async |tx| {
                // The first statement takes the snapshot.
                tx.count::<TqPlain>().await?;
                let _ = snap_tx.send(());
                let _ = go_rx.await;
                tx.fetch_locked::<TqPlain>(p.id).await
            })
            .await
        }
    });
    snap_rx.await.unwrap();
    repo.update_with::<TqPlain>(p.id, Changeset::new().put(TqPlain::QTY, 4))
        .await
        .unwrap();
    go_tx.send(()).unwrap();
    let locked = reader.await.unwrap();
    assert_eq!(locked.map(|_| ()).unwrap_err().status_code(), 503);
}

/// PostgreSQL only: two sales of the last unit. Each transaction decides on the stock it reads,
/// so the read must follow the lock. With `fetch_locked` exactly one sale wins; with a plain
/// `fetch` both would (the oversell trap).
pub async fn case_fetch_locked_stops_an_oversell(repo: &Repo) {
    clean(repo).await;
    let p = plain(repo, "last", "g", 1).await;
    let n = note(repo, ALICE, "n", 1).await;
    let sell_plain = |repo: Repo| {
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                let Some(row) = tx.fetch_locked::<TqPlain>(p.id).await? else {
                    return Ok(false);
                };
                if row.qty < 1 {
                    return Ok(false);
                }
                // Hold the decision open, so the other sale reads while this one decides.
                tokio::time::sleep(Duration::from_millis(300)).await;
                tx.update_with::<TqPlain>(p.id, Changeset::new().put(TqPlain::QTY, row.qty - 1))
                    .await?;
                Ok(true)
            })
            .await
            .unwrap()
        })
    };
    let (a, b) = (sell_plain(repo.clone()), sell_plain(repo.clone()));
    let wins = [a.await.unwrap(), b.await.unwrap()];
    assert_eq!(wins.iter().filter(|w| **w).count(), 1, "{wins:?}");
    assert_eq!(repo.fetch::<TqPlain>(p.id).await.unwrap().unwrap().qty, 0);

    // The scoped form locks the same way.
    let sell_scoped = |repo: Repo| {
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                let found = tx
                    .as_actor(Actor::user(ALICE))
                    .fetch_locked::<TqNote>(n.id)
                    .await?;
                let Some(row) = found else {
                    return Ok(false);
                };
                if row.score < 1 {
                    return Ok(false);
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                tx.update_with::<TqNote>(n.id, Changeset::new().put(TqNote::SCORE, row.score - 1))
                    .await?;
                Ok(true)
            })
            .await
            .unwrap()
        })
    };
    let (a, b) = (sell_scoped(repo.clone()), sell_scoped(repo.clone()));
    let wins = [a.await.unwrap(), b.await.unwrap()];
    assert_eq!(wins.iter().filter(|w| **w).count(), 1, "{wins:?}");
    assert_eq!(repo.fetch::<TqNote>(n.id).await.unwrap().unwrap().score, 0);
}

/// PostgreSQL only: a row locked by `lock_rows` holds a second transaction back until the first
/// ends.
pub async fn case_lock_rows_blocks_a_second_transaction(repo: &Repo) {
    clean(repo).await;
    plain(repo, "a", "g", 1).await;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let first = tokio::spawn({
        let repo = repo.clone();
        async move {
            repo.transaction(async |tx| {
                tx.query::<TqPlain>().lock_rows().await?;
                let _ = ready_tx.send(());
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(())
            })
            .await
        }
    });
    ready_rx.await.unwrap();
    let started = Instant::now();
    let second = tokio::spawn({
        let repo = repo.clone();
        async move {
            repo.transaction(async |tx| tx.query::<TqPlain>().lock_rows().await)
                .await
        }
    });
    let locked = second.await.unwrap().unwrap();
    assert_eq!(locked, 1);
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "the second lock waited for the first transaction: {:?}",
        started.elapsed()
    );
    first.await.unwrap().unwrap();
}

/// `update_all` on a hooked resource is refused on a transaction too; the skipping variant works.
pub async fn case_a_hooked_resource_refuses_update_all_in_a_transaction(repo: &Repo) {
    clean(repo).await;
    repo.create_with::<TqHooked>(Changeset::new().put(TqHooked::QTY, 1))
        .await
        .unwrap();
    repo.transaction(async |tx| {
        let refused = tx
            .query::<TqHooked>()
            .update_all(Changeset::new().put(TqHooked::QTY, 5))
            .await;
        assert!(message(refused).contains("validation hook"));
        let done = tx
            .query::<TqHooked>()
            .update_all_skipping_hook(Changeset::new().put(TqHooked::QTY, 5))
            .await?;
        assert_eq!(done, 1);
        Ok(())
    })
    .await
    .unwrap();
}

/// `tx.as_actor(..)` reads exactly what `repo.as_actor(..)` reads, and refuses what it refuses.
pub async fn case_scoped_tx_reads_as_the_actor(repo: &Repo) {
    clean(repo).await;
    let a1 = note(repo, ALICE, "a1", 3).await;
    note(repo, ALICE, "a2", 7).await;
    let b1 = note(repo, BOB, "b1", 5).await;
    plain(repo, "p", "g", 1).await;
    let alice = Actor::user(ALICE);
    let outside = titles(
        repo.as_actor(alice)
            .query::<TqNote>()
            .unwrap()
            .order_by(TqNote::TITLE, SortDir::Asc)
            .all()
            .await
            .unwrap(),
    );
    assert_eq!(outside, ["a1", "a2"]);
    repo.transaction(async |tx| {
        {
            let mut scoped = tx.as_actor(alice);
            let inside = titles(
                scoped
                    .query::<TqNote>()?
                    .order_by(TqNote::TITLE, SortDir::Asc)
                    .all()
                    .await?,
            );
            assert_eq!(inside, outside);
            assert_eq!(scoped.count::<TqNote>().await?, 2);
            assert_eq!(scoped.list::<TqNote>().await?.len(), 2);
            assert!(scoped.fetch::<TqNote>(a1.id).await?.is_some());
            assert!(
                scoped.fetch::<TqNote>(b1.id).await?.is_none(),
                "another owner's row is hidden, never forbidden"
            );
            assert_eq!(status(scoped.fetch_or_404::<TqNote>(b1.id).await), 404);
            assert_eq!(
                scoped.query::<TqNote>()?.sum(TqNote::SCORE).await?,
                Some(10)
            );
            let page = scoped
                .query::<TqNote>()?
                .order_by(TqNote::TITLE, SortDir::Asc)
                .paginate(1, 1)
                .await?;
            assert_eq!((page.total, page.items.len()), (2, 1));
            // A filter cannot widen the scope: bob's row is still not there.
            let widened = scoped
                .query::<TqNote>()?
                .filter(TqNote::TITLE.eq("b1"))
                .count()
                .await?;
            assert_eq!(widened, 0);
            // `with_trashed` only shows trashed rows inside the scope.
            assert_eq!(scoped.query::<TqNote>()?.with_trashed().count().await?, 2);
            // Refusals: not actor-aware (403), anonymous (401).
            assert_eq!(status(scoped.query::<TqPlain>().map(|_| ())), 403);
            assert_eq!(status(scoped.list::<TqPlain>().await), 403);
        }
        assert_eq!(
            status(tx.as_actor(Actor::Anonymous).query::<TqNote>().map(|_| ())),
            401
        );
        // The bulk writes of a scoped query stay inside the scope: bob's row is untouched.
        let done = tx
            .as_actor(alice)
            .query::<TqNote>()?
            .update_all(Changeset::new().put(TqNote::DONE, true))
            .await?;
        assert_eq!(done, 2);
        assert_eq!(
            tx.query::<TqNote>()
                .filter(TqNote::DONE.eq(true))
                .count()
                .await?,
            2
        );
        // The owner cannot be reassigned through a scoped bulk write.
        let moved = tx
            .as_actor(alice)
            .query::<TqNote>()?
            .update_all(Changeset::new().put(TqNote::OWNER_ID, BOB))
            .await;
        assert_eq!(status(moved), 403);
        // `System` is unscoped, on a not actor-aware resource too.
        {
            let mut system = tx.as_actor(Actor::System);
            assert_eq!(system.query::<TqNote>()?.count().await?, 3);
            assert_eq!(system.query::<TqPlain>()?.count().await?, 1);
        }
        // A scoped destroy hides the other owner's row from the write.
        let gone = tx.as_actor(alice).query::<TqNote>()?.destroy_all().await?;
        assert_eq!(gone, 2);
        assert_eq!(tx.query::<TqNote>().count().await?, 1);
        Ok(())
    })
    .await
    .unwrap();
}

/// A declared `#[policy]` scopes the reads of a scoped transaction and the `WHERE` of its bulk
/// writes; a per-record `Access` policy refuses a bulk write, as on an `ActorRepo`.
pub async fn case_scoped_tx_follows_declared_policies(repo: &Repo) {
    clean(repo).await;
    let mine = repo
        .create_with::<TqGate>(
            Changeset::new()
                .put(TqGate::LABEL, "mine")
                .put(TqGate::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    repo.create_with::<TqGate>(
        Changeset::new()
            .put(TqGate::LABEL, "shared")
            .put(TqGate::PUBLIC, true)
            .put(TqGate::OWNER_ID, BOB),
    )
    .await
    .unwrap();
    repo.create_with::<TqGate>(
        Changeset::new()
            .put(TqGate::LABEL, "secret")
            .put(TqGate::OWNER_ID, BOB),
    )
    .await
    .unwrap();
    let alice = Actor::user(ALICE);
    let outside = repo
        .as_actor(alice)
        .query::<TqGate>()
        .unwrap()
        .count()
        .await
        .unwrap();
    assert_eq!(outside, 2);
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(alice);
        assert_eq!(scoped.query::<TqGate>()?.count().await?, 2);
        assert!(scoped.fetch::<TqGate>(mine.id).await?.is_some());
        // Alice reads the public row but the update rule is `owned_by`: only hers is written.
        let written = scoped
            .query::<TqGate>()?
            .update_all(Changeset::new().put(TqGate::LABEL, "renamed"))
            .await?;
        assert_eq!(written, 1);
        // The destroy rule is a per-record `Access` fn: a bulk destroy cannot run it.
        let refused = scoped.query::<TqGate>()?.destroy_all().await;
        assert_eq!(status(refused), 403);
        Ok(())
    })
    .await
    .unwrap();
    let by_repo = repo
        .as_actor(alice)
        .query::<TqGate>()
        .unwrap()
        .destroy_all()
        .await;
    assert_eq!(status(by_repo), 403, "the same refusal on the repo");
}

/// A `#[rush(parent)]` child is reached only through `under`: the parent is read through the
/// actor's scope, and every read and bulk write is narrowed to it.
pub async fn case_scoped_tx_reaches_children_only_under_their_parent(repo: &Repo) {
    clean(repo).await;
    let o1 = order(repo, ALICE, "one").await;
    let o2 = order(repo, BOB, "two").await;
    let l1 = line(repo, &o1, "a", 1).await;
    line(repo, &o1, "b", 2).await;
    let l3 = line(repo, &o2, "c", 3).await;
    let alice = Actor::user(ALICE);
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(alice);
        // Directly: refused, and the message names the way in.
        let direct = message(scoped.query::<TqLine>().map(|_| ()));
        assert!(direct.contains("under::<TqOrder>"), "{direct}");
        assert!(direct.contains("tx.as_actor"), "{direct}");
        assert_eq!(status(scoped.list::<TqLine>().await), 500);
        // A hidden parent is a 404, so is a missing one.
        assert_eq!(
            status(scoped.under::<TqOrder>(o2.id).await.map(|_| ())),
            404
        );
        assert_eq!(
            status(scoped.under::<TqOrder>(Uuid::new_v4()).await.map(|_| ())),
            404
        );
        {
            let mut lines = scoped.under::<TqOrder>(o1.id).await?;
            assert_eq!(lines.query::<TqLine>()?.count().await?, 2);
            assert_eq!(lines.list::<TqLine>().await?.len(), 2);
            assert!(lines.fetch::<TqLine>(l1.id).await?.is_some());
            assert!(
                lines.fetch::<TqLine>(l3.id).await?.is_none(),
                "the child of another order is absent"
            );
            assert_eq!(
                lines.query::<TqLine>()?.sum(TqLine::QTY).await?,
                Some(3),
                "aggregates carry the parent match"
            );
            // Filters cannot widen it.
            let widened = lines
                .query::<TqLine>()?
                .filter(TqLine::SKU.eq("c"))
                .count()
                .await?;
            assert_eq!(widened, 0);
            // A bulk write cannot move a child to another parent.
            let moved = lines
                .query::<TqLine>()?
                .update_all(Changeset::new().put(TqLine::TQ_ORDER_ID, o2.id))
                .await;
            assert_eq!(status(moved), 403);
            let bumped = lines
                .query::<TqLine>()?
                .update_all(Changeset::new().put(TqLine::QTY, 9))
                .await?;
            assert_eq!(bumped, 2);
        }
        // The narrowing ends with the borrowed handle: the parent handle is refused again.
        assert_eq!(status(scoped.query::<TqLine>().map(|_| ())), 500);
        // Narrowed bulk destroy touches the order's lines only.
        let gone = scoped
            .under::<TqOrder>(o1.id)
            .await?
            .query::<TqLine>()?
            .destroy_all()
            .await?;
        assert_eq!(gone, 2);
        drop(scoped);
        assert_eq!(tx.query::<TqLine>().count().await?, 1);
        // `System` is unscoped.
        assert_eq!(
            tx.as_actor(Actor::System)
                .query::<TqLine>()?
                .count()
                .await?,
            1
        );
        Err::<(), _>(Error::internal("roll back"))
    })
    .await
    .unwrap_err();
    // The same rows through the repo handle.
    let outside = repo
        .as_actor(alice)
        .under::<TqOrder>(o1.id)
        .await
        .unwrap()
        .query::<TqLine>()
        .unwrap()
        .count()
        .await
        .unwrap();
    assert_eq!(outside, 2, "the rollback restored the lines");
}

/// The parent of a child can itself be a child: `under` walks the chain up and a hidden
/// grandparent hides the whole branch.
pub async fn case_scoped_tx_walks_a_parent_chain(repo: &Repo) {
    clean(repo).await;
    let mk_shelf = |owner: i64, name: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<TqShelf>(
                Changeset::new()
                    .put(TqShelf::NAME, name)
                    .put(TqShelf::OWNER_ID, owner),
            )
            .await
            .unwrap()
        }
    };
    let s1 = mk_shelf(ALICE, "s1").await;
    let s2 = mk_shelf(BOB, "s2").await;
    let mk_row = |shelf: &TqShelf, name: &'static str| {
        let repo = repo.clone();
        let id = shelf.id;
        async move {
            repo.create_with::<TqRow>(
                Changeset::new()
                    .put(TqRow::NAME, name)
                    .put(TqRow::TQ_SHELF_ID, id),
            )
            .await
            .unwrap()
        }
    };
    let r1 = mk_row(&s1, "r1").await;
    let r2 = mk_row(&s2, "r2").await;
    for (row, name) in [(&r1, "t1"), (&r2, "t2")] {
        repo.create_with::<TqSlot>(
            Changeset::new()
                .put(TqSlot::NAME, name)
                .put(TqSlot::TQ_ROW_ID, row.id),
        )
        .await
        .unwrap();
    }
    let alice = Actor::user(ALICE);
    // The repo handle's answer is the reference.
    assert_eq!(
        status(repo.as_actor(alice).under::<TqRow>(r2.id).await.map(|_| ())),
        404
    );
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(alice);
        assert_eq!(status(scoped.under::<TqRow>(r2.id).await.map(|_| ())), 404);
        let mut slots = scoped.under::<TqRow>(r1.id).await?;
        let found = slots.query::<TqSlot>()?.all().await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "t1");
        Ok(())
    })
    .await
    .unwrap();
}

/// A typed action reads and writes the children of its row in its own transaction: trusted
/// through `unscoped_tx`, scoped through `ctx.tx().under(..)`, and a failure rolls the bulk
/// write back.
pub async fn case_actions_query_children_in_their_transaction(repo: &Repo) {
    clean(repo).await;
    let o = order(repo, ALICE, "one").await;
    let other = order(repo, BOB, "two").await;
    line(repo, &o, "a", 1).await;
    line(repo, &o, "b", 1).await;
    line(repo, &other, "c", 1).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let counted = alice
        .run(TqOrder::ACTION_COUNT_TRUSTED, o.id)
        .await
        .unwrap();
    assert_eq!(
        counted.line_count, 2,
        "only this order's lines, by a filter"
    );
    let counted = alice.run(TqOrder::ACTION_COUNT_SCOPED, o.id).await.unwrap();
    assert_eq!(counted.line_count, 2);
    // Without `under` the child is refused inside an action too.
    let flat = alice.run(TqOrder::ACTION_FLAT, o.id).await;
    assert!(message(flat).contains("under::<TqOrder>"));
    // A failing action rolls its scoped bulk write back.
    let failed = alice.run(TqOrder::ACTION_VOID_THEN_FAIL, o.id).await;
    assert_eq!(status(failed), 500);
    assert_eq!(repo.query::<TqLine>().count().await.unwrap(), 3);
    // A passing one commits it: this order's lines go, the other order's stay.
    let voided = alice.run(TqOrder::ACTION_VOID, o.id).await.unwrap();
    assert_eq!(voided.line_count, 0);
    assert_eq!(repo.query::<TqLine>().count().await.unwrap(), 1);
    // Bob does not reach alice's order at all.
    let bob = repo.as_actor(Actor::user(BOB));
    assert_eq!(status(bob.run(TqOrder::ACTION_VOID, o.id).await), 404);
}

/// `ctx.tx().under::<P>(id).create_with(..)` creates a child as the actor, in the transaction of
/// the action: it stamps the parent key and the owner, runs the hook and the create policy, and
/// rolls back with the action.
pub async fn case_an_action_creates_a_child_as_the_actor(repo: &Repo) {
    clean(repo).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let c = alice
        .create_with::<TqCrate>(Changeset::new().put(TqCrate::LABEL, "c"))
        .await
        .unwrap();
    alice
        .run_with_args(
            TqCrate::ACTION_ADD_ITEM,
            c.id,
            &[("label".to_string(), "ok".to_string())].into(),
        )
        .await
        .unwrap();
    let items = repo.list::<TqCrateItem>().await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].tq_crate_id, c.id, "the parent key is stamped");
    assert_eq!(items[0].owner_id, ALICE, "the owner is stamped");

    // The create policy judges the inserted row, and a refusal is a 403.
    let banned = alice
        .run_with_args(
            TqCrate::ACTION_ADD_ITEM,
            c.id,
            &[("label".to_string(), "banned".to_string())].into(),
        )
        .await;
    assert_eq!(status(banned), 403);
    // The field rule (`max_length`) runs: a 422.
    let long = alice
        .run_with_args(
            TqCrate::ACTION_ADD_ITEM,
            c.id,
            &[("label".to_string(), "far too long".to_string())].into(),
        )
        .await;
    assert_eq!(status(long), 422);
    // The hook runs.
    assert_eq!(status(alice.run(TqCrate::ACTION_ADD_ZERO, c.id).await), 422);
    // Another parent key is refused.
    assert_eq!(
        status(alice.run(TqCrate::ACTION_ADD_ELSEWHERE, c.id).await),
        403
    );
    // Without `under` a child has no parent: refused.
    let flat = alice.run(TqCrate::ACTION_ADD_FLAT, c.id).await;
    assert_eq!(status(flat), 500);
    // A later failure of the action takes the item with it.
    assert_eq!(
        status(alice.run(TqCrate::ACTION_ADD_THEN_FAIL, c.id).await),
        500
    );
    assert_eq!(repo.count::<TqCrateItem>().await.unwrap(), 1);
    // A bin key from client input must name a bin that the actor reads: bob's is not a choice.
    let bobs_bin = bin(repo, BOB, "bobs", None).await;
    let foreign = alice
        .run_with_args(
            TqCrate::ACTION_ADD_BINNED,
            c.id,
            &[("label".to_string(), bobs_bin.id.to_string())].into(),
        )
        .await;
    match foreign {
        Err(Error::Validation(errors)) => {
            assert!(
                errors
                    .get(&TqCrateItem::TQ_BIN_ID)
                    .is_some_and(|ms| ms.iter().any(|m| m == "is not a valid choice")),
                "{errors:?}"
            );
        }
        other => panic!("expected a 422 on tq_bin_id, got {:?}", other.map(|_| ())),
    }
    let own_bin = bin(repo, ALICE, "mine", None).await;
    alice
        .run_with_args(
            TqCrate::ACTION_ADD_BINNED,
            c.id,
            &[("label".to_string(), own_bin.id.to_string())].into(),
        )
        .await
        .unwrap();
    assert_eq!(repo.count::<TqCrateItem>().await.unwrap(), 2);
    // Bob cannot reach alice's crate.
    let bob = repo.as_actor(Actor::user(BOB));
    let bob_run = bob
        .run_with_args(
            TqCrate::ACTION_ADD_ITEM,
            c.id,
            &[("label".to_string(), "ok".to_string())].into(),
        )
        .await;
    assert_eq!(status(bob_run), 404);
    assert_eq!(repo.count::<TqCrateItem>().await.unwrap(), 2);
}

/// Every terminal of a scoped query keeps the read scope, the soft-delete default and the parent
/// match: `first`, the aggregates, `group_count`, `with_trashed` and `lock_rows`.
pub async fn case_scoped_tx_terminals_keep_the_scope(repo: &Repo) {
    clean(repo).await;
    let a1 = note(repo, ALICE, "a1", 3).await;
    note(repo, ALICE, "a2", 7).await;
    note(repo, BOB, "b1", 100).await;
    let b2 = note(repo, BOB, "b2", 200).await;
    repo.destroy::<TqNote>(a1.id).await.unwrap();
    repo.destroy::<TqNote>(b2.id).await.unwrap();
    let o1 = order(repo, ALICE, "one").await;
    let o2 = order(repo, ALICE, "two").await;
    line(repo, &o1, "a", 1).await;
    line(repo, &o1, "b", 5).await;
    line(repo, &o2, "c", 50).await;
    let alice = Actor::user(ALICE);
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(alice);
        // Bob's rows never show, trashed or not; alice's trashed row shows only on request.
        assert_eq!(scoped.query::<TqNote>()?.count().await?, 1);
        assert_eq!(scoped.query::<TqNote>()?.with_trashed().count().await?, 2);
        assert_eq!(scoped.query::<TqNote>()?.max(TqNote::SCORE).await?, Some(7));
        assert_eq!(
            scoped
                .query::<TqNote>()?
                .with_trashed()
                .max(TqNote::SCORE)
                .await?,
            Some(7)
        );
        assert_eq!(scoped.query::<TqNote>()?.min(TqNote::SCORE).await?, Some(7));
        let first = scoped
            .query::<TqNote>()?
            .order_by(TqNote::SCORE, SortDir::Desc)
            .first()
            .await?
            .expect("one row");
        assert_eq!(first.title, "a2");
        let groups = scoped
            .query::<TqNote>()?
            .with_trashed()
            .group_count(TqNote::OWNER_ID)
            .await?;
        assert_eq!(groups, vec![(ALICE, 2)]);
        assert_eq!(scoped.query::<TqNote>()?.lock_rows().await?, 1);
        assert_eq!(
            scoped.query::<TqNote>()?.with_trashed().lock_rows().await?,
            2
        );
        assert!(
            scoped.fetch::<TqNote>(a1.id).await?.is_none(),
            "trashed is hidden"
        );
        // The parent match holds in every terminal of a narrowed handle.
        let mut lines = scoped.under::<TqOrder>(o1.id).await?;
        assert_eq!(lines.query::<TqLine>()?.max(TqLine::QTY).await?, Some(5));
        assert_eq!(lines.query::<TqLine>()?.lock_rows().await?, 2);
        let page = lines.query::<TqLine>()?.paginate(1, 10).await?;
        assert_eq!((page.total, page.items.len()), (2, 2));
        let grouped = lines
            .query::<TqLine>()?
            .group_count(TqLine::TQ_ORDER_ID)
            .await?;
        assert_eq!(grouped, vec![(o1.id, 2)]);
        let last = lines
            .query::<TqLine>()?
            .order_by(TqLine::QTY, SortDir::Desc)
            .first()
            .await?
            .expect("a line");
        assert_eq!(last.sku, "b");
        Ok(())
    })
    .await
    .unwrap();
}

/// A scoped transaction refuses a `preload` onto an actor-aware model, as `ActorRepo` does.
pub async fn case_scoped_tx_refuses_unscoped_joins(repo: &Repo) {
    clean(repo).await;
    let o1 = order(repo, ALICE, "one").await;
    line(repo, &o1, "a", 1).await;
    let alice = Actor::user(ALICE);
    let by_repo = repo
        .as_actor(alice)
        .under::<TqOrder>(o1.id)
        .await
        .unwrap()
        .query::<TqLine>()
        .unwrap()
        .preload(TqLine::TQ_ORDER)
        .all()
        .await;
    let expected = status(by_repo);
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(alice);
        let mut lines = scoped.under::<TqOrder>(o1.id).await?;
        let preloaded = lines
            .query::<TqLine>()?
            .preload(TqLine::TQ_ORDER)
            .all()
            .await;
        assert_eq!(status(preloaded), expected);
        let locked = lines
            .query::<TqLine>()?
            .preload(TqLine::TQ_ORDER)
            .lock_rows()
            .await;
        assert_eq!(status(locked), 500);
        Ok(())
    })
    .await
    .unwrap();
}

/// A scoped transaction asks the role rules through the same guard as `ActorRepo`: an actor with
/// unresolved claims is a loud `500` for a read, a bulk write and `under`, never a silent "no".
pub async fn case_scoped_tx_with_unresolved_claims_fails_loud(repo: &Repo) {
    clean(repo).await;
    let mine = repo
        .create_with::<TqRole>(
            Changeset::new()
                .put(TqRole::LABEL, "mine")
                .put(TqRole::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    let theirs = repo
        .create_with::<TqRole>(
            Changeset::new()
                .put(TqRole::LABEL, "theirs")
                .put(TqRole::OWNER_ID, BOB),
        )
        .await
        .unwrap();
    repo.create_with::<TqRolePart>(
        Changeset::new()
            .put(TqRolePart::NAME, "p")
            .put(TqRolePart::TQ_ROLE_ID, theirs.id),
    )
    .await
    .unwrap();
    let unresolved = Actor::user(ALICE);
    assert!(unresolved.claims_unresolved());
    let boss = Actor::user(ALICE).with_claims(onrush_orm::Claims::roles(["boss"]));
    let plain_user = Actor::user(ALICE).with_claims(onrush_orm::Claims::none());
    // The reference: the repo handle.
    assert_eq!(
        status(repo.as_actor(unresolved).query::<TqRole>().map(|_| ())),
        500
    );
    repo.transaction(async |tx| {
        let mut scoped = tx.as_actor(unresolved);
        assert_eq!(status(scoped.query::<TqRole>().map(|_| ())), 500);
        assert_eq!(status(scoped.count::<TqRole>().await), 500);
        assert_eq!(status(scoped.fetch::<TqRole>(mine.id).await), 500);
        assert_eq!(
            status(scoped.under::<TqRole>(theirs.id).await.map(|_| ())),
            500
        );
        drop(scoped);
        assert_eq!(tx.as_actor(boss).query::<TqRole>()?.count().await?, 2);
        assert_eq!(tx.as_actor(plain_user).query::<TqRole>()?.count().await?, 1);
        assert_eq!(
            status(
                tx.as_actor(plain_user)
                    .under::<TqRole>(theirs.id)
                    .await
                    .map(|_| ())
            ),
            404
        );
        let mut boss_tx = tx.as_actor(boss);
        let mut parts = boss_tx.under::<TqRole>(theirs.id).await?;
        assert_eq!(parts.query::<TqRolePart>()?.count().await?, 1);
        drop(parts);
        drop(boss_tx);
        let renamed = tx
            .as_actor(plain_user)
            .query::<TqRole>()?
            .update_all(Changeset::new().put(TqRole::LABEL, "x"))
            .await?;
        assert_eq!(renamed, 1, "the role-less user writes its own row only");
        Ok(())
    })
    .await
    .unwrap();
}

/// The change notices of a bulk write leave on commit, before the `after_commit` callbacks run,
/// and a rolled-back savepoint drops both its notices and its callbacks.
pub async fn case_bulk_notices_leave_before_after_commit_callbacks(repo: &Repo) {
    use std::sync::{Arc, Mutex};
    clean(repo).await;
    plain(repo, "a", "g", 1).await;
    plain(repo, "b", "g", 2).await;
    let log = ChangeLog::attach_repo(repo);
    let seen: Arc<Mutex<Vec<usize>>> = Arc::default();
    repo.transaction(async |tx| {
        tx.query::<TqPlain>()
            .filter(TqPlain::NAME.eq("a"))
            .update_all(Changeset::new().put(TqPlain::QTY, 7))
            .await?;
        let (watch, record) = (log.clone(), Arc::clone(&seen));
        tx.after_commit(move || record.lock().unwrap().push(watch.notices().len()));
        let _ = tx
            .transaction(async |inner| {
                inner
                    .query::<TqPlain>()
                    .filter(TqPlain::NAME.eq("b"))
                    .purge_all()
                    .await?;
                let record = Arc::clone(&seen);
                inner.after_commit(move || record.lock().unwrap().push(999));
                Err::<(), _>(Error::internal("inner"))
            })
            .await;
        assert!(log.notices().is_empty(), "nothing before the commit");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![1],
        "the callback saw the notice; the rolled-back savepoint's callback never ran"
    );
    assert_eq!(log.for_resource::<TqPlain>().len(), 1);
    assert_eq!(repo.query::<TqPlain>().count().await.unwrap(), 2);
}

fn dec(text: &str) -> onrush_orm::Decimal {
    text.parse().unwrap()
}

/// A query that compares or sorts a `Decimal` (two steps on SQLite) runs on the transaction: it
/// sees the transaction's own writes, and the owner scope, soft delete and the parent match hold
/// in both steps, the bulk writes and `lock_rows` included.
pub async fn case_decimal_queries_run_on_the_transaction_and_keep_the_scope(repo: &Repo) {
    clean(repo).await;
    let price = |owner: i64, name: &'static str, amount: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<TqPrice>(
                Changeset::new()
                    .put(TqPrice::NAME, name)
                    .put(TqPrice::AMOUNT, dec(amount))
                    .put(TqPrice::OWNER_ID, owner),
            )
            .await
            .unwrap()
        }
    };
    let a1 = price(ALICE, "a1", "10.50").await;
    price(ALICE, "a2", "2.25").await;
    let gone = price(ALICE, "a3", "99.99").await;
    price(BOB, "b1", "50.00").await;
    let b2 = price(BOB, "b2", "75.00").await;
    repo.destroy::<TqPrice>(gone.id).await.unwrap();
    for (parent, name, cost) in [
        (&a1, "p1", "3.10"),
        (&a1, "p2", "7.90"),
        (&b2, "p3", "8.00"),
    ] {
        repo.create_with::<TqPricePart>(
            Changeset::new()
                .put(TqPricePart::NAME, name)
                .put(TqPricePart::COST, dec(cost))
                .put(TqPricePart::TQ_PRICE_ID, parent.id),
        )
        .await
        .unwrap();
    }
    let alice = Actor::user(ALICE);
    repo.transaction(async |tx| {
        // The trusted query sees a row that only this transaction wrote.
        tx.create_with::<TqPrice>(
            Changeset::new()
                .put(TqPrice::NAME, "a4")
                .put(TqPrice::AMOUNT, dec("20.00"))
                .put(TqPrice::OWNER_ID, ALICE),
        )
        .await?;
        let big: Vec<String> = tx
            .query::<TqPrice>()
            .filter(TqPrice::AMOUNT.gt(dec("10.00")))
            .order_by(TqPrice::AMOUNT, SortDir::Desc)
            .all()
            .await?
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(big, ["b2", "b1", "a4", "a1"]);
        let mut scoped = tx.as_actor(alice);
        let mine: Vec<String> = scoped
            .query::<TqPrice>()?
            .filter(TqPrice::AMOUNT.gt(dec("1.00")))
            .order_by(TqPrice::AMOUNT, SortDir::Desc)
            .all()
            .await?
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(
            mine,
            ["a4", "a1", "a2"],
            "bob's and the trashed rows stay out"
        );
        let over = scoped
            .query::<TqPrice>()?
            .filter(TqPrice::AMOUNT.ge(dec("10.50")))
            .count()
            .await?;
        assert_eq!(over, 2);
        assert_eq!(
            scoped.query::<TqPrice>()?.sum(TqPrice::AMOUNT).await?,
            Some(dec("32.75"))
        );
        assert_eq!(
            scoped
                .query::<TqPrice>()?
                .filter(TqPrice::AMOUNT.gt(dec("5")))
                .lock_rows()
                .await?,
            2
        );
        let page = scoped
            .query::<TqPrice>()?
            .order_by(TqPrice::AMOUNT, SortDir::Asc)
            .paginate(1, 2)
            .await?;
        assert_eq!(page.total, 3);
        assert_eq!(
            page.items
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["a2", "a1"]
        );
        {
            let mut parts = scoped.under::<TqPrice>(a1.id).await?;
            let costly: Vec<String> = parts
                .query::<TqPricePart>()?
                .filter(TqPricePart::COST.gt(dec("1")))
                .order_by(TqPricePart::COST, SortDir::Desc)
                .all()
                .await?
                .into_iter()
                .map(|p| p.name)
                .collect();
            assert_eq!(costly, ["p2", "p1"], "the other price's part stays out");
            let cut = parts
                .query::<TqPricePart>()?
                .filter(TqPricePart::COST.lt(dec("5")))
                .destroy_all()
                .await?;
            assert_eq!(cut, 1);
        }
        assert_eq!(
            status(scoped.under::<TqPrice>(b2.id).await.map(|_| ())),
            404
        );
        let raised = scoped
            .query::<TqPrice>()?
            .filter(TqPrice::AMOUNT.lt(dec("100")))
            .update_all(Changeset::new().put(TqPrice::NAME, "mine"))
            .await?;
        assert_eq!(raised, 3, "only alice's visible rows");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        repo.query::<TqPrice>()
            .filter(TqPrice::NAME.eq("mine"))
            .count()
            .await
            .unwrap(),
        3
    );
    assert_eq!(repo.query::<TqPricePart>().count().await.unwrap(), 2);
}
