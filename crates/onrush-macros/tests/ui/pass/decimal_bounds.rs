//! A `Decimal` field takes whole, fractional and string bounds, negative ones too.
use onrush_orm::{Constraint, Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min = 0.01, max = "999.99")]
    price: Decimal,
    #[rush(min = -5, max = 5)]
    delta: Option<Decimal>,
    // 28 places: the smallest step that a `Decimal` has.
    #[rush(min = "0.0000000000000000000000000001")]
    tiny: Decimal,
    #[rush(min = 0, max = 100)]
    count: i64,
}

fn main() {
    let schema = Item::resource_schema();
    let price = schema.fields.iter().find(|f| f.name == "price").unwrap();
    assert!(price.constraints.contains(&Constraint::MinNumeric("0.01")));
    assert!(price.constraints.contains(&Constraint::MaxNumeric("999.99")));
    let delta = schema.fields.iter().find(|f| f.name == "delta").unwrap();
    assert!(delta.constraints.contains(&Constraint::MinNumeric("-5")));
    let count = schema.fields.iter().find(|f| f.name == "count").unwrap();
    assert!(count.constraints.contains(&Constraint::Max(100)));
}
