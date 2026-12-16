//! An unknown #[rush(...)] attribute lists the valid vocabulary and suggests the
//! nearest match.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(min_lenght = 3)]
    title: String,
}

fn main() {}
