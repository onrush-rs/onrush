//! `Decimal` as an action argument, both ways: a field of an `#[derive(ActionInput)]` struct
//! and a column named in `#[action(args(..))]`. Shared by the SQLite test (`decimal_action.rs`)
//! and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionInput, Changeset, Constraint, Decimal, Error, FieldType, Repo, Resource, Result, actions,
    toasty,
};

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

/// Take an amount off the price.
#[derive(ActionInput)]
pub struct Discount {
    /// The amount to subtract.
    #[rush(min = 0)]
    amount: Decimal,
    /// An optional extra: a fractional, negative-to-positive range.
    #[rush(min = "-0.5", max = 0.5)]
    surcharge: Option<Decimal>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dec_orders"]
pub struct DecOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub price: Decimal,
}

#[actions]
impl DecOrder {
    /// Subtract the discount, add the surcharge.
    #[action]
    fn discount(&self, input: &Discount) -> Result<Changeset<Self>> {
        let after = self.price - input.amount + input.surcharge.unwrap_or(Decimal::ZERO);
        Ok(Changeset::new().put(DecOrder::PRICE, after))
    }

    /// Reprice.
    #[action(args(DecOrder::PRICE))]
    fn reprice(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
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

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub async fn exercise(repo: &Repo) {
    let order = repo
        .create::<DecOrder>(&params(&[("price", "19.99")]))
        .await
        .unwrap();

    // Exact arithmetic: 19.99 - 0.01 + 0.005, which an f64 would not keep.
    let done = repo
        .run_with_args(
            DecOrder::ACTION_DISCOUNT,
            order.id,
            &params(&[("amount", "0.01"), ("surcharge", "0.005")]),
        )
        .await
        .unwrap();
    assert_eq!(done.price, dec("19.985"));
    let again = repo.fetch::<DecOrder>(order.id).await.unwrap().unwrap();
    assert_eq!(again.price.to_string(), "19.985");

    // A blank optional is absent.
    let done = repo
        .run_with_args(
            DecOrder::ACTION_DISCOUNT,
            order.id,
            &params(&[("amount", "1"), ("surcharge", " ")]),
        )
        .await
        .unwrap();
    assert_eq!(done.price, dec("18.985"));

    // Junk, a bound and a missing value are keyed errors that name the input.
    for (bad, expect) in [
        ("1e2", "amount: <not_a_decimal>"),
        ("-1", "amount: <number_too_small>"),
    ] {
        let err = repo
            .run_with_args(
                DecOrder::ACTION_DISCOUNT,
                order.id,
                &params(&[("amount", bad)]),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 422, "{bad}");
        assert_eq!(keyed(&err), [expect], "{bad}");
    }
    // An optional input with fractional bounds: checked when sent, skipped when absent.
    for (bad, expect) in [
        ("0.51", "surcharge: <number_too_large>"),
        (
            "-0.5000000000000000000000000001",
            "surcharge: <number_too_small>",
        ),
    ] {
        let err = repo
            .run_with_args(
                DecOrder::ACTION_DISCOUNT,
                order.id,
                &params(&[("amount", "0"), ("surcharge", bad)]),
            )
            .await
            .unwrap_err();
        assert_eq!(keyed(&err), [expect], "{bad}");
    }
    let edge = repo
        .run_with_args(
            DecOrder::ACTION_DISCOUNT,
            order.id,
            &params(&[("amount", "0"), ("surcharge", "-0.500")]),
        )
        .await
        .unwrap();
    assert_eq!(edge.price, dec("18.485"));
    let err = repo
        .run_with_args(DecOrder::ACTION_DISCOUNT, order.id, &params(&[]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert_eq!(keyed(&err), ["amount: <missing_argument>"]);

    // The column argument casts the same way.
    let done = repo
        .run_with_args(
            DecOrder::ACTION_REPRICE,
            order.id,
            &params(&[("price", "7.250")]),
        )
        .await
        .unwrap();
    assert_eq!(done.price.to_string(), "7.250");
    let err = repo
        .run_with_args(
            DecOrder::ACTION_REPRICE,
            order.id,
            &params(&[("price", "seven")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert_eq!(keyed(&err), ["price: <not_a_decimal>"]);

    // The schema lists the input as a decimal with its bound.
    let spec = DecOrder::resource_schema()
        .actions
        .iter()
        .find(|a| a.name == "discount")
        .expect("the action");
    let fields: Vec<_> = DecOrder::resource_schema().action_inputs(spec).collect();
    let amount = fields.iter().find(|f| f.field.name == "amount").unwrap();
    assert_eq!(amount.field.field_type, FieldType::Numeric);
    assert!(
        amount
            .field
            .constraints
            .contains(&Constraint::MinNumeric("0"))
    );
    let surcharge = fields.iter().find(|f| f.field.name == "surcharge").unwrap();
    assert!(surcharge.nullable);
    assert!(
        surcharge
            .field
            .constraints
            .contains(&Constraint::MaxNumeric("0.5"))
    );
    let prop = onrush_orm::schema::json_property(amount, onrush_orm::schema::JsonDialect::Mcp);
    assert_eq!(prop.schema["type"], "string");
    assert_eq!(prop.schema["format"], "decimal");
    assert!(prop.schema["pattern"].as_str().unwrap().contains(r"\d"));
}
