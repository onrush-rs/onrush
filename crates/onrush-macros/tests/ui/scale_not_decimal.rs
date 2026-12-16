//! `scale` fixes the places of a `Decimal` field. An `i64` of minor units has two already.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(scale = 2)]
    price: i64,
}

fn main() {}
