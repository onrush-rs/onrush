//! `#[rush(readonly)]` with `datetime` and `decimal` (ADR 0012): client input never reaches the
//! column, a server `put` sets it, it serializes and filters like any other typed column.

use onrush_orm::{
    Changeset, FieldType, Repo, Resource, ResourceSchema, SortDir, toasty, uuid::Uuid,
};
use std::collections::BTreeMap;

#[derive(Clone, toasty::Model, Resource)]
#[table = "readonly_marker_items"]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(readonly, datetime)]
    paid_at: Option<i64>,
    #[rush(readonly, decimal)]
    fee: i64,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn a_readonly_datetime_and_decimal_are_server_set_and_typed() {
    let schema: &ResourceSchema = Payment::resource_schema();
    // Not client-writable, but queryable with their own types.
    assert!(
        schema
            .fields
            .iter()
            .all(|f| f.name != "paid_at" && f.name != "fee")
    );
    let queryable = |name: &str| {
        schema
            .queryable_fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.field_type)
    };
    assert_eq!(queryable("paid_at"), Some(FieldType::DateTime));
    assert_eq!(queryable("fee"), Some(FieldType::Decimal));

    let repo = Repo::builder()
        .register::<Payment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // A client value for the readonly columns is dropped.
    let made = repo
        .create::<Payment>(&params(&[
            ("note", "a"),
            ("paid_at", "2026-01-01"),
            ("fee", "9.99"),
        ]))
        .await
        .unwrap();
    assert_eq!((made.paid_at, made.fee), (None, 0));

    // The server sets them with `put`.
    let paid = repo
        .create_with::<Payment>(
            Changeset::new()
                .put(Payment::NOTE, "b")
                .put(Payment::PAID_AT, Some(1_800_000_000))
                .put(Payment::FEE, 250),
        )
        .await
        .unwrap();
    assert_eq!((paid.paid_at, paid.fee), (Some(1_800_000_000), 250));
    let json = serde_json::to_value(&paid).unwrap();
    assert_eq!(json["paid_at"], 1_800_000_000);
    assert_eq!(json["fee"], 250);

    // And they filter and sort.
    let rows = repo
        .query::<Payment>()
        .filter(Payment::FEE.gt(100))
        .order_by(Payment::PAID_AT, SortDir::Desc)
        .all()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].note, "b");
}
