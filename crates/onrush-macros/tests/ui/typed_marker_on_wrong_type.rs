//! `#[rush(datetime)]`/`#[rush(decimal)]` reinterpret an *i64* column (epoch seconds /
//! minor units). On any other type the convention can't hold — a String can't carry
//! epoch math, and an f64 amount is exactly the float-for-money trap the marker
//! exists to prevent. Every misuse is reported at once, each at its attribute.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Ticket {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    name: String,
    #[rush(datetime)]
    starts_at: String,
    #[rush(decimal)]
    price: f64,
}

fn main() {}
