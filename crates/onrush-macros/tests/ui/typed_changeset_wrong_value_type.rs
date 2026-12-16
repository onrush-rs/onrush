//! A value of the wrong type does not fit the field.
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
    let _ = Changeset::<Post>::new().put(Post::VIEWS, "ten");
}
