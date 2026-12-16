//! Same contradiction as min_max_contradiction.rs, for the text-length bounds.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(min_length = 10, max_length = 5)]
    title: String,
}

fn main() {}
