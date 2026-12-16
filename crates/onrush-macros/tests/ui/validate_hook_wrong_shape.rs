//! A `#[rush(validate = …)]` hook must be `fn(Changeset) -> Changeset`.
use onrush_orm::{Resource, toasty};

fn not_a_hook(_: i64) -> i64 {
    0
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = not_a_hook)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    title: String,
}

fn main() {}
