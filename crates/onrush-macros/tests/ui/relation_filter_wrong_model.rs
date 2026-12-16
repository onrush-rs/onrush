//! The child filter of a relation predicate is typed against the **child** model:
//! quantifying `Post::COMMENTS` with a `Post` filter is a compile error.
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
    let _ = Post::COMMENTS.any(Post::TITLE.eq("x"));
}
