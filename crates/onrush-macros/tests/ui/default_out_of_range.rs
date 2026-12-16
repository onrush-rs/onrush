//! An integer default must fit its type.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(default = 9223372036854775808)]
    level: i64,
}

fn main() {}
