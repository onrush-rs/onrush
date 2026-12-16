//! A `Decimal` has at most 28 places.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(scale = 29)]
    price: Decimal,
}

fn main() {}
