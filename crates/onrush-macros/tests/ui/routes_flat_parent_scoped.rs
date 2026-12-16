//! A resource with `#[rush(parent)]` is mounted only nested: a flat derived mount would leave
//! its parent key unscoped, so it does not compile.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: HasMany<Comment>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(parent)]
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

onrush_web::routes! {
    resources "/comments" => derived Comment;
}

fn main() {}
