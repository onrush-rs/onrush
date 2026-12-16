//! A blank default on a required text field never creates a row.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, default = " ")]
    name: String,
}

fn main() {}
