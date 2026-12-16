//! A field list with a handle of another model is refused.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    views: i64,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
}

fn main() {
    let params = std::collections::BTreeMap::new();
    let _ = Changeset::<Post>::new().cast(&params, (Post::TITLE, Comment::BODY));
}
