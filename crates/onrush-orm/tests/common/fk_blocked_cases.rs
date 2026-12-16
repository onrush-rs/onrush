//! A delete that another table still blocks (R3-B2): a `409` that names the blocker. The parent
//! here declares no relation of its own, so a bulk delete takes the plain one-statement path.
//! Shared by the SQLite test (`fk_blocked.rs`) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "fkb_products"]
pub struct FkbProduct {
    #[key]
    #[auto]
    pub id: Uuid,
    pub sku: String,
}

/// Required key to the product, and no `has_many` on the product.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fkb_lines"]
pub struct FkbLine {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    pub product: onrush_orm::BelongsTo<FkbProduct>,
}

/// A second blocker, to see a list of tables.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fkb_stock_moves"]
pub struct FkbStockMove {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    pub product: onrush_orm::BelongsTo<FkbProduct>,
}

/// A blocker with a read rule (an owner column): another actor may not read its rows, so the
/// message names the table and never counts them.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fkb_notes"]
pub struct FkbNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    pub product: onrush_orm::BelongsTo<FkbProduct>,
    #[rush(actor)]
    pub owner_id: Uuid,
}

pub fn register(builder: onrush_orm::RepoBuilder) -> onrush_orm::RepoBuilder {
    builder
        .register::<FkbProduct>()
        .register::<FkbLine>()
        .register::<FkbStockMove>()
        .register::<FkbNote>()
}

pub async fn reset(repo: &Repo) {
    let pg = repo.sql_backend() == Ok(onrush_orm::SqlBackend::Postgres);
    for table in [
        "fkb_raw",
        "fkb_lines",
        "fkb_stock_moves",
        "fkb_notes",
        "fkb_products",
    ] {
        let cascade = if pg { " CASCADE" } else { "" };
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(format!("DROP TABLE IF EXISTS \"{table}\"{cascade}"))
            .exec(&mut conn)
            .await
            .unwrap();
    }
}

async fn product(repo: &Repo, sku: &str) -> FkbProduct {
    repo.create_with(Changeset::<FkbProduct>::new().put(FkbProduct::SKU, sku))
        .await
        .unwrap()
}

async fn line(repo: &Repo, p: &FkbProduct) {
    repo.create_with(Changeset::<FkbLine>::new().put(FkbLine::PRODUCT_ID, p.id))
        .await
        .unwrap();
}

pub async fn cases(repo: &Repo) {
    reset(repo).await;
    repo.sync_schema().await.unwrap();
    let tea = product(repo, "tea").await;
    let free = product(repo, "free").await;
    for _ in 0..3 {
        line(repo, &tea).await;
    }
    repo.create_with(Changeset::<FkbStockMove>::new().put(FkbStockMove::PRODUCT_ID, tea.id))
        .await
        .unwrap();

    // Single destroy and purge: a 409 with the count of each blocking table.
    for err in [
        repo.destroy::<FkbProduct>(tea.id).await.unwrap_err(),
        repo.purge::<FkbProduct>(tea.id).await.unwrap_err(),
    ] {
        assert_eq!(err.status_code(), 409, "{err}");
        assert_eq!(
            err.public_detail().unwrap(),
            "FkbProduct is still used by 3 fkb lines, 1 fkb stock move"
        );
        assert!(!err.to_string().to_lowercase().contains("constraint"));
    }

    // Bulk, no relations on the parent: the plain path.
    let all = repo.query::<FkbProduct>().destroy_all().await.unwrap_err();
    assert_eq!(all.status_code(), 409, "{all}");
    assert!(all.to_string().contains("3 fkb lines"), "{all}");
    let some = repo
        .query::<FkbProduct>()
        .filter(FkbProduct::ID.eq(tea.id))
        .purge_all()
        .await
        .unwrap_err();
    assert_eq!(some.status_code(), 409, "{some}");
    assert_eq!(
        some.public_detail().unwrap(),
        "Some of these fkb products are still used by 3 fkb lines, 1 fkb stock move"
    );
    // A bulk delete of unreferenced rows goes through.
    let rest = repo
        .query::<FkbProduct>()
        .filter(FkbProduct::ID.eq(free.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(rest, 1);
    assert_eq!(repo.count::<FkbProduct>().await.unwrap(), 1);

    // Inside a transaction, on both backends, the transaction stays usable.
    let counted = repo
        .transaction(async |tx| {
            let refused = tx.destroy::<FkbProduct>(tea.id).await.unwrap_err();
            assert_eq!(refused.status_code(), 409);
            tx.count::<FkbProduct>().await
        })
        .await
        .unwrap();
    assert_eq!(counted, 1);

    // A blocker that a read rule guards is named, never counted: the count would tell one
    // actor how many rows of another actor name the product.
    let noted = product(repo, "noted").await;
    for _ in 0..2 {
        repo.create_with(
            Changeset::<FkbNote>::new()
                .put(FkbNote::PRODUCT_ID, noted.id)
                .put(FkbNote::OWNER_ID, Uuid::now_v7()),
        )
        .await
        .unwrap();
    }
    let hidden = repo.destroy::<FkbProduct>(noted.id).await.unwrap_err();
    assert_eq!(hidden.status_code(), 409, "{hidden}");
    assert_eq!(
        hidden.public_detail().unwrap(),
        "FkbProduct is still used by fkb notes"
    );
    repo.query::<FkbNote>().destroy_all().await.unwrap();
    assert!(repo.destroy::<FkbProduct>(noted.id).await.unwrap());

    // A key that no model declares (a table made by hand): the count cannot see it, so the
    // database refuses the delete, and that is still a 409 with the generic message.
    let raw = product(repo, "raw").await;
    run(
        repo,
        "CREATE TABLE \"fkb_raw\" (\"pid\" UUID NOT NULL REFERENCES \"fkb_products\" (\"id\"))",
    )
    .await;
    run(
        repo,
        "INSERT INTO \"fkb_raw\" (\"pid\") SELECT \"id\" FROM \"fkb_products\" WHERE \"sku\" = 'raw'",
    )
    .await;
    let missed = repo.destroy::<FkbProduct>(raw.id).await.unwrap_err();
    assert_eq!(missed.status_code(), 409, "{missed}");
    assert_eq!(
        missed.public_detail().unwrap(),
        "these rows are still used by other records"
    );
    let missed_bulk = repo
        .query::<FkbProduct>()
        .filter(FkbProduct::ID.eq(raw.id))
        .destroy_all()
        .await
        .unwrap_err();
    assert_eq!(missed_bulk.status_code(), 409, "{missed_bulk}");
    run(repo, "DROP TABLE \"fkb_raw\"").await;
    assert!(repo.destroy::<FkbProduct>(raw.id).await.unwrap());

    // Once the blockers go, the product goes.
    repo.query::<FkbLine>().destroy_all().await.unwrap();
    repo.query::<FkbStockMove>().destroy_all().await.unwrap();
    assert!(repo.destroy::<FkbProduct>(tea.id).await.unwrap());
}

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap();
}
