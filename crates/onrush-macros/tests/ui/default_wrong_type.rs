//! A default must fit the written type.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(default = "x")]
    stock: i64,
}

fn main() {}
