//! Relationships through the rush surface: the FK-filter pattern (`Comment::POST_ID`
//! is an ordinary typed field handle), `preload(...)` eager loading (Toasty's
//! `include`, executed inside the same query — no per-row follow-up queries), and the
//! explicit-error paths for everything outside the supported set.
//!
//! Also pins the **destroy behavior** the framework documents. What happens to children on
//! parent destroy is decided by Toasty's *engine*, from the declared relation shape, and by
//! the FOREIGN KEY that onrush writes for each `belongs_to` (0.30, ADR 0021):
//!
//! - parent declares `#[has_many]`, child FK non-nullable → children are
//!   **cascade-deleted** (a separate DELETE in the same execution plan);
//! - parent declares `#[has_many]`, child FK nullable (`Option<i64>`) → the FK is
//!   **nullified** (`UPDATE … SET fk = NULL`);
//! - parent does **not** declare `#[has_many]` (one-sided `belongs_to`) → the FOREIGN KEY
//!   refuses the delete of a parent that still has children (a `409` that names them).
//!
//! These assertions exist so a Toasty upgrade that changes any of this fails loudly
//! here, forcing the docs and examples to be revisited.
//!
//! Tests that order by the key rely on uuid v7 creation order: toasty mints `#[auto]` Uuid
//! keys with `Uuid::now_v7()`, which sorts in creation order within a process.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{RelationRef, Repo, Resource, SortDir, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Two posts; the first has two comments, the second has one, plus a third post with
/// none — the shape every test below reads.
async fn seeded_repo() -> (Repo, Uuid, Uuid, Uuid) {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let a: Post = repo.create(&params(&[("title", "Alpha")])).await.unwrap();
    let b: Post = repo.create(&params(&[("title", "Beta")])).await.unwrap();
    let c: Post = repo.create(&params(&[("title", "Gamma")])).await.unwrap();
    for (body, post) in [("first!", a.id), ("second", a.id), ("on beta", b.id)] {
        repo.create::<Comment>(&params(&[("body", body), ("post_id", &post.to_string())]))
            .await
            .unwrap();
    }
    (repo, a.id, b.id, c.id)
}

// --- the FK-filter pattern: the blessed way to load one parent's children ---------

#[tokio::test]
async fn fk_column_is_an_ordinary_typed_field_handle() {
    let (repo, a, _, _) = seeded_repo().await;

    // `Comment::POST_ID` exists because the FK is a plain scalar column — so the
    // standard query builder covers "children of this parent", pushed to SQL.
    let comments = repo
        .query::<Comment>()
        .filter(Comment::POST_ID.eq(a))
        .order_by(Comment::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0].body, "first!");
    assert!(comments.iter().all(|c| c.post_id == a));

    // …and the count form for "how many children".
    let n = repo
        .query::<Comment>()
        .filter(Comment::POST_ID.eq(a))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn fk_column_is_mass_assignable_and_in_the_schema() {
    // The relation *field* is excluded from the writable set; the FK *column* is a
    // normal writable attribute (that's how forms/controllers set it).
    assert_eq!(<Comment as Resource>::permitted(), &["body", "post_id"]);
    let schema = <Comment as Resource>::resource_schema();
    let rel = schema
        .relationships
        .iter()
        .find(|r| r.name == "post")
        .unwrap();
    assert_eq!(rel.target, "Post");
    assert_eq!(rel.foreign_key, Some("post_id"));
}

// --- preload: eager loading without N+1 --------------------------------------------

#[tokio::test]
async fn preload_has_many_loads_children_with_the_parents() {
    let (repo, a, b, c) = seeded_repo().await;

    let posts = repo
        .query::<Post>()
        .preload(Post::COMMENTS)
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(posts.len(), 3);

    // Every row's deferred relation is loaded — `.get()` would panic otherwise.
    let by_id: Vec<(Uuid, &Vec<Comment>)> =
        posts.iter().map(|p| (p.id, p.comments.get())).collect();
    let comments_of = |id: Uuid| &by_id.iter().find(|(pid, _)| *pid == id).unwrap().1;
    assert_eq!(comments_of(a).len(), 2);
    assert_eq!(comments_of(b).len(), 1);
    assert_eq!(comments_of(b)[0].body, "on beta");
    // A parent with no children gets an empty (but *loaded*) collection.
    assert!(comments_of(c).is_empty());
}

#[tokio::test]
async fn without_preload_the_deferred_relation_is_unloaded() {
    let (repo, ..) = seeded_repo().await;
    // The honest baseline: a plain query leaves `Deferred` fields unloaded (reading
    // one with `.get()` panics) — preloading is opt-in, never implicit.
    let posts = repo.query::<Post>().all().await.unwrap();
    assert!(posts.iter().all(|p| p.comments.is_unloaded()));
}

#[tokio::test]
async fn preload_belongs_to_loads_the_parent_with_each_child() {
    let (repo, a, ..) = seeded_repo().await;

    let comments = repo
        .query::<Comment>()
        .preload(Comment::POST)
        .filter(Comment::POST_ID.eq(a))
        .all()
        .await
        .unwrap();
    assert_eq!(comments.len(), 2);
    for comment in &comments {
        assert_eq!(comment.post.get().title, "Alpha");
    }
}

#[tokio::test]
async fn preload_composes_with_filters_order_and_limit() {
    let (repo, a, ..) = seeded_repo().await;
    let page = repo
        .query::<Post>()
        .preload(Post::COMMENTS)
        .filter(Post::ID.eq(a))
        .order_by(Post::ID, SortDir::Desc)
        .limit(1)
        .all()
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].comments.get().len(), 2);
}

#[tokio::test]
async fn hand_built_relation_ref_with_a_typo_is_a_named_error() {
    let (repo, ..) = seeded_repo().await;
    // Unreachable through the derived consts; a hand-built handle is checked at
    // execution and names the model, the bogus relation, and the fix.
    let bogus: RelationRef<Post, Comment> = RelationRef::new("commentz");
    let err = repo.query::<Post>().preload(bogus).all().await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(!err.is_public());
    let msg = err.to_string();
    assert!(msg.contains("commentz") && msg.contains("Post"), "{msg}");
    assert!(
        msg.contains("RelationRef") || msg.contains("relation"),
        "{msg}"
    );
}

// --- destroy: the honest cascade/nullify/orphan matrix -----------------------------

#[tokio::test]
async fn declared_has_many_with_non_nullable_fk_cascades_on_destroy() {
    let (repo, a, b, _) = seeded_repo().await;

    // Both sides declared + non-nullable FK: Toasty's engine deletes the children as
    // part of the parent delete (an engine-planned DELETE, not a database FK
    // constraint — the DDL carries none). Other posts' comments are untouched.
    assert!(repo.destroy::<Post>(a).await.unwrap());
    assert_eq!(
        repo.query::<Comment>()
            .filter(Comment::POST_ID.eq(a))
            .count()
            .await
            .unwrap(),
        0,
        "children of a declared has_many with a non-nullable FK are cascade-deleted"
    );
    assert_eq!(
        repo.query::<Comment>()
            .filter(Comment::POST_ID.eq(b))
            .count()
            .await
            .unwrap(),
        1
    );
}

// A pair with a *nullable* FK. The has_many auto-pairs by the belongs_to field being
// named after the parent model (snake_case); any other field name needs
// `#[has_many(pair = <field>)]` — exercised here on purpose.
#[derive(Clone, toasty::Model, Resource)]
struct Author {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many(pair = writer)]
    drafts: toasty::Deferred<Vec<Draft>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Draft {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    writer_id: Option<Uuid>,
    #[belongs_to(key = writer_id, references = id)]
    writer: toasty::Deferred<Option<Author>>,
}

#[tokio::test]
async fn declared_has_many_with_nullable_fk_nullifies_on_destroy() {
    let repo = Repo::builder()
        .register::<Author>()
        .register::<Draft>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let author: Author = repo.create(&params(&[("name", "Ada")])).await.unwrap();
    let draft: Draft = repo
        .create(&params(&[
            ("title", "Notes"),
            ("writer_id", &author.id.to_string()),
        ]))
        .await
        .unwrap();

    // Both sides declared + nullable FK: the engine nullifies instead of deleting.
    assert!(repo.destroy::<Author>(author.id).await.unwrap());
    let kept: Draft = repo.fetch_or_404(draft.id).await.unwrap();
    assert_eq!(
        kept.writer_id, None,
        "a nullable FK is set NULL, not deleted"
    );

    // …and the nullified rows are exactly what `is_null` finds.
    let unowned = repo
        .query::<Draft>()
        .filter(Draft::WRITER_ID.is_null())
        .all()
        .await
        .unwrap();
    assert_eq!(unowned.len(), 1);
}

// A one-sided belongs_to: the parent declares no has_many back.
#[derive(Clone, toasty::Model, Resource)]
struct Topic {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Entry {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    topic_id: Uuid,
    #[belongs_to(key = topic_id, references = id)]
    topic: toasty::Deferred<Topic>,
}

#[tokio::test]
async fn one_sided_belongs_to_refuses_the_destroy() {
    let repo = Repo::builder()
        .register::<Topic>()
        .register::<Entry>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let topic: Topic = repo.create(&params(&[("name", "rust")])).await.unwrap();
    let entry: Entry = repo
        .create(&params(&[
            ("body", "hi"),
            ("topic_id", &topic.id.to_string()),
        ]))
        .await
        .unwrap();

    // No has_many on the parent: the engine has no relation to walk, so the child stays. The
    // FOREIGN KEY (ADR 0021) refuses the delete instead of leaving an orphan: an error, and
    // no row changes. Declaring the parent side gives destroy its cascade (see above).
    let err = repo.destroy::<Topic>(topic.id).await.unwrap_err();
    assert!(matches!(err, onrush_orm::Error::Conflict(_)), "{err:?}");
    assert_eq!(err.public_detail(), Some("Topic is still used by 1 entry"));
    let kept: Entry = repo.fetch_or_404(entry.id).await.unwrap();
    assert_eq!(kept.topic_id, topic.id);
    assert!(repo.fetch::<Topic>(topic.id).await.unwrap().is_some());
}

/// A bulk `destroy_all` (and `purge_all`) cascades as a single destroy does: the children of
/// every removed row go with it, and the rows of other posts stay.
#[tokio::test]
async fn a_bulk_destroy_cascades_like_a_single_destroy() {
    let (repo, a, b, c) = seeded_repo().await;
    let removed = repo
        .query::<Post>()
        .filter(Post::ID.is_in([a, b]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(removed, 2);
    let orphans = repo
        .query::<Comment>()
        .filter(Comment::POST_ID.is_in([a, b]))
        .count()
        .await
        .unwrap();
    assert_eq!(orphans, 0, "a bulk destroy removes the children");
    assert_eq!(repo.count::<Post>().await.unwrap(), 1);
    assert_eq!(repo.count::<Comment>().await.unwrap(), 0);
    assert!(repo.fetch::<Post>(c).await.unwrap().is_some());
}

/// Toasty 0.12 runs a plan of more than one statement in a transaction of its own (or a
/// savepoint inside one). A cascade that fails in the middle leaves every row in place: a
/// trigger refuses the delete of the comments, so the post stays too.
#[tokio::test]
async fn a_cascade_that_fails_in_the_middle_changes_nothing() {
    let dir = std::env::temp_dir().join(format!("onrush-cascade-atomic-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("app.db");
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let post: Post = repo.create(&params(&[("title", "p")])).await.unwrap();
    repo.create::<Comment>(&params(&[("body", "c"), ("post_id", &post.id.to_string())]))
        .await
        .unwrap();
    // Refuse whichever statement of the plan runs second, so one has already run.
    for (trigger, table) in [
        ("no_comment_delete", "comments"),
        ("no_post_delete", "posts"),
    ] {
        let sql = format!(
            "CREATE TRIGGER {trigger} BEFORE DELETE ON {table} BEGIN SELECT RAISE(ABORT, 'no'); END;"
        );
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(&sql)
            .unwrap();
        assert!(repo.destroy::<Post>(post.id).await.is_err());
        assert_eq!(repo.count::<Post>().await.unwrap(), 1, "{trigger}");
        assert_eq!(repo.count::<Comment>().await.unwrap(), 1, "{trigger}");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(&format!("DROP TRIGGER {trigger};"))
            .unwrap();
    }
    assert!(repo.destroy::<Post>(post.id).await.unwrap());
    assert_eq!(repo.count::<Comment>().await.unwrap(), 0);
    drop(repo);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- serialization: relations are handles, not data --------------------------------

#[tokio::test]
async fn preloaded_relations_do_not_leak_into_serialized_output() {
    let (repo, a, ..) = seeded_repo().await;
    let posts = repo
        .query::<Post>()
        .preload(Post::COMMENTS)
        .filter(Post::ID.eq(a))
        .all()
        .await
        .unwrap();
    // The derive's generated `Serialize` omits relation fields (loaded or not) — a
    // JSON response shape never depends on what a handler happened to preload.
    let json = serde_json::to_value(&posts[0]).unwrap();
    assert_eq!(json["title"], "Alpha");
    assert!(json.get("comments").is_none());
}
