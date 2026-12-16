//! Relation predicates quantify over a collection, so they exist only on `has_many`
//! handles: `.any()` on the `belongs_to` side is a method-not-found error (filter on
//! the FK column instead).
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    body: String,
    #[index]
    post_id: i64,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

fn main() {
    let _ = Comment::POST.any(Post::TITLE.eq("x"));
}
