//! Every writability class works where the class does not matter, and each class does what
//! ADR 0006 says: a filter, `order_by`, a read and an error accept all three; `put` takes
//! `Writable` and `ServerSet` handles; `cast` takes a tuple of `Writable` handles.
use onrush_orm::prelude::*;
use onrush_orm::{Managed, Query, ServerSet, Writable};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    views: i64,
    #[rush(readonly)]
    published: bool,
    #[rush(private)]
    token: Option<String>,
    #[rush(actor)]
    author_id: Uuid,
    #[rush(attachment)]
    cover: Option<String>,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(skip)]
    note: Option<String>,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(parent)]
    post_id: Uuid,
    body: String,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}

// Generic code over a handle names `W` and takes every class.
fn newest<R: Resource, T, W>(q: Query<'_, R>, f: FieldRef<R, T, W>) -> Query<'_, R> {
    q.order_by(f, SortDir::Desc)
}

fn main() {
    // The class of each const.
    let _: FieldRef<Post, Uuid, Managed> = Post::ID;
    let _: FieldRef<Post, String, Writable> = Post::TITLE;
    let _: FieldRef<Post, i64> = Post::VIEWS;
    let _: FieldRef<Post, bool, ServerSet> = Post::PUBLISHED;
    let _: FieldRef<Post, Option<String>, ServerSet> = Post::TOKEN;
    let _: FieldRef<Post, Uuid, ServerSet> = Post::AUTHOR_ID;
    let _: FieldRef<Post, Option<String>, ServerSet> = Post::COVER;
    let _: FieldRef<Post, i64, Managed> = Post::CREATED_AT;
    let _: FieldRef<Post, i64, Managed> = Post::UPDATED_AT;
    let _: FieldRef<Post, Option<String>, Managed> = Post::NOTE;
    let _: FieldRef<Post, Option<i64>, Managed> = Post::DELETED_AT;
    let _: FieldRef<Comment, Uuid, ServerSet> = Comment::POST_ID;
    let _: FieldRef<Comment, String> = Comment::BODY;

    // The runtime list agrees with the `Writable` handles.
    assert_eq!(<Post as Resource>::permitted(), &["title", "views"]);
    assert_eq!(Post::__RUSH_WRITABLE, &["title", "views"]);

    // Filters and `order_by` take every class.
    let repo_less = || -> Vec<Filter<Post>> {
        vec![
            Post::ID.ne(Uuid::nil()),
            Post::TITLE.eq("x"),
            Post::PUBLISHED.eq(true),
            Post::TOKEN.is_null(),
            Post::AUTHOR_ID.eq(Uuid::nil()),
            Post::COVER.is_not_null(),
            Post::CREATED_AT.gt(1),
            Post::UPDATED_AT.lt(2),
            Post::NOTE.is_null(),
            Post::DELETED_AT.is_null(),
        ]
    };
    let _ = repo_less;
    let _ = newest::<Post, Uuid, Managed>;
    let _ = newest::<Post, bool, ServerSet>;
    let _ = newest::<Post, String, Writable>;

    // Reads and errors take every class; a rule needs a settable one.
    let cs = Changeset::<Post>::new()
        .put(Post::TITLE, "a")
        .put(Post::VIEWS, 1)
        .put(Post::PUBLISHED, true)
        .put(Post::TOKEN, Some("secret".to_string()))
        .put(Post::AUTHOR_ID, Uuid::nil())
        .put(Post::COVER, Some("key".to_string()))
        .validate_required((Post::TITLE, Post::PUBLISHED, Post::AUTHOR_ID))
        .validate_length(Post::TITLE, Some(1), Some(10))
        .validate_confirmation(Post::TITLE, Post::TITLE);
    let _ = cs.get(Post::ID);
    let _ = cs.get(Post::CREATED_AT);
    let _ = cs.change(Post::PUBLISHED);
    let _ = cs.has_change(Post::DELETED_AT);
    let _ = cs.errors_on(Post::UPDATED_AT);
    let _ = cs.clone().add_error(Post::ID, "no");
    let _ = cs.clone().add_error(Post::NOTE, "no");
    let _ = cs.add_error(Post::AUTHOR_ID, "no");

    // `cast` takes one writable handle, a tuple of them, or erased writable handles.
    let params = std::collections::BTreeMap::new();
    let _ = Changeset::<Post>::new().cast(&params, Post::TITLE);
    let _ = Changeset::<Post>::new().cast(&params, (Post::TITLE, Post::VIEWS));
    let _ = Changeset::<Post>::new().cast(&params, [Post::TITLE.any(), Post::VIEWS.any()]);
    let _ = Changeset::<Post>::new().validate_required([Post::TITLE.any()]);
}
