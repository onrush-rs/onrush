//! A related pair of models compiles, and the derive's relationship surface is
//! present: typed `RelationRef` consts for every relation field (kinded `ManyRel` /
//! `OneRel`), the FK column's ordinary `FieldRef`, the query ops (`in_`, `is_null`,
//! `or`/`any_of`), the relation predicates (`any`/`none` on `has_many` handles), and
//! the typed aggregate entry points.
use onrush_orm::{FieldRef, ManyRel, OneRel, RelationRef, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    subtitle: Option<String>,
    views: i64,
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

/// The aggregates and relation predicates typecheck where the field/relation types
/// allow them (compile-pass only — execution is covered in onrush-orm's tests).
async fn typed_query_surface(repo: &Repo) {
    let _ = repo.query::<Post>().sum(Post::VIEWS).await; // i64 → Option<i64>
    let _ = repo.query::<Post>().avg(Post::VIEWS).await; // numeric → Option<f64>
    let _ = repo.query::<Post>().min(Post::TITLE).await; // text min/max is allowed
    let _ = repo.query::<Post>().max(Post::VIEWS).await;
    let _ = repo.query::<Comment>().group_count(Comment::POST_ID).await;
    let _ = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%")))
        .all()
        .await;
    let _ = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::BODY.like("%spam%")))
        .count()
        .await;
}

fn main() {
    // Typed relation handles exist for both sides, carrying the target model type
    // and the relation kind (`ManyRel` is what carries `.any()`/`.none()`).
    let _: RelationRef<Post, Comment, ManyRel> = Post::COMMENTS;
    let _: RelationRef<Comment, Post, OneRel> = Comment::POST;
    assert_eq!(Post::COMMENTS.name(), "comments");
    assert_eq!(Comment::POST.name(), "post");
    let _ = typed_query_surface;

    // The FK column is an ordinary typed field handle — the FK-filter pattern.
    let _: FieldRef<Comment, i64> = Comment::POST_ID;
    let _ = Comment::POST_ID.eq(1);
    let _ = Comment::POST_ID.is_in([1, 2, 3]);

    // The new ops compile where the types allow them.
    let _ = Post::TITLE.is_in(["a", "b"]);
    let _ = Post::SUBTITLE.is_null();
    let _ = Post::SUBTITLE.is_not_null();
    let _ = Post::TITLE.eq("a").or(Post::TITLE.eq("b"));
    let _ = onrush_orm::any_of([Post::TITLE.eq("a"), Post::SUBTITLE.is_null()]);
    let _ = onrush_orm::all_of([Post::TITLE.like("a%"), Post::TITLE.ne("b")]);

    // Relation predicates build composable parent filters.
    let _ = Post::COMMENTS
        .any(Comment::BODY.like("%spam%"))
        .or(Post::COMMENTS.none(Comment::BODY.ne("x")));

    // The relation field is not a writable scalar; the FK column is.
    assert_eq!(<Comment as Resource>::permitted(), &["body", "post_id"]);
}
