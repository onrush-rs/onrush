//! A derived child nested under a derived parent must name that parent in its `#[rush(parent)]`
//! relation.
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
struct Page {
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
    #[rush(required)]
    body: String,
    #[rush(parent)]
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

onrush_web::routes! {
    resources "/pages" => derived Page {
        resources "/comments" => derived Comment;
    }
}

fn main() {}
