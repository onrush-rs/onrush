//! A text field takes a string literal.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(default = true)]
    name: String,
}

fn main() {}
