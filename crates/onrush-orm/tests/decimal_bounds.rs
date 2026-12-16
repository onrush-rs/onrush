//! Fractional `min`/`max` on a `Decimal` field: exact validation on every write path, the
//! bounds in the schema as strings, and the typed `validate_number` that agrees.

use std::collections::BTreeMap;
use std::str::FromStr;

use onrush_orm::{Changeset, Constraint, Decimal, Error, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "dec_bounds"]
struct DecBound {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min = 0.01, max = "999.99")]
    price: Decimal,
    #[rush(min = -0.5, max = 0.5)]
    delta: Option<Decimal>,
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn params(price: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("price".to_string(), price.to_string())])
}

#[test]
fn the_schema_carries_the_bounds_as_strings() {
    let schema = DecBound::resource_schema();
    let field = |n: &str| schema.fields.iter().find(|f| f.name == n).unwrap();
    let price = field("price");
    assert!(price.constraints.contains(&Constraint::MinNumeric("0.01")));
    assert!(
        price
            .constraints
            .contains(&Constraint::MaxNumeric("999.99"))
    );
    let delta = field("delta");
    assert!(delta.constraints.contains(&Constraint::MinNumeric("-0.5")));
    // On the wire a bound is a string, like the value that it bounds.
    let json = serde_json::to_value(price.constraints).unwrap();
    assert!(json.to_string().contains(r#"{"min":"0.01"}"#), "{json}");
    assert!(json.to_string().contains(r#"{"max":"999.99"}"#), "{json}");
}

#[test]
fn the_changeset_compares_exactly() {
    let check = |text: &str| {
        let cs = DecBound::changeset(&params(text));
        cs.errors().get("price").map(<[String]>::to_vec)
    };
    for ok in ["0.01", "0.010", "1", "999.99", "999.990", " 500 "] {
        assert_eq!(check(ok), None, "{ok}");
    }
    // One place below the minimum, and a 28-place value that a float would round away.
    for low in ["0.009", "0", "-1", "0.0099999999999999999999999999"] {
        assert_eq!(
            check(low),
            Some(vec!["must be greater than or equal to 0.01".to_string()]),
            "{low}"
        );
    }
    for high in ["999.991", "1000", "999.9900000000000000000000001"] {
        assert_eq!(
            check(high),
            Some(vec!["must be less than or equal to 999.99".to_string()]),
            "{high}"
        );
    }
}

#[test]
fn the_typed_rule_agrees_with_the_derived_one() {
    for text in ["0.009", "0.01", "999.99", "999.9900000000000000000000001"] {
        let derived = DecBound::changeset(&params(text));
        let typed = Changeset::<DecBound>::new()
            .put(DecBound::PRICE, dec(text))
            .validate_number(DecBound::PRICE, Some(dec("0.01")), Some(dec("999.99")));
        assert_eq!(
            derived.errors().get("price").map(<[String]>::to_vec),
            Some(typed.errors_on(DecBound::PRICE).to_vec()).filter(|v| !v.is_empty()),
            "{text}"
        );
    }
}

#[tokio::test]
async fn every_write_path_enforces_the_bounds() {
    let repo = Repo::builder()
        .register::<DecBound>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let row = repo.create::<DecBound>(&params("0.01")).await.unwrap();
    assert_eq!(row.price.to_string(), "0.01");
    let low = repo.create::<DecBound>(&params("0.009")).await;
    assert!(matches!(low, Err(Error::Validation(_))), "{low:?}");
    // A server `put` is checked too.
    let put = repo
        .update_with::<DecBound>(row.id, Changeset::new().put(DecBound::PRICE, dec("1000")))
        .await;
    assert!(matches!(put, Err(Error::Validation(_))), "{put:?}");
    let ok = repo
        .update::<DecBound>(row.id, &params("999.99"))
        .await
        .unwrap();
    assert_eq!(ok.price, dec("999.99"));
    let delta = BTreeMap::from([
        ("price".to_string(), "1".to_string()),
        ("delta".to_string(), "-0.51".to_string()),
    ]);
    assert!(matches!(
        repo.create::<DecBound>(&delta).await,
        Err(Error::Validation(_))
    ));
}
