//! The parent key must be the parent's key type (Post.id is a Uuid).
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(parent)]
    #[index]
    post_id: i64,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

fn main() {}
