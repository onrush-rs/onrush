//! `readonly` fields are never validated as client input, so a constraint on one is dead and rejected.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, required)]
    published: bool,
}

fn main() {}
