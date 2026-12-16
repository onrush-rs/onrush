//! The audit trail (ADR 0033): every write of a `#[rush(audited)]` resource appends an audit row in
//! the transaction of the write. Shared by the SQLite test (`audit.rs`) and the PostgreSQL lane
//! (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::audit::{AuditActor, AuditEntry, impersonating};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Error, Repo, RepoBuilder, Resource, Result, actions, toasty};

/// A product with a price that a manager sets.
#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuProduct {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 40)]
    pub name: String,
    #[rush(min = 0)]
    pub price: i64,
    pub stock: i64,
    pub note: Option<String>,
    #[rush(private)]
    pub cost: Option<String>,
    #[rush(readonly)]
    pub published: bool,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[rush(updated_at)]
    pub updated_at: i64,
}

#[actions]
impl AuProduct {
    /// Publish a product.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(AuProduct::PUBLISHED, true))
    }

    /// Start a product with a name.
    #[action(args(AuProduct::NAME))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(AuProduct::STOCK, 1_i64))
    }
}

/// A board whose cards go with it.
#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
    #[has_many(pair = board)]
    pub cards: onrush_orm::HasMany<AuCard>,
    #[has_many(pair = board)]
    pub stickers: onrush_orm::HasMany<AuSticker>,
}

/// A sticker that stays when its board goes: the cascade sets its key to null.
#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuSticker {
    #[key]
    #[auto]
    pub id: Uuid,
    pub text: String,
    #[index]
    pub board_id: Option<Uuid>,
    #[belongs_to(key = board_id, references = id)]
    pub board: onrush_orm::BelongsTo<Option<AuBoard>>,
}

/// An order of a user, with lines that live under it.
#[derive(Clone, toasty::Model, Resource)]
#[rush(audited, workspace)]
pub struct AuOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many(pair = order)]
    pub lines: onrush_orm::HasMany<AuLine>,
}

#[actions]
impl AuOrder {
    /// Add a line as the actor, through the scoped transaction of the action.
    #[action]
    async fn add_line(&self, ctx: &onrush_orm::ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        let mut lines = tx.under::<AuOrder>(self.id).await?;
        lines
            .create_with::<AuLine>(Changeset::new().put(AuLine::QTY, 5_i64))
            .await?;
        Ok(Changeset::unchanged())
    }
}

/// A line of an order: reachable only under its order.
#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuLine {
    #[key]
    #[auto]
    pub id: Uuid,
    pub qty: i64,
    #[rush(parent)]
    #[index]
    pub order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    pub order: onrush_orm::BelongsTo<AuOrder>,
    #[has_many(pair = line)]
    pub batches: onrush_orm::HasMany<AuBatch>,
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuBatch {
    #[key]
    #[auto]
    pub id: i64,
    #[rush(parent)]
    #[index]
    pub line_id: Uuid,
    #[belongs_to(key = line_id, references = id)]
    pub line: onrush_orm::BelongsTo<AuLine>,
    pub qty: i64,
    #[has_many(pair = batch)]
    pub notes: onrush_orm::HasMany<AuNote>,
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(parent)]
    #[index]
    pub batch_id: i64,
    #[belongs_to(key = batch_id, references = id)]
    pub batch: onrush_orm::BelongsTo<AuBatch>,
    pub text: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuCard {
    #[key]
    #[auto]
    pub id: Uuid,
    pub text: String,
    #[index]
    pub board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    pub board: onrush_orm::BelongsTo<AuBoard>,
}

/// A shelf that is not audited, whose items are.
#[derive(Clone, toasty::Model, Resource)]
pub struct AuShelf {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[has_many(pair = shelf)]
    pub items: onrush_orm::HasMany<AuItem>,
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(audited)]
pub struct AuItem {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[index]
    pub shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    pub shelf: onrush_orm::BelongsTo<AuShelf>,
}

pub fn register(builder: RepoBuilder) -> RepoBuilder {
    builder
        .register::<AuProduct>()
        .register::<AuBoard>()
        .register::<AuCard>()
        .register::<AuShelf>()
        .register::<AuItem>()
        .register::<AuSticker>()
        .register::<AuOrder>()
        .register::<AuLine>()
        .register::<AuBatch>()
        .register::<AuNote>()
        .audit_trail()
}

/// The tables of the fixture and the audit table, children first.
pub const TABLES: [&str; 11] = [
    "au_notes",
    "au_batches",
    "au_cards",
    "au_stickers",
    "au_lines",
    "au_orders",
    "au_boards",
    "au_items",
    "au_shelves",
    "au_products",
    "onrush_audit",
];

/// Remove every row of the fixture and of the trail (raw SQL: no cascade, no audit row).
pub async fn clear(repo: &Repo) {
    let mut conn = repo.db().connection().await.unwrap();
    for table in TABLES {
        toasty::sql::statement(format!("DELETE FROM {table}"))
            .exec(&mut conn)
            .await
            .unwrap();
    }
}

/// Every case, in one list, for the lane that runs them on one database.
pub async fn all_cases(repo: &Repo) {
    macro_rules! each {
        ($($name:ident),* $(,)?) => {$(
            clear(repo).await;
            $name(repo).await;
        )*};
    }
    each!(
        case_every_write_leaves_a_row,
        case_a_refused_write_leaves_no_row,
        case_a_private_field_is_recorded_without_its_values,
        case_a_rolled_back_transaction_leaves_no_row,
        case_actions_leave_rows,
        case_bulk_writes_leave_a_row_for_each_row,
        case_a_big_bulk_write_leaves_a_summary,
        case_a_cascade_leaves_rows,
        case_an_impersonated_write_names_the_operator,
        case_the_trail_can_be_queried,
        case_the_actor_kinds_are_told_apart,
        case_a_failing_audit_row_undoes_the_write,
        case_trusted_as_names_the_actor,
        case_writes_under_a_parent_name_the_actor,
        case_nested_workspace_history,
        case_workspace_reads_and_metadata,
        case_a_cascade_that_detaches_leaves_rows,
        case_the_skipping_hook_paths_leave_rows,
        case_a_scoped_query_in_a_trusted_transaction_names_its_actor,
        case_a_scoped_create_names_its_actor,
        case_delete_unless_last_leaves_a_row,
        case_a_null_value_reads_back_as_null,
    );
}

pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn user(id: i64) -> Actor {
    Actor::user(id)
}

fn user_actor(id: i64) -> AuditActor {
    AuditActor::User(id.to_string())
}

async fn product(repo: &Repo, owner: i64, name: &str, price: i64) -> AuProduct {
    repo.as_actor(user(owner))
        .create_with::<AuProduct>(
            Changeset::new()
                .put(AuProduct::NAME, name)
                .put(AuProduct::PRICE, price)
                .put(AuProduct::COST, "secret-cost"),
        )
        .await
        .unwrap()
}

async fn trail(repo: &Repo, id: Uuid) -> Vec<AuditEntry> {
    repo.audit_log::<AuProduct>(id).await.unwrap()
}

async fn all_products(repo: &Repo) -> Vec<AuditEntry> {
    repo.audit_entries()
        .resource::<AuProduct>()
        .all()
        .await
        .unwrap()
}

/// A create, an update, a destroy, a restore and a purge each leave one row, with the actor and
/// the changed fields. A write that changes nothing leaves none.
pub async fn case_every_write_leaves_a_row(repo: &Repo) {
    let me = repo.as_actor(user(1));
    let p = product(repo, 1, "Tea", 100).await;
    let log = trail(repo, p.id).await;
    assert_eq!(log.len(), 1);
    let create = &log[0];
    assert_eq!(create.operation, "create");
    assert_eq!(create.actor, user_actor(1));
    assert_eq!(create.impersonator, None);
    assert_eq!(create.resource, "au_products");
    assert_eq!(create.row_id, p.id.to_string());
    assert_eq!(create.rows, 1);
    assert!(create.at > 0);
    let name = create.change("name").expect("name is recorded");
    assert_eq!(name.after, Some(serde_json::json!("Tea")));
    assert_eq!(name.before, None, "a create has no before value");
    assert_eq!(
        create.change("price").unwrap().after,
        Some(serde_json::json!(100))
    );
    // The owner column is a field of the row, so the trail says whose row it is.
    assert_eq!(
        create.change("owner_id").unwrap().after,
        Some(serde_json::json!(1))
    );
    // The key and the stamps are not fields of the trail.
    assert!(create.change("id").is_none());
    assert!(create.change("updated_at").is_none());

    me.update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 150_i64))
        .await
        .unwrap();
    let log = trail(repo, p.id).await;
    assert_eq!(log.len(), 2);
    let update = &log[1];
    assert_eq!(update.operation, "update");
    assert_eq!(
        update.changes.len(),
        1,
        "only the changed field: {update:?}"
    );
    let price = update.change("price").unwrap();
    assert_eq!(price.before, Some(serde_json::json!(100)));
    assert_eq!(price.after, Some(serde_json::json!(150)));
    assert!(update.id > create.id, "the sequence is in write order");

    // The same price again changes nothing, so it leaves no row.
    me.update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 150_i64))
        .await
        .unwrap();
    assert_eq!(trail(repo, p.id).await.len(), 2);

    assert!(me.destroy::<AuProduct>(p.id).await.unwrap());
    assert!(me.restore::<AuProduct>(p.id).await.unwrap());
    assert!(me.purge::<AuProduct>(p.id).await.unwrap());
    let ops: Vec<String> = trail(repo, p.id)
        .await
        .into_iter()
        .map(|e| e.operation)
        .collect();
    assert_eq!(ops, ["create", "update", "destroy", "restore", "purge"]);
    assert!(
        repo.fetch::<AuProduct>(p.id).await.unwrap().is_none(),
        "the row is gone and its history stays"
    );
}

/// A write that is refused or hidden writes no row.
pub async fn case_a_refused_write_leaves_no_row(repo: &Repo) {
    let p = product(repo, 1, "Tea", 100).await;
    // User 2 cannot see the row of user 1: a hidden row is `404`.
    let refused = repo
        .as_actor(user(2))
        .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 1_i64))
        .await;
    assert!(refused.is_err());
    assert!(
        !repo
            .as_actor(user(2))
            .destroy::<AuProduct>(p.id)
            .await
            .unwrap()
    );
    // An invalid value is refused before it is written.
    let invalid = repo
        .as_actor(user(1))
        .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, -5_i64))
        .await;
    assert!(matches!(invalid, Err(Error::Validation(_))));
    assert_eq!(trail(repo, p.id).await.len(), 1, "only the create");
}

/// A `private` field is recorded as changed and never with a value, whichever way it is written.
pub async fn case_a_private_field_is_recorded_without_its_values(repo: &Repo) {
    let p = product(repo, 1, "Tea", 100).await;
    repo.as_actor(user(1))
        .update_with::<AuProduct>(
            p.id,
            Changeset::new().put(AuProduct::COST, "another-secret"),
        )
        .await
        .unwrap();
    let log = trail(repo, p.id).await;
    assert_eq!(log.len(), 2);
    for entry in &log {
        let cost = entry.change("cost").expect("the change is recorded");
        assert!(cost.redacted);
        assert_eq!(cost.before, None);
        assert_eq!(cost.after, None);
        let text = serde_json::to_string(&entry.changes).unwrap();
        assert!(!text.contains("secret"), "a private value leaked: {text}");
    }
    // The bulk path redacts too.
    repo.query::<AuProduct>()
        .update_all(Changeset::new().put(AuProduct::COST, "third-secret"))
        .await
        .unwrap();
    for entry in all_products(repo).await {
        let text = serde_json::to_string(&entry.changes).unwrap();
        assert!(!text.contains("secret"), "a private value leaked: {text}");
    }
}

/// A rolled-back transaction leaves no audit row, and a committed one leaves them all.
pub async fn case_a_rolled_back_transaction_leaves_no_row(repo: &Repo) {
    let kept = product(repo, 1, "Kept", 10).await;
    let before = all_products(repo).await.len();
    let failed: Result<()> = repo
        .transaction(async |tx| {
            tx.create_with::<AuProduct>(
                Changeset::new()
                    .put(AuProduct::NAME, "Ghost")
                    .put(AuProduct::OWNER_ID, 1_i64),
            )
            .await?;
            tx.update_with::<AuProduct>(kept.id, Changeset::new().put(AuProduct::PRICE, 99_i64))
                .await?;
            Err(Error::internal("boom"))
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(all_products(repo).await.len(), before, "no audit row stays");
    assert_eq!(
        repo.fetch::<AuProduct>(kept.id)
            .await
            .unwrap()
            .unwrap()
            .price,
        10,
        "and the write did not stay either"
    );

    // A rolled-back savepoint takes its rows with it, and the outer transaction keeps its own.
    repo.transaction(async |tx| {
        tx.update_with::<AuProduct>(kept.id, Changeset::new().put(AuProduct::PRICE, 11_i64))
            .await?;
        let inner: Result<()> = tx
            .transaction(async |inner| {
                inner
                    .update_with::<AuProduct>(
                        kept.id,
                        Changeset::new().put(AuProduct::PRICE, 12_i64),
                    )
                    .await?;
                Err(Error::internal("inner boom"))
            })
            .await;
        assert!(inner.is_err());
        Ok(())
    })
    .await
    .unwrap();
    let log = trail(repo, kept.id).await;
    let prices: Vec<_> = log
        .iter()
        .filter(|e| e.operation == "update")
        .map(|e| e.change("price").unwrap().after.clone().unwrap())
        .collect();
    assert_eq!(prices, [serde_json::json!(11)]);

    // A committed transaction: one row for each write, written as `System` (no actor).
    let made = repo
        .transaction(async |tx| {
            let a = tx
                .create_with::<AuProduct>(
                    Changeset::new()
                        .put(AuProduct::NAME, "A")
                        .put(AuProduct::OWNER_ID, 1_i64),
                )
                .await?;
            tx.destroy::<AuProduct>(a.id).await?;
            Ok(a)
        })
        .await
        .unwrap();
    let log = trail(repo, made.id).await;
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|e| e.actor == AuditActor::System));
}

/// A typed action leaves a row named after the action. So do `run_many` (one row for each id)
/// and a collection action.
pub async fn case_actions_leave_rows(repo: &Repo) {
    let me = repo.as_actor(user(1));
    let a = product(repo, 1, "A", 1).await;
    let b = product(repo, 1, "B", 2).await;
    me.run(AuProduct::ACTION_PUBLISH, a.id).await.unwrap();
    let log = trail(repo, a.id).await;
    let publish = log.last().unwrap();
    assert_eq!(publish.operation, "publish");
    assert_eq!(publish.actor, user_actor(1));
    let flag = publish.change("published").unwrap();
    assert_eq!(flag.before, Some(serde_json::json!(false)));
    assert_eq!(flag.after, Some(serde_json::json!(true)));

    me.run_many(AuProduct::ACTION_PUBLISH, &[b.id])
        .await
        .unwrap();
    assert_eq!(trail(repo, b.id).await.last().unwrap().operation, "publish");

    let params = std::collections::BTreeMap::from([("name".to_string(), "Fresh".to_string())]);
    let fresh = me
        .run_collection_with_args(AuProduct::ACTION_DRAFT, &params)
        .await
        .unwrap();
    let log = trail(repo, fresh.id).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].operation, "draft");
    assert_eq!(log[0].actor, user_actor(1));
    assert_eq!(
        log[0].change("stock").unwrap().after,
        Some(serde_json::json!(1))
    );

    // A refused action leaves nothing: user 2 cannot see the row.
    assert!(
        repo.as_actor(user(2))
            .run(AuProduct::ACTION_PUBLISH, a.id)
            .await
            .is_err()
    );
    assert_eq!(trail(repo, a.id).await.len(), 2);
}

/// A bulk write leaves one row for each row it touched, in the transaction of the write, naming
/// the actor of the query. A bulk write has no before values.
pub async fn case_bulk_writes_leave_a_row_for_each_row(repo: &Repo) {
    let a = product(repo, 1, "A", 1).await;
    let b = product(repo, 1, "B", 2).await;
    let c = product(repo, 2, "C", 3).await;

    // Trusted: `System`.
    let n = repo
        .query::<AuProduct>()
        .update_all(Changeset::new().put(AuProduct::STOCK, 7_i64))
        .await
        .unwrap();
    assert_eq!(n, 3);
    for p in [&a, &b, &c] {
        let last = trail(repo, p.id).await.pop().unwrap();
        assert_eq!(last.operation, "update");
        assert_eq!(last.actor, AuditActor::System);
        let stock = last.change("stock").unwrap();
        assert_eq!(stock.after, Some(serde_json::json!(7)));
        assert_eq!(stock.before, None, "a bulk write reads no row before it");
    }

    // Scoped: the actor of the query, and only its rows.
    let n = repo
        .as_actor(user(1))
        .query::<AuProduct>()
        .unwrap()
        .update_all(Changeset::new().put(AuProduct::STOCK, 8_i64))
        .await
        .unwrap();
    assert_eq!(n, 2);
    let last = trail(repo, a.id).await.pop().unwrap();
    assert_eq!(last.actor, user_actor(1));
    assert_eq!(
        trail(repo, c.id).await.len(),
        2,
        "user 2's row is not touched"
    );

    // A soft `destroy_all` is a `destroy` for each row.
    let n = repo
        .as_actor(user(1))
        .query::<AuProduct>()
        .unwrap()
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 2);
    for p in [&a, &b] {
        let last = trail(repo, p.id).await.pop().unwrap();
        assert_eq!(last.operation, "destroy");
        assert_eq!(last.actor, user_actor(1));
    }
    // `purge_all` is a `purge` for each row.
    let n = repo.query::<AuProduct>().purge_all().await.unwrap();
    assert_eq!(n, 3);
    assert_eq!(trail(repo, c.id).await.pop().unwrap().operation, "purge");

    // A bulk write in a transaction that rolls back leaves nothing.
    let d = product(repo, 1, "D", 4).await;
    let before = trail(repo, d.id).await.len();
    let failed: Result<()> = repo
        .transaction(async |tx| {
            tx.query::<AuProduct>()
                .update_all(Changeset::new().put(AuProduct::STOCK, 9_i64))
                .await?;
            Err(Error::internal("boom"))
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(trail(repo, d.id).await.len(), before);
    // And one that commits leaves its rows, named after the transaction's actor.
    repo.transaction(async |tx| {
        tx.query::<AuProduct>()
            .update_all(Changeset::new().put(AuProduct::STOCK, 9_i64))
            .await
    })
    .await
    .unwrap();
    assert_eq!(trail(repo, d.id).await.len(), before + 1);
}

/// Past the cap of ids, a bulk write leaves one summary row (`*`) with the row count.
pub async fn case_a_big_bulk_write_leaves_a_summary(repo: &Repo) {
    repo.transaction(async |tx| {
        for n in 0..1_001 {
            tx.create_with::<AuProduct>(
                Changeset::new()
                    .put(AuProduct::NAME, format!("P{n}"))
                    .put(AuProduct::OWNER_ID, 1_i64),
            )
            .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let before = all_products(repo).await.len();
    let n = repo
        .query::<AuProduct>()
        .update_all(Changeset::new().put(AuProduct::STOCK, 5_i64))
        .await
        .unwrap();
    assert_eq!(n, 1_001);
    let entries = all_products(repo).await;
    assert_eq!(entries.len(), before + 1, "one summary row");
    let summary = entries.last().unwrap();
    assert_eq!(summary.row_id, "*");
    assert_eq!(summary.rows, 1_001);
    assert_eq!(summary.operation, "update");
    assert_eq!(
        summary.change("stock").unwrap().after,
        Some(serde_json::json!(5))
    );
}

/// A cascade leaves a row for each row that it deletes, whether or not the parent is audited.
pub async fn case_a_cascade_leaves_rows(repo: &Repo) {
    let board = repo
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "B"))
        .await
        .unwrap();
    let mut cards = Vec::new();
    for text in ["one", "two"] {
        cards.push(
            repo.create_with::<AuCard>(
                Changeset::new()
                    .put(AuCard::TEXT, text)
                    .put(AuCard::BOARD_ID, board.id),
            )
            .await
            .unwrap(),
        );
    }
    assert!(repo.destroy::<AuBoard>(board.id).await.unwrap());
    let log = repo.audit_log::<AuBoard>(board.id).await.unwrap();
    assert_eq!(
        log.iter().map(|e| e.operation.as_str()).collect::<Vec<_>>(),
        ["create", "destroy"]
    );
    for card in &cards {
        let log = repo.audit_log::<AuCard>(card.id).await.unwrap();
        assert_eq!(
            log.iter().map(|e| e.operation.as_str()).collect::<Vec<_>>(),
            ["create", "cascade_destroy"]
        );
    }

    // The parent is not audited, the children are.
    let shelf = repo
        .create_with::<AuShelf>(Changeset::new().put(AuShelf::LABEL, "S"))
        .await
        .unwrap();
    let item = repo
        .create_with::<AuItem>(
            Changeset::new()
                .put(AuItem::LABEL, "i")
                .put(AuItem::SHELF_ID, shelf.id),
        )
        .await
        .unwrap();
    assert!(repo.destroy::<AuShelf>(shelf.id).await.unwrap());
    let log = repo.audit_log::<AuItem>(item.id).await.unwrap();
    assert_eq!(
        log.iter().map(|e| e.operation.as_str()).collect::<Vec<_>>(),
        ["create", "cascade_destroy"]
    );
    assert!(
        repo.audit_log::<AuShelf>(shelf.id)
            .await
            .unwrap()
            .is_empty(),
        "a resource that is not audited has no trail"
    );

    // A bulk delete cascades too, in the transaction of the bulk write.
    let board = repo
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "B2"))
        .await
        .unwrap();
    let card = repo
        .create_with::<AuCard>(
            Changeset::new()
                .put(AuCard::TEXT, "x")
                .put(AuCard::BOARD_ID, board.id),
        )
        .await
        .unwrap();
    repo.query::<AuBoard>()
        .filter(AuBoard::ID.eq(board.id))
        .purge_all()
        .await
        .unwrap();
    let ops: Vec<String> = repo
        .audit_log::<AuCard>(card.id)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.operation)
        .collect();
    assert_eq!(ops, ["create", "cascade_destroy"]);
}

/// An admin who impersonates a user: the row names the user as the actor and the operator.
pub async fn case_an_impersonated_write_names_the_operator(repo: &Repo) {
    let p = product(repo, 1, "Tea", 100).await;
    impersonating(
        user(9),
        repo.as_actor(user(1))
            .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 120_i64)),
    )
    .await
    .unwrap();
    let last = trail(repo, p.id).await.pop().unwrap();
    assert_eq!(last.actor, user_actor(1));
    assert_eq!(last.impersonator.as_deref(), Some("9"));
    // An action, a bulk write and a destroy name him too.
    impersonating(
        user(9),
        repo.as_actor(user(1)).run(AuProduct::ACTION_PUBLISH, p.id),
    )
    .await
    .unwrap();
    assert_eq!(
        trail(repo, p.id)
            .await
            .pop()
            .unwrap()
            .impersonator
            .as_deref(),
        Some("9")
    );
    impersonating(user(9), async {
        repo.as_actor(user(1))
            .query::<AuProduct>()
            .unwrap()
            .update_all(Changeset::new().put(AuProduct::STOCK, 3_i64))
            .await
    })
    .await
    .unwrap();
    assert_eq!(
        trail(repo, p.id)
            .await
            .pop()
            .unwrap()
            .impersonator
            .as_deref(),
        Some("9")
    );
    // Acting as oneself is no impersonation. Outside the scope there is no operator.
    impersonating(
        user(1),
        repo.as_actor(user(1))
            .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 130_i64)),
    )
    .await
    .unwrap();
    assert_eq!(trail(repo, p.id).await.pop().unwrap().impersonator, None);
    repo.as_actor(user(1))
        .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 140_i64))
        .await
        .unwrap();
    assert_eq!(trail(repo, p.id).await.pop().unwrap().impersonator, None);
}

/// The query over the whole trail narrows by operation, actor, row and time, and orders.
pub async fn case_the_trail_can_be_queried(repo: &Repo) {
    let a = product(repo, 1, "A", 1).await;
    let b = product(repo, 2, "B", 2).await;
    repo.as_actor(user(1))
        .run(AuProduct::ACTION_PUBLISH, a.id)
        .await
        .unwrap();
    repo.as_actor(user(2))
        .update_with::<AuProduct>(b.id, Changeset::new().put(AuProduct::PRICE, 20_i64))
        .await
        .unwrap();

    let q = || repo.audit_entries().resource::<AuProduct>();
    assert_eq!(q().all().await.unwrap().len(), 4);
    let published = q().operation("publish").all().await.unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].row_id, a.id.to_string());
    let by_two = q().actor(user(2)).all().await.unwrap();
    assert_eq!(by_two.len(), 2, "its create and its update");
    assert!(by_two.iter().all(|e| e.actor == user_actor(2)));
    let one_row = q().row(b.id).all().await.unwrap();
    assert_eq!(one_row.len(), 2);
    let newest = q().newest_first().limit(1).all().await.unwrap();
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].operation, "update");
    let all = q().all().await.unwrap();
    assert!(all.windows(2).all(|w| w[0].id < w[1].id), "oldest first");
    let far_future = onrush_orm::current_timestamp() + 1_000;
    assert!(q().since(far_future).all().await.unwrap().is_empty());
    assert_eq!(q().until(far_future).all().await.unwrap().len(), 4);
    use onrush_orm::audit::AuditOperation;
    let typed = repo
        .audit_entries()
        .for_row::<AuProduct>(b.id)
        .kind(AuditOperation::Update)
        .actor(user(2))
        .page(None, 1)
        .await
        .unwrap();
    assert_eq!(typed.entries, newest);
    assert_eq!(typed.next, None);
    assert_eq!(
        q().kind(AuditOperation::Action("publish"))
            .all()
            .await
            .unwrap(),
        published
    );
    for reverse in [false, true] {
        let query = if reverse { q().newest_first() } else { q() };
        let expected = query.clone().all().await.unwrap();
        let first = query.clone().page(None, 2).await.unwrap();
        assert_eq!(first.entries, expected[..2]);
        let second = query.page(first.next, 2).await.unwrap();
        assert_eq!(second.entries, expected[2..]);
        assert_eq!(second.next, None);
    }
    assert!(q().page(None, 0).await.is_err());
    assert!(q().page(None, 201).await.is_err());
    assert!(q().page(Some(-1), 10).await.is_err());
    assert!(q().limit(2).page(None, 2).await.is_err());
    assert!(
        repo.audit_entries()
            .resource::<AuBoard>()
            .all()
            .await
            .unwrap()
            .is_empty()
    );
}

/// The audit row and the write are one unit: when the row cannot be written, the write does not
/// happen, on every path (a single-row write, a transaction, a bulk write on the pool).
pub async fn case_a_failing_audit_row_undoes_the_write(repo: &Repo) {
    let p = product(repo, 1, "Tea", 100).await;
    let rename = |sql: &'static str| async move {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(sql.to_string())
            .exec(&mut conn)
            .await
            .unwrap();
    };
    rename("ALTER TABLE onrush_audit RENAME TO onrush_audit_away").await;
    let single = repo
        .as_actor(user(1))
        .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::PRICE, 5_i64))
        .await;
    let bulk = repo
        .query::<AuProduct>()
        .update_all(Changeset::new().put(AuProduct::STOCK, 5_i64))
        .await;
    let destroyed = repo.destroy::<AuProduct>(p.id).await;
    let created = repo
        .create_with::<AuProduct>(
            Changeset::new()
                .put(AuProduct::NAME, "Ghost")
                .put(AuProduct::OWNER_ID, 1_i64),
        )
        .await;
    rename("ALTER TABLE onrush_audit_away RENAME TO onrush_audit").await;
    assert!(single.is_err(), "a write with no audit row must fail");
    assert!(bulk.is_err(), "a bulk write with no audit row must fail");
    assert!(destroyed.is_err());
    assert!(created.is_err());
    let row = repo.fetch::<AuProduct>(p.id).await.unwrap().unwrap();
    assert_eq!((row.price, row.stock), (100, 0), "nothing was written");
    assert_eq!(repo.count::<AuProduct>().await.unwrap(), 1, "nor created");
}

/// The system actor and the anonymous actor are told apart from a user.
pub async fn case_the_actor_kinds_are_told_apart(repo: &Repo) {
    let made = repo
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "B"))
        .await
        .unwrap();
    let log = repo.audit_log::<AuBoard>(made.id).await.unwrap();
    assert_eq!(log[0].actor, AuditActor::System);
    assert_eq!(log[0].actor.user_id(), None);
    // A plain create from parameters is a trusted write as well.
    let params = std::collections::BTreeMap::from([("title".to_string(), "C".to_string())]);
    let made = repo.create::<AuBoard>(&params).await.unwrap();
    let log = repo.audit_log::<AuBoard>(made.id).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].actor, AuditActor::System);
    let p = product(repo, 1, "P", 1).await;
    assert_eq!(trail(repo, p.id).await[0].actor.user_id(), Some("1"));
}

/// `trusted_as(actor)` writes a resource that is not actor-aware, as the edges do: every write
/// names the actor, never `System`.
pub async fn case_trusted_as_names_the_actor(repo: &Repo) {
    let t = repo.trusted_as(user(5));
    let params = std::collections::BTreeMap::from([("title".to_string(), "P".to_string())]);
    let a = t.create::<AuBoard>(&params).await.unwrap();
    let b = t
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "Q"))
        .await
        .unwrap();
    let params = std::collections::BTreeMap::from([("title".to_string(), "P2".to_string())]);
    t.update::<AuBoard>(a.id, &params).await.unwrap();
    t.update_with::<AuBoard>(b.id, Changeset::new().put(AuBoard::TITLE, "Q2"))
        .await
        .unwrap();
    assert!(t.destroy::<AuBoard>(a.id).await.unwrap());
    assert!(t.purge::<AuBoard>(b.id).await.unwrap());
    for id in [a.id, b.id] {
        let log = repo.audit_log::<AuBoard>(id).await.unwrap();
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(log.iter().all(|e| e.actor == user_actor(5)), "{log:?}");
    }
    let restored = repo.trusted_as(user(5));
    let p = product(repo, 1, "Soft", 1).await;
    repo.destroy::<AuProduct>(p.id).await.unwrap();
    assert!(restored.restore::<AuProduct>(p.id).await.unwrap());
    let last = trail(repo, p.id).await.pop().unwrap();
    assert_eq!(
        (last.operation.as_str(), last.actor),
        ("restore", user_actor(5))
    );
}

/// A child under its parent: create, update, destroy and a bulk write name the actor, and a
/// cascade from the parent names the actor of the delete.
pub async fn case_writes_under_a_parent_name_the_actor(repo: &Repo) {
    let me = repo.as_actor(user(3));
    let order = me
        .create_with::<AuOrder>(Changeset::new().put(AuOrder::LABEL, "O"))
        .await
        .unwrap();
    assert!(matches!(
        repo.workspace_for::<AuOrder>(4_i64, order.id).await,
        Err(Error::NotFound(_))
    ));
    assert!(
        repo.workspace_for::<AuProduct>(3_i64, order.id)
            .await
            .is_err()
    );
    let under = repo
        .workspace_for::<AuOrder>(3_i64, order.id)
        .await
        .unwrap();
    let line = under
        .create_with::<AuLine>(Changeset::new().put(AuLine::QTY, 1_i64))
        .await
        .unwrap();
    let other = under
        .create_with::<AuLine>(Changeset::new().put(AuLine::QTY, 2_i64))
        .await
        .unwrap();
    under
        .update_with::<AuLine>(line.id, Changeset::new().put(AuLine::QTY, 4_i64))
        .await
        .unwrap();
    under
        .query::<AuLine>()
        .unwrap()
        .update_all(Changeset::new().put(AuLine::QTY, 6_i64))
        .await
        .unwrap();
    assert!(under.destroy::<AuLine>(line.id).await.unwrap());
    let ops: Vec<(String, AuditActor)> = repo
        .audit_log::<AuLine>(line.id)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.operation, e.actor))
        .collect();
    let named = |op: &str| (op.to_string(), user_actor(3));
    assert_eq!(
        ops,
        [
            named("create"),
            named("update"),
            named("update"),
            named("destroy")
        ]
    );
    let second = me
        .create_with::<AuOrder>(Changeset::new().put(AuOrder::LABEL, "second"))
        .await
        .unwrap();
    let separate = repo
        .workspace_for::<AuOrder>(3_i64, second.id)
        .await
        .unwrap();
    separate
        .transaction(async |tx| {
            assert!(tx.fetch::<AuLine>(other.id).await?.is_none());
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        repo.update_with::<AuLine>(other.id, Changeset::new().put(AuLine::ORDER_ID, second.id))
            .await
            .is_err()
    );
    assert!(
        repo.query::<AuLine>()
            .update_all(Changeset::new().put(AuLine::ORDER_ID, second.id))
            .await
            .is_err()
    );
    // The order goes, and takes its last line with it.
    assert!(me.destroy::<AuOrder>(order.id).await.unwrap());
    let last = repo
        .audit_log::<AuLine>(other.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        (last.operation.as_str(), last.actor),
        ("cascade_destroy", user_actor(3))
    );
    let log = repo
        .audit_entries()
        .workspace::<AuOrder>(order.id)
        .all()
        .await
        .unwrap();
    // Two root entries, four on the deleted line and three on the cascaded line.
    assert_eq!(log.len(), 9, "{log:?}");
    let expected = format!(
        "{}/{}",
        onrush_orm::changes::table_key::<AuOrder>(),
        order.id
    );
    assert!(
        log.iter()
            .all(|e| e.workspace.as_ref() == Some(&expected) && e.actor == user_actor(3))
    );
    assert!(
        repo.workspace_for::<AuOrder>(3_i64, order.id)
            .await
            .is_err()
    );
    assert!(under.transaction(async |_| Ok(())).await.is_err());
}

/// A batch and its notes belong to the order through the line. Cross two
/// workspaces in one bulk statement and destroy them by different paths.
pub async fn case_nested_workspace_history(repo: &Repo) {
    let me = repo.as_actor(user(3));
    let mut created = Vec::new();
    for label in ["first", "second"] {
        let order = me
            .create_with::<AuOrder>(Changeset::new().put(AuOrder::LABEL, label))
            .await
            .unwrap();
        let line = me
            .under::<AuOrder>(order.id)
            .await
            .unwrap()
            .create_with::<AuLine>(Changeset::new().put(AuLine::QTY, 1_i64))
            .await
            .unwrap();
        let batch = me
            .under::<AuLine>(line.id)
            .await
            .unwrap()
            .create_with::<AuBatch>(Changeset::new().put(AuBatch::QTY, 2_i64))
            .await
            .unwrap();
        let note = me
            .under::<AuBatch>(batch.id)
            .await
            .unwrap()
            .create_with::<AuNote>(Changeset::new().put(AuNote::TEXT, label))
            .await
            .unwrap();
        repo.update_with::<AuNote>(note.id, Changeset::new().put(AuNote::TEXT, "edited"))
            .await
            .unwrap();
        assert!(repo.destroy::<AuNote>(note.id).await.unwrap());
        assert!(repo.restore::<AuNote>(note.id).await.unwrap());
        created.push((order.id, batch.id, note.id));
    }
    assert_eq!(
        repo.query::<AuNote>()
            .update_all(Changeset::new().put(AuNote::TEXT, "all"))
            .await
            .unwrap(),
        2
    );
    assert!(me.destroy::<AuOrder>(created[0].0).await.unwrap());
    assert_eq!(repo.query::<AuOrder>().destroy_all().await.unwrap(), 1);
    for (order, batch, note) in created {
        let notes = repo
            .audit_entries()
            .workspace::<AuOrder>(order)
            .resource::<AuNote>()
            .all()
            .await
            .unwrap();
        assert!(notes.iter().all(|e| e.row_id == note.to_string()));
        assert_eq!(
            notes
                .iter()
                .map(|e| e.operation.as_str())
                .collect::<Vec<_>>(),
            [
                "create",
                "update",
                "destroy",
                "restore",
                "update",
                "cascade_destroy"
            ]
        );
        let batches = repo
            .audit_entries()
            .workspace::<AuOrder>(order)
            .resource::<AuBatch>()
            .all()
            .await
            .unwrap();
        assert_eq!(batches.len(), 2);
        assert!(batches.iter().all(|e| e.row_id == batch.to_string()));
    }
}

/// A cascade that sets a nullable key to null records `cascade_detach` with the column.
pub async fn case_a_cascade_that_detaches_leaves_rows(repo: &Repo) {
    let board = repo
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "B"))
        .await
        .unwrap();
    let sticker = repo
        .create_with::<AuSticker>(
            Changeset::new()
                .put(AuSticker::TEXT, "s")
                .put(AuSticker::BOARD_ID, Some(board.id)),
        )
        .await
        .unwrap();
    assert!(
        repo.as_actor(user(4)).query::<AuBoard>().is_err(),
        "a board is not actor-aware"
    );
    assert!(
        repo.trusted_as(user(4))
            .destroy::<AuBoard>(board.id)
            .await
            .unwrap()
    );
    let log = repo.audit_log::<AuSticker>(sticker.id).await.unwrap();
    let last = log.last().unwrap();
    assert_eq!(last.operation, "cascade_detach", "{log:?}");
    assert_eq!(last.actor, user_actor(4));
    let fk = last.change("board_id").unwrap_or_else(|| panic!("{log:?}"));
    assert_eq!(fk.after, Some(serde_json::Value::Null));
    assert!(
        repo.fetch::<AuSticker>(sticker.id).await.unwrap().is_some(),
        "the sticker stays"
    );
}

/// The paths that skip the hook still write the trail: `update_all_skipping_hook`, the key
/// write of the attachments helpers and `TxRepo::update_with_skipping_hook`.
pub async fn case_the_skipping_hook_paths_leave_rows(repo: &Repo) {
    let p = product(repo, 1, "Tea", 1).await;
    repo.query::<AuProduct>()
        .update_all_skipping_hook(Changeset::new().put(AuProduct::STOCK, 2_i64))
        .await
        .unwrap();
    repo.query::<AuProduct>()
        .filter(AuProduct::ID.eq(p.id))
        .update_all_by_key_skipping_hook(Changeset::new().put(AuProduct::STOCK, 3_i64), p.id)
        .await
        .unwrap();
    repo.transaction(async |tx| {
        tx.update_with_skipping_hook::<AuProduct>(
            p.id,
            Changeset::new().put(AuProduct::STOCK, 4_i64),
        )
        .await
    })
    .await
    .unwrap();
    let stocks: Vec<_> = trail(repo, p.id)
        .await
        .into_iter()
        .filter(|e| e.operation == "update")
        .map(|e| e.change("stock").unwrap().after.clone().unwrap())
        .collect();
    assert_eq!(
        stocks,
        [
            serde_json::json!(2),
            serde_json::json!(3),
            serde_json::json!(4)
        ]
    );
}

/// In a trusted transaction, a bulk write through `tx.as_actor(actor)` names that actor, and a
/// write through the trusted `tx` names `System`.
pub async fn case_a_scoped_query_in_a_trusted_transaction_names_its_actor(repo: &Repo) {
    let p = product(repo, 6, "Tea", 1).await;
    repo.transaction(async |tx| {
        tx.as_actor(user(6))
            .query::<AuProduct>()?
            .update_all(Changeset::new().put(AuProduct::STOCK, 9_i64))
            .await?;
        tx.update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::STOCK, 10_i64))
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    let log = trail(repo, p.id).await;
    let n = log.len();
    assert_eq!(log[n - 2].actor, user_actor(6));
    assert_eq!(log[n - 1].actor, AuditActor::System);
}

/// `delete_unless_last` leaves a `destroy` row for the row it deletes, and none when it refuses.
pub async fn case_delete_unless_last_leaves_a_row(repo: &Repo) {
    let board = repo
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "B"))
        .await
        .unwrap();
    let mut cards = Vec::new();
    for text in ["one", "two"] {
        cards.push(
            repo.create_with::<AuCard>(
                Changeset::new()
                    .put(AuCard::TEXT, text)
                    .put(AuCard::BOARD_ID, board.id),
            )
            .await
            .unwrap(),
        );
    }
    let n = repo
        .query::<AuCard>()
        .filter(AuCard::ID.eq(cards[0].id))
        .delete_unless_last(onrush_orm::SiblingGuard::Require, "board_id")
        .await
        .unwrap();
    assert_eq!(n, 1);
    let ops: Vec<String> = repo
        .audit_log::<AuCard>(cards[0].id)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.operation)
        .collect();
    assert_eq!(ops, ["create", "destroy"]);
    let n = repo
        .query::<AuCard>()
        .filter(AuCard::ID.eq(cards[1].id))
        .delete_unless_last(onrush_orm::SiblingGuard::Require, "board_id")
        .await
        .unwrap();
    assert_eq!(n, 0, "the last card stays");
    assert_eq!(
        repo.audit_log::<AuCard>(cards[1].id).await.unwrap().len(),
        1,
        "a refused delete leaves no row"
    );
}

/// A field that was null, or is set to null, reads back as `Some(Null)`, never as "no value".
/// A create leaves out the fields it leaves null, a private one too.
pub async fn case_a_null_value_reads_back_as_null(repo: &Repo) {
    let p = repo
        .as_actor(user(1))
        .create_with::<AuProduct>(Changeset::new().put(AuProduct::NAME, "Tea"))
        .await
        .unwrap();
    let create = &trail(repo, p.id).await[0];
    assert!(create.change("note").is_none(), "{create:?}");
    assert!(create.change("cost").is_none(), "{create:?}");
    let me = repo.as_actor(user(1));
    me.update_with::<AuProduct>(
        p.id,
        Changeset::new().put(AuProduct::NOTE, Some("n".to_string())),
    )
    .await
    .unwrap();
    me.update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::NOTE, None::<String>))
        .await
        .unwrap();
    let log = trail(repo, p.id).await;
    let set = log[1].change("note").unwrap();
    assert_eq!(set.before, Some(serde_json::Value::Null));
    assert_eq!(set.after, Some(serde_json::json!("n")));
    let cleared = log[2].change("note").unwrap();
    assert_eq!(cleared.before, Some(serde_json::json!("n")));
    assert_eq!(cleared.after, Some(serde_json::Value::Null));
}

/// Concurrent updates of one row: each audit row's `before` is the `after` of the write that it
/// replaced. The update locks the row before it reads the before values, so a writer that waits
/// reads the value that the other writer committed. PostgreSQL only: SQLite serializes writers.
pub async fn case_concurrent_updates_chain_their_before_values(repo: &Repo) {
    let p = product(repo, 1, "Tea", 0).await;
    let write = |n: i64| async move {
        repo.as_actor(user(1))
            .update_with::<AuProduct>(p.id, Changeset::new().put(AuProduct::STOCK, n))
            .await
            .unwrap();
    };
    tokio::join!(
        write(1),
        write(2),
        write(3),
        write(4),
        write(5),
        write(6),
        write(7),
        write(8)
    );
    let updates: Vec<_> = trail(repo, p.id)
        .await
        .into_iter()
        .filter(|e| e.operation == "update")
        .map(|e| e.change("stock").unwrap().clone())
        .collect();
    assert_eq!(updates.len(), 8, "{updates:?}");
    let mut last = serde_json::json!(0);
    for change in &updates {
        assert_eq!(change.before.as_ref(), Some(&last), "{updates:?}");
        last = change.after.clone().unwrap();
    }
}

/// An app that adopts `#[rush(audited)]` on a database with migrations: the boot check names the
/// missing audit table, `rush db diff` (`migrations::diff`) plans it, and after `migrate` the
/// boot check passes and the trail works. `dir` is an empty migrations directory. The database
/// has a migration ledger afterwards.
pub async fn case_migrations_plan_the_audit_table(repo: &Repo, dir: &std::path::Path) {
    {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement("DROP TABLE onrush_audit".to_string())
            .exec(&mut conn)
            .await
            .unwrap();
    }
    let missing = repo.check_schema().await.unwrap_err();
    assert!(
        format!("{missing:?}").contains("onrush_audit"),
        "{missing:?}"
    );
    let plan = onrush_orm::migrations::diff(repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(sql.contains("onrush_audit"), "{sql}");
    onrush_orm::migrations::write_migration(dir, "add_audit", &plan).unwrap();
    onrush_orm::migrations::migrate(repo, dir).await.unwrap();
    repo.check_schema().await.unwrap();
    let board = repo
        .create_with::<AuBoard>(Changeset::new().put(AuBoard::TITLE, "M"))
        .await
        .unwrap();
    assert_eq!(repo.audit_log::<AuBoard>(board.id).await.unwrap().len(), 1);
    // The plan of a new database (`rush db baseline`) creates the table too.
    let baseline = onrush_orm::migrations::baseline_plan(repo)
        .unwrap()
        .to_sql();
    assert!(baseline.contains("onrush_audit"), "{baseline}");
}

/// `ScopedTx::create_with` names its actor in the audit row: in an action
/// (`ctx.tx().under(..).create_with(..)`) and in a plain transaction, whose own writer is `System`.
pub async fn case_a_scoped_create_names_its_actor(repo: &Repo) {
    let me = repo.as_actor(user(8));
    let order = me
        .create_with::<AuOrder>(Changeset::new().put(AuOrder::LABEL, "O"))
        .await
        .unwrap();
    me.run(AuOrder::ACTION_ADD_LINE, order.id).await.unwrap();
    let in_tx = repo
        .transaction(async |tx| {
            let mut scoped = tx.as_actor(user(8));
            let mut under = scoped.under::<AuOrder>(order.id).await?;
            under
                .create_with::<AuLine>(Changeset::new().put(AuLine::QTY, 6_i64))
                .await
        })
        .await
        .unwrap();
    let lines = repo
        .query::<AuLine>()
        .filter(AuLine::ORDER_ID.eq(order.id))
        .all()
        .await
        .unwrap();
    assert_eq!(lines.len(), 2);
    for line in &lines {
        let ops: Vec<(String, AuditActor)> = repo
            .audit_log::<AuLine>(line.id)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.operation, e.actor))
            .collect();
        assert_eq!(
            ops,
            [("create".to_string(), user_actor(8))],
            "line {}",
            line.qty
        );
    }
    assert!(lines.iter().any(|l| l.id == in_tx.id));
}

pub async fn case_workspace_reads_and_metadata(repo: &Repo) {
    use onrush_orm::{
        JsonColumn, Writable,
        audit::{AuditMetadata, with_metadata},
    };
    const DOC: JsonColumn<AuOrder, Vec<i64>, Writable> =
        JsonColumn::new(AuOrder::LABEL, |r| &r.label);
    for id in [3, 3, 4] {
        let me = repo.as_actor(user(id));
        let order = me
            .create_with(Changeset::new().put_json(DOC, &vec![id]).unwrap())
            .await
            .unwrap();
        assert_eq!(DOC.read(&order).unwrap(), [id]);
        let db = me.under::<AuOrder>(order.id).await.unwrap();
        let meta = AuditMetadata {
            reason: Some("Correction".into()),
            employee_id: Some(id.to_string()),
            device_id: Some("till".into()),
        };
        let line = with_metadata(
            meta.clone(),
            db.create_with(Changeset::new().put(AuLine::QTY, id)),
        )
        .await
        .unwrap();
        db.update_with(line.id, Changeset::new().put(AuLine::QTY, 1_i64))
            .await
            .unwrap();
        let entries = repo.audit_log::<AuLine>(line.id).await.unwrap();
        assert_eq!(entries[0].metadata, Some(meta));
        assert!(
            entries[0]
                .clone()
                .readable_by::<AuLine>(&user(id))
                .metadata
                .is_none()
        );
        assert!(entries[1].metadata.is_none());
    }
    for (id, count) in [(3, 2), (4, 1), (5, 0)] {
        let actual = repo
            .as_actor(user(id))
            .transaction(async |tx| tx.across::<AuOrder, AuLine>().await?.count().await)
            .await
            .unwrap();
        assert_eq!(actual, count);
        let rows = repo
            .as_actor(user(id))
            .transaction(async |tx| {
                tx.across::<AuOrder, AuLine>()
                    .await?
                    .filter(AuLine::QTY.eq(1_i64))
                    .order_by(AuLine::ID, onrush_orm::SortDir::Asc)
                    .limit(1)
                    .all()
                    .await
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), usize::from(count > 0));
        if let Some(row) = rows.first() {
            let order = repo.fetch_or_404::<AuOrder>(row.order_id).await.unwrap();
            assert_eq!(order.owner_id, id);
        }
    }
}
