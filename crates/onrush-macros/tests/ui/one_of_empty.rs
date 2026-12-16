//! `one_of` with no values would reject every input forever: a compile error.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(one_of = [])]
    status: String,
}

fn main() {}
