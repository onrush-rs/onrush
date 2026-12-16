//! `#[rush(scale = N)]` on a `Decimal`, shared by the SQLite test (`decimal_scale.rs`) and the
//! PostgreSQL lane (`postgres.rs`). ADR 0012.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionInput, Changeset, Constraint, Decimal, Error, FieldType, Repo, Resource, Result, actions,
    toasty,
};

pub fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "scaled_items"]
pub struct ScaledItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(required, scale = 2, min = 0, max = "999.99")]
    pub price: Decimal,
    /// Set by the server only.
    #[rush(readonly, scale = 2)]
    pub total: Decimal,
    #[rush(private, scale = 3)]
    pub cost: Option<Decimal>,
    #[rush(scale = 0)]
    pub pieces: Option<Decimal>,
}

/// Pay part of the amount due.
#[derive(ActionInput)]
pub struct Tender {
    /// The cash handed over.
    #[rush(min = 0.01, scale = 2)]
    cash: Decimal,
}

#[actions]
impl ScaledItem {
    /// Add the cash to the total.
    #[action]
    fn tender(&self, input: &Tender) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(ScaledItem::TOTAL, self.total + input.cash))
    }
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn keyed(err: &Error) -> Vec<String> {
    let Error::Validation(errors) = err else {
        panic!("expected a validation error, got {err:?}");
    };
    let shown = errors.localized(|key, _| Some(format!("<{key}>")));
    shown
        .iter()
        .flat_map(|(f, ms)| ms.iter().map(move |m| format!("{f}: {m}")))
        .collect()
}

fn json(item: &ScaledItem) -> serde_json::Value {
    serde_json::to_value(item).unwrap()
}

pub fn schema_cases() {
    let schema = ScaledItem::resource_schema();
    let price = schema.fields.iter().find(|f| f.name == "price").unwrap();
    assert!(price.constraints.contains(&Constraint::Scale(2)));
    assert_eq!(price.field_type, FieldType::Numeric);
    let prop = onrush_orm::schema::json_property(
        &onrush_orm::schema::ActionInputField::column(price, false),
        onrush_orm::schema::JsonDialect::OpenApi,
    );
    // `min = 0`: no minus sign, as on the form input.
    assert_eq!(prop.schema["pattern"], r"^\d+(\.\d{1,2})?$");
    assert_eq!(prop.schema["x-scale"], 2);
    // No `min`: a negative value is allowed.
    let pieces = schema.fields.iter().find(|f| f.name == "pieces").unwrap();
    let unbounded = onrush_orm::schema::json_property(
        &onrush_orm::schema::ActionInputField::column(pieces, true),
        onrush_orm::schema::JsonDialect::Mcp,
    );
    assert_eq!(unbounded.schema["pattern"], r"^-?\d+$");
    let mcp = onrush_orm::schema::json_property(
        &onrush_orm::schema::ActionInputField::column(price, false),
        onrush_orm::schema::JsonDialect::Mcp,
    );
    assert!(mcp.schema.get("x-scale").is_none());
    assert_eq!(mcp.schema["pattern"], r"^\d+(\.\d{1,2})?$");
    assert!(
        mcp.schema["description"]
            .as_str()
            .unwrap()
            .contains("exactly 2 decimal places")
    );
    // The read-only column is on the queryable list, with its scale.
    let total = schema
        .queryable_fields
        .iter()
        .find(|f| f.name == "total")
        .unwrap();
    assert!(total.constraints.contains(&Constraint::Scale(2)));
}

/// `repo` has `ScaledItem` registered, the table is empty.
pub async fn exercise(repo: &Repo) {
    // A client value is padded, never rounded.
    for (input, shown) in [
        ("2.2", "2.20"),
        ("2", "2.00"),
        ("2.500", "2.50"),
        ("0", "0.00"),
    ] {
        let item = repo
            .create::<ScaledItem>(&params(&[("name", "a"), ("price", input)]))
            .await
            .unwrap_or_else(|e| panic!("{input}: {e}"));
        assert_eq!(item.price.to_string(), shown, "{input}");
        assert_eq!(json(&item)["price"], shown);
        let again = repo.fetch::<ScaledItem>(item.id).await.unwrap().unwrap();
        // The serialized value has the scale on every backend (a PostgreSQL zero reads back
        // as `0`, and the serializer pads it).
        assert_eq!(json(&again)["price"], shown, "stored as {shown}");
    }
    // Too many places is a keyed field error. Nothing is rounded or stored.
    let before = repo.count::<ScaledItem>().await.unwrap();
    let err = repo
        .create::<ScaledItem>(&params(&[("name", "b"), ("price", "2.205")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert_eq!(keyed(&err), ["price: <too_many_decimals>"]);
    assert_eq!(repo.count::<ScaledItem>().await.unwrap(), before);
    // The range still applies to the padded value.
    let err = repo
        .create::<ScaledItem>(&params(&[("name", "b"), ("price", "1000")]))
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["price: <number_too_large>"]);

    // A server `put` on a read-only column is padded and checked too.
    let item = repo
        .create_with::<ScaledItem>(
            Changeset::new()
                .put(ScaledItem::NAME, "c")
                .put(ScaledItem::PRICE, dec("1"))
                .put(ScaledItem::TOTAL, 7_i64)
                .put(ScaledItem::COST, dec("1.5")),
        )
        .await
        .unwrap();
    assert_eq!(item.total.to_string(), "7.00");
    assert_eq!(item.cost.unwrap().to_string(), "1.500");
    // `private` hides the cost from the output; the readonly total shows.
    assert_eq!(json(&item)["total"], "7.00");
    assert!(json(&item).get("cost").is_none());
    let err = repo
        .update_with::<ScaledItem>(
            item.id,
            Changeset::new().put(ScaledItem::TOTAL, dec("1.005")),
        )
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["total: <too_many_decimals>"]);
    let err = repo
        .update_with::<ScaledItem>(
            item.id,
            Changeset::new().put(ScaledItem::COST, dec("0.0005")),
        )
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["cost: <too_many_decimals>"]);
    // A whole-number scale.
    let err = repo
        .update_with::<ScaledItem>(
            item.id,
            Changeset::new().put(ScaledItem::PIECES, Some(dec("2.5"))),
        )
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["pieces: <too_many_decimals>"]);
    let item = repo
        .update_with::<ScaledItem>(
            item.id,
            Changeset::new().put(ScaledItem::PIECES, Some(dec("12.0"))),
        )
        .await
        .unwrap();
    assert_eq!(item.pieces.unwrap().to_string(), "12");

    // A bulk write pads too.
    let n = repo
        .query::<ScaledItem>()
        .filter(ScaledItem::NAME.eq("c"))
        .update_all(Changeset::new().put(ScaledItem::TOTAL, dec("3.1")))
        .await
        .unwrap();
    assert_eq!(n, 1);
    let item = repo.fetch::<ScaledItem>(item.id).await.unwrap().unwrap();
    assert_eq!(item.total.to_string(), "3.10");
    // A comparison does not care about the stored scale.
    let hit = repo
        .query::<ScaledItem>()
        .filter(ScaledItem::TOTAL.eq(dec("3.1")))
        .count()
        .await
        .unwrap();
    assert_eq!(hit, 1);

    // The action input pads and checks like a column.
    let done = repo
        .run_with_args(
            ScaledItem::ACTION_TENDER,
            item.id,
            &params(&[("cash", "5.5")]),
        )
        .await
        .unwrap();
    assert_eq!(done.total.to_string(), "8.60");
    let err = repo
        .run_with_args(
            ScaledItem::ACTION_TENDER,
            item.id,
            &params(&[("cash", "5.555")]),
        )
        .await
        .unwrap_err();
    assert_eq!(keyed(&err), ["cash: <too_many_decimals>"]);
}

/// A row that holds a value with fewer places than the column declares (written before the
/// scale, or by another tool) reads and serializes padded. A value with more places is
/// shown as stored: a read never rounds. SQLite only (the raw text is the stored form).
pub async fn exercise_legacy_rows(repo: &Repo) {
    let item = repo
        .create::<ScaledItem>(&params(&[("name", "legacy"), ("price", "1")]))
        .await
        .unwrap();
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement("UPDATE scaled_items SET price = '2.2' WHERE name = 'legacy'")
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let row = repo.fetch::<ScaledItem>(item.id).await.unwrap().unwrap();
    assert_eq!(json(&row)["price"], "2.20");
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement("UPDATE scaled_items SET price = '2.2345' WHERE name = 'legacy'")
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    let row = repo.fetch::<ScaledItem>(item.id).await.unwrap().unwrap();
    assert_eq!(json(&row)["price"], "2.2345");
}
