//! `live;` listed twice on a nested derived child is a mistake worth a message.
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
    #[index]
    #[rush(parent)]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

onrush_web::routes! {
    resources "/posts" => derived Post {
        resources "/comments" => derived Comment { live; live; };
    }
}

fn main() {}
