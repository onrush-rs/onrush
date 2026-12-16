//! `#[rush(operations(list, fetch))]` is a compile error that names the fix.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
#[rush(operations(list, fetch))]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

fn main() {}
