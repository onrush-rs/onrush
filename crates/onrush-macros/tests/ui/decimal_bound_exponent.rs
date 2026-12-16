//! A bound is plain digits: an exponent is refused, so the text is never read through a float.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(max = 1e3)]
    rate: Decimal,
}

fn main() {}
