//! `skip` drops the column from the write bridge so `put` could not set it; `readonly` needs it.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, skip)]
    published: Option<bool>,
}

fn main() {}
