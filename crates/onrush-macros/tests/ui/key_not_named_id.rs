//! The `#[key]` field must be named `id`.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    post_id: i64,
    title: String,
}

fn main() {}
