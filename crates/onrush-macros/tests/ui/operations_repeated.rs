//! `#[rush(operations(list, list))]` is a compile error that names the fix.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
#[rush(operations(list, list))]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

fn main() {}
