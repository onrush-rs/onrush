//! A default outside `one_of` would fail every create.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(one_of = ["a", "b"], default = "c")]
    kind: String,
}

fn main() {}
