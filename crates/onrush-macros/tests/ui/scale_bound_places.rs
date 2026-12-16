//! A bound with more places than `scale` can never equal a stored value.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(scale = 2, min = 0.001)]
    price: Decimal,
}

fn main() {}
