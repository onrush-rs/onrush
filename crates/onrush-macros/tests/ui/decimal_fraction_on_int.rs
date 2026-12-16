//! A fractional bound needs a `Decimal` field: an `i64` takes whole numbers.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(min = 0.5)]
    count: i64,
}

fn main() {}
