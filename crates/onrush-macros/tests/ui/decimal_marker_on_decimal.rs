//! `#[rush(decimal)]` marks an `i64` column of minor units. A `Decimal` field is already exact,
//! so the marker is an error that says how to pick: drop it, or declare the field as `i64`.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Ticket {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    name: String,
    #[rush(decimal)]
    price: Decimal,
}

fn main() {}
