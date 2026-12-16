//! A `private` field is not relaxed: a rule there still validates nothing.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, private, one_of = ["open", "paid"])]
    status: Option<String>,
}

fn main() {}
