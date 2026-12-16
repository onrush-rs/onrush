//! A default longer than `max_length` would fail every create.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(max_length = 3, default = "abcd")]
    code: String,
}

fn main() {}
