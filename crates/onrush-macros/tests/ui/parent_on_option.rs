//! A nested resource always has a parent: the key is not an Option.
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
    post_id: Option<Uuid>,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Option<Post>>,
}

fn main() {}
