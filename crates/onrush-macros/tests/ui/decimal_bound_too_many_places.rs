//! A `Decimal` bound has at most 28 digits in all.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(max = "0.00000000000000000000000000001")]
    rate: Decimal,
}

fn main() {}
