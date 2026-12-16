//! A default with more places than `scale` is refused.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(scale = 2, default = "1.234")]
    price: Decimal,
}

fn main() {}
