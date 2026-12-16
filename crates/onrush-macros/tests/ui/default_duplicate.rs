//! A second `default` is refused.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(default = 1, default = 2)]
    stock: i64,
}

fn main() {}
