//! A `readonly` field with a rule and a default: the default must satisfy the rule, because a
//! create that does not `put` the field stores it.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, one_of = ["open", "paid"], default = "draft")]
    status: String,
    #[rush(readonly, min = 1, default = 0)]
    lane: i64,
}

fn main() {}
