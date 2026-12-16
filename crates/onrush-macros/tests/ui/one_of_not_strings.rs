//! `one_of` takes string literals.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(one_of = [1, 2])]
    status: String,
}

fn main() {}
