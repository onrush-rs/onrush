//! A parent policy must filter rows in SQL, even on the exact SQLite decimal path.
use onrush_orm::{Json, Result, prelude::*, resource};
use std::sync::atomic::{AtomicUsize, Ordering};

static DECODED: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, serde::Serialize)]
struct Profile(String);

impl<'de> serde::Deserialize<'de> for Profile {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        DECODED.fetch_add(1, Ordering::Relaxed);
        String::deserialize(d).map(Self)
    }
}
#[resource(id=i64)]
struct Shop {
    #[rush(actor)]
    owner_id: i64,
    #[rush(private)]
    profile: Json<Profile>,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[has_many]
    receipts: HasMany<Receipt>,
}
#[resource(id=i64)]
struct Receipt {
    #[rush(parent)]
    #[index]
    shop_id: i64,
    #[belongs_to(key=shop_id,references=id)]
    shop: BelongsTo<Shop>,
    #[rush(actor)]
    cashier: i64,
    total: Decimal,
}
#[tokio::test]
async fn across_checks_both_owners_and_skips_deleted_parents_without_decoding_them() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    for (owner, cashier, total, deleted) in [
        (1_i64, 1_i64, "11.00", false),
        (1, 1, "9.99", false),
        (1, 2, "100", false),
        (2, 1, "111", false),
        (1, 1, "112", true),
    ] {
        let shop = repo
            .create_with(
                Changeset::new()
                    .put(Shop::OWNER_ID, owner)
                    .put_json(Shop::PROFILE, &Profile("private".into()))?,
            )
            .await?;
        repo.create_with(
            Changeset::new()
                .put(Receipt::SHOP_ID, shop.id)
                .put(Receipt::CASHIER, cashier)
                .put(Receipt::TOTAL, total.parse::<Decimal>().unwrap()),
        )
        .await?;
        if deleted {
            repo.destroy::<Shop>(shop.id).await?;
        }
    }
    // Count only the reads below. The writes above returned complete rows.
    DECODED.store(0, Ordering::Relaxed);
    for (actor, expected) in [(1_i64, 2), (2, 0), (3, 0)] {
        repo.as_actor(Actor::user(actor))
            .transaction(async |tx| {
                let visible = tx.across::<Shop, Receipt>().await?.count().await?;
                assert_eq!(visible, expected);
                let rows = tx
                    .across::<Shop, Receipt>()
                    .await?
                    .filter(Receipt::TOTAL.gt(Decimal::from(10)))
                    .order_by(Receipt::TOTAL, SortDir::Desc)
                    .limit(2)
                    .all()
                    .await?;
                assert_eq!(rows.len(), usize::from(actor == 1));
                if let Some(row) = rows.first() {
                    assert_eq!(row.total, Decimal::from(11));
                }
                Ok(())
            })
            .await?;
    }
    assert_eq!(DECODED.load(Ordering::Relaxed), 0);
    Ok(())
}
