//! `#[onrush_orm::resource]` expands to the derive trio plus an inserted key, and the
//! relation aliases work on it (`resource_attr_no_prelude.rs` covers the bare form).
use onrush_orm::prelude::*;

/// A post.
#[onrush_orm::resource]
struct Post {
    #[rush(required, max_length = 140)]
    title: String,
    #[has_many]
    comments: HasMany<Comment>,
}

// An explicit key (here an integer one) is left alone; `Clone` is not doubled.
#[onrush_orm::resource]
#[derive(Clone)]
struct Comment {
    #[key]
    #[auto]
    id: i64,
    body: String,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

// The legacy integer key on request.
#[onrush_orm::resource(id = i64)]
struct Counter {
    n: i64,
}

fn main() {
    // The inserted key is a `Uuid`, the explicit one an `i64`, the requested one an `i64`.
    fn id_of<R: Resource>() -> &'static str {
        std::any::type_name::<R::Id>()
    }
    assert!(id_of::<Post>().ends_with("Uuid"));
    assert_eq!(id_of::<Comment>(), "i64");
    assert_eq!(id_of::<Counter>(), "i64");
}
