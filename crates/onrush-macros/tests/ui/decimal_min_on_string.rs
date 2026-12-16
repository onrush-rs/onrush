//! A `Decimal` takes `min`/`max` (exact bounds); a `String` does not.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Ticket {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min = 0, max = 99)]
    price: Decimal,
    #[rush(min = 0)]
    name: String,
}

fn main() {}
