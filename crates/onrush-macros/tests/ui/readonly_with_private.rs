//! `readonly` keeps the column serialized; `private` hides it. They contradict.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, private)]
    published: bool,
}

fn main() {}
