//! A `Decimal` range with `min` above `max` can never pass: the derive refuses it, comparing exactly.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(min = 0.10, max = "0.099")]
    price: Decimal,
}

fn main() {}
