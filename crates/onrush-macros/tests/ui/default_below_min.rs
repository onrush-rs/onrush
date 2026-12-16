//! A default below `min` would fail every create that relies on it.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(min = 5, default = 1)]
    stock: i64,
}

fn main() {}
