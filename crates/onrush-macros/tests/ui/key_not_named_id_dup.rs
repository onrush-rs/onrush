//! A non-key `id` column already exists: the error says to make it the `#[key]`.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    pk: i64,
    #[unique]
    id: i64,
    title: String,
}

fn main() {}
