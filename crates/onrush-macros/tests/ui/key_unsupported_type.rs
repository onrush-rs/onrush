//! The `#[key]` field must be `i64`, `Uuid` or a `#[onrush::id]` newtype.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    id: String,
    title: String,
}

fn main() {}
