//! Relation predicates — filtering the **parent** by conditions on its `has_many`
//! children (`Post::COMMENTS.any(…)` / `.none(…)`) — against a real seeded SQLite
//! database.
//!
//! Toasty compiles the predicate into a subquery on the child table (`pk IN
//! (SELECT fk …)` / its negation), so everything here is SQL-pushed: no per-parent
//! follow-up queries, no in-memory filtering. This file also pins two correctness
//! corners that are easy to get silently wrong:
//!
//! - **the `NOT IN` / `NULL` trap**: with a *nullable* FK, one orphaned child
//!   (FK `NULL`) matching the filter would make plain `NOT IN` return `NULL` for
//!   every parent — `.none(…)` would come back empty. The generated bridge guards
//!   the subquery with `fk IS NOT NULL`, and the test below fails loudly if a
//!   Toasty upgrade ever changes the lowering shape this relies on;
//! - **constant folding through predicates**: an empty `is_in([])` inside `.any(…)`
//!   folds the whole predicate to false, inside `.none(…)` to *true* — both
//!   answered by boolean algebra, never by a constant subquery Toasty would
//!   panic on.
//!
//! Tests that order by the key rely on uuid v7 creation order: toasty mints `#[auto]` Uuid
//! keys with `Uuid::now_v7()`, which sorts in creation order within a process.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{RelationRef, Repo, Resource, SortDir, any_of, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    views: i64,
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
    likes: i64,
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

/// Alpha: spam comment (5 likes) + fine comment (0). Beta: fine comment (3).
/// Gamma: no comments.
async fn seeded_repo() -> (Repo, Uuid, Uuid, Uuid) {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut ids = Vec::new();
    for (title, views) in [("Alpha", "10"), ("Beta", "20"), ("Gamma", "30")] {
        let p: Post = repo
            .create(&params(&[("title", title), ("views", views)]))
            .await
            .unwrap();
        ids.push(p.id);
    }
    for (body, likes, post) in [
        ("buy spam now", "5", ids[0]),
        ("insightful", "0", ids[0]),
        ("also insightful", "3", ids[1]),
    ] {
        repo.create::<Comment>(&params(&[
            ("body", body),
            ("likes", likes),
            ("post_id", &post.to_string()),
        ]))
        .await
        .unwrap();
    }
    (repo, ids[0], ids[1], ids[2])
}

fn titles(posts: &[Post]) -> Vec<&str> {
    posts.iter().map(|p| p.title.as_str()).collect()
}

// --- any -----------------------------------------------------------------------

#[tokio::test]
async fn any_matches_parents_with_at_least_one_matching_child() {
    let (repo, ..) = seeded_repo().await;
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%")))
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&posts), ["Alpha"]);

    // A childless parent never matches `any`.
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::LIKES.ge(0)))
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&posts), ["Alpha", "Beta"]);
}

#[tokio::test]
async fn any_with_a_composed_child_filter() {
    let (repo, ..) = seeded_repo().await;
    // The child filter composes like any other — here "spammy OR very liked".
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%").or(Comment::LIKES.ge(3))))
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&posts), ["Alpha", "Beta"]);
}

#[tokio::test]
async fn predicates_compose_with_parent_filters_and_combinators() {
    let (repo, ..) = seeded_repo().await;
    // AND-chained with an ordinary parent filter…
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::LIKES.ge(0)))
        .filter(Post::VIEWS.ge(20))
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&posts), ["Beta"]);

    // …and inside an OR group.
    let posts = repo
        .query::<Post>()
        .filter(any_of([
            Post::COMMENTS.any(Comment::BODY.like("%spam%")),
            Post::TITLE.eq("Gamma"),
        ]))
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&posts), ["Alpha", "Gamma"]);
}

#[tokio::test]
async fn predicates_work_with_count_first_and_preload() {
    let (repo, ..) = seeded_repo().await;
    let n = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::LIKES.ge(0)))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);

    let first = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%insightful%")))
        .order_by(Post::ID, SortDir::Asc)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.title, "Alpha");

    // The predicate filters; the preload loads — they compose in one execution.
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%")))
        .preload(Post::COMMENTS)
        .all()
        .await
        .unwrap();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].comments.get().len(), 2);
}

// --- none ----------------------------------------------------------------------

#[tokio::test]
async fn none_matches_parents_without_a_matching_child_including_childless() {
    let (repo, ..) = seeded_repo().await;
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::BODY.like("%spam%")))
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    // Beta's comments are clean; Gamma has no comments at all (vacuously none).
    assert_eq!(titles(&posts), ["Beta", "Gamma"]);
}

// A pair with a *nullable* FK, for the `NOT IN` / `NULL` trap.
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
async fn none_over_a_nullable_fk_is_not_poisoned_by_orphans() {
    let repo = Repo::builder()
        .register::<Author>()
        .register::<Draft>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let ada: Author = repo.create(&params(&[("name", "Ada")])).await.unwrap();
    let _bob: Author = repo.create(&params(&[("name", "Bob")])).await.unwrap();
    // Ada has a spam draft; Bob has none; one ORPHANED spam draft has FK NULL.
    repo.create::<Draft>(&params(&[
        ("title", "spam"),
        ("writer_id", &ada.id.to_string()),
    ]))
    .await
    .unwrap();
    repo.create::<Draft>(&params(&[("title", "spam orphan")]))
        .await
        .unwrap();

    // Without the generated `fk IS NOT NULL` guard, the orphan's NULL would make
    // the underlying NOT IN return NULL for every author — an empty result. The
    // correct answer is Bob (no *owned* spam). This test pins the guard.
    let clean = repo
        .query::<Author>()
        .filter(Author::DRAFTS.none(Draft::TITLE.like("spam%")))
        .all()
        .await
        .unwrap();
    assert_eq!(
        clean.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        ["Bob"]
    );

    // `any` is unaffected by orphans (NULL never equals a pk).
    let spammers = repo
        .query::<Author>()
        .filter(Author::DRAFTS.any(Draft::TITLE.like("spam%")))
        .all()
        .await
        .unwrap();
    assert_eq!(
        spammers.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        ["Ada"]
    );
}

// --- nesting (grandchildren) ------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
struct Forum {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    threads: toasty::Deferred<Vec<Thread>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Thread {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    forum_id: Uuid,
    #[belongs_to(key = forum_id, references = id)]
    forum: toasty::Deferred<Forum>,
    #[has_many]
    replies: toasty::Deferred<Vec<Reply>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Reply {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    thread_id: Uuid,
    #[belongs_to(key = thread_id, references = id)]
    thread: toasty::Deferred<Thread>,
}

async fn forum_repo() -> Repo {
    let repo = Repo::builder()
        .register::<Forum>()
        .register::<Thread>()
        .register::<Reply>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let rust: Forum = repo.create(&params(&[("name", "rust")])).await.unwrap();
    let cats: Forum = repo.create(&params(&[("name", "cats")])).await.unwrap();
    let t1: Thread = repo
        .create(&params(&[
            ("title", "borrowck"),
            ("forum_id", &rust.id.to_string()),
        ]))
        .await
        .unwrap();
    let t2: Thread = repo
        .create(&params(&[
            ("title", "naps"),
            ("forum_id", &cats.id.to_string()),
        ]))
        .await
        .unwrap();
    for (body, thread) in [("try cloning", t1.id), ("zzz", t2.id)] {
        repo.create::<Reply>(&params(&[
            ("body", body),
            ("thread_id", &thread.to_string()),
        ]))
        .await
        .unwrap();
    }
    repo
}

#[tokio::test]
async fn predicates_nest_through_two_relation_levels() {
    let repo = forum_repo().await;
    // Forums having a thread having a reply about cloning — two nested subqueries.
    let forums = repo
        .query::<Forum>()
        .filter(Forum::THREADS.any(Thread::REPLIES.any(Reply::BODY.like("%cloning%"))))
        .all()
        .await
        .unwrap();
    assert_eq!(forums.len(), 1);
    assert_eq!(forums[0].name, "rust");
}

// --- constant folding through predicates -------------------------------------------

#[tokio::test]
async fn any_over_an_empty_in_list_matches_nothing() {
    let (repo, ..) = seeded_repo().await;
    // The empty `is_in` folds to false; `.any(false)` is false: no database round-trip,
    // no rows.
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::ID.is_in(Vec::<Uuid>::new())))
        .all()
        .await
        .unwrap();
    assert!(posts.is_empty());
}

#[tokio::test]
async fn none_over_an_empty_in_list_matches_everything() {
    let (repo, ..) = seeded_repo().await;
    // `.none(false)` is vacuously true for every parent — including childless ones.
    let posts = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::ID.is_in(Vec::<Uuid>::new())))
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&posts), ["Alpha", "Beta", "Gamma"]);
}

#[tokio::test]
async fn a_constant_inside_a_nested_predicate_is_a_loud_error() {
    let repo = forum_repo().await;
    // The inner `.none(empty is_in)` folds to "always true"; quantifying `.any(true)`
    // would need a constant subquery filter, which cannot execute — so the builder
    // errors loudly instead of guessing.
    let err = repo
        .query::<Forum>()
        .filter(Forum::THREADS.any(Thread::REPLIES.none(Reply::ID.is_in(Vec::<Uuid>::new()))))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(!err.is_public());
    let msg = err.to_string();
    assert!(msg.contains("constant"), "{msg}");
}

// --- explicit-error paths -----------------------------------------------------------

#[tokio::test]
async fn hand_built_many_rel_with_a_typo_is_a_named_error() {
    let (repo, ..) = seeded_repo().await;
    // Unreachable through the derived consts (only real has_many handles carry
    // `.any()`); a hand-built handle is checked at execution.
    let bogus: RelationRef<Post, Comment, onrush_orm::ManyRel> = RelationRef::new("commentz");
    let err = repo
        .query::<Post>()
        .filter(bogus.any(Comment::LIKES.ge(0)))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(msg.contains("commentz") && msg.contains("Post"), "{msg}");
    assert!(msg.contains("has_many"), "{msg}");
}

#[tokio::test]
async fn hand_built_many_rel_on_the_belongs_to_side_is_a_named_error() {
    let (repo, ..) = seeded_repo().await;
    // The typed consts make this a compile error; a hand-built handle naming a
    // belongs_to relation gets the explicit runtime refusal.
    let wrong: RelationRef<Comment, Post, onrush_orm::ManyRel> = RelationRef::new("post");
    let err = repo
        .query::<Comment>()
        .filter(wrong.any(Post::TITLE.eq("Alpha")))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(msg.contains("post") && msg.contains("Comment"), "{msg}");
}

// --- case-insensitive text inside relation predicates ------------------------------

/// SQLite refuses `ILIKE`; the rewrite to `LIKE` must reach through `any`/`none`
/// (relation predicates), alone and nested in combinators, for rows, count and sum.
#[tokio::test]
async fn icontains_inside_relation_predicates_on_sqlite() {
    let (repo, ..) = seeded_repo().await;

    let spam = || Comment::BODY.icontains("SPAM");
    let found = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(spam()))
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&found), ["Alpha"]);

    let clean = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::BODY.ilike("%SPAM%")))
        .order_by(Post::TITLE, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&clean), ["Beta", "Gamma"]);

    // Nested in or / and combinators.
    let nested = repo
        .query::<Post>()
        .filter(any_of([
            Post::COMMENTS.any(spam()),
            Post::TITLE.eq("Gamma".to_string()),
        ]))
        .order_by(Post::TITLE, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&nested), ["Alpha", "Gamma"]);
    let anded = repo
        .query::<Post>()
        .filter(
            Post::COMMENTS
                .any(Comment::BODY.icontains("INSIGHTFUL"))
                .and(Post::COMMENTS.none(spam())),
        )
        .all()
        .await
        .unwrap();
    assert_eq!(titles(&anded), ["Beta"]);

    // count() and sum() take the raw-SQL path.
    let n = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(spam()))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 1);
    let n = repo
        .query::<Post>()
        .filter(any_of([
            Post::COMMENTS.none(spam()),
            Post::COMMENTS.any(spam()),
        ]))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 3);
    let s = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(spam()))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(s, Some(10));
    let s = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::BODY.icontains("SPAM")))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(s, Some(50));
}
