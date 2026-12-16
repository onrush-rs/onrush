//! ORM write semantics against a real (in-memory) database:
//!
//! - `Changeset::put` clears a field's earlier validation errors, so the documented
//!   server-side-FK pattern (`Comment::changeset(&params).put(Comment::POST_ID, post.id)`
//!   — tutorial ch. 5, and what the generated `references` controller suggests) creates
//!   instead of 422ing on the field the handler explicitly set.
//! - Updates have Ecto-like partial semantics: a `required` field absent from the
//!   params keeps its current value; an explicitly blank one still fails; only the
//!   sent fields are written. Holds for `update`, `update_with`, and
//!   `ActorRepo::update` alike.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Error, Repo, Resource, toasty};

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

// Mirrors `rush gen resource Comment body:text post:references`: the generator emits
// the FK column with the default `#[rush(required)]` — the shape the tutorial's
// nested-create flow runs against.
#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    #[rush(required)]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

/// Two required columns plus a length constraint — the partial-update shape.
#[derive(Clone, toasty::Model, Resource)]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    title: String,
    #[rush(required)]
    body: String,
}

/// Actor-owned, for the `ActorRepo::update` path.
#[derive(Clone, toasty::Model, Resource)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    owner_id: i64,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .register::<Article>()
        .register::<Memo>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn assert_blank_error(err: Error, field: &str) {
    assert_eq!(err.status_code(), 422);
    match err {
        Error::Validation(v) => {
            assert_eq!(v.get(field), Some(&["can't be blank".to_string()][..]));
        }
        other => panic!("expected a validation error, got: {other}"),
    }
}

// --- the server-side-FK create pattern (tutorial ch. 5) ---------------------------

#[tokio::test]
async fn put_satisfies_a_required_fk_absent_from_params() {
    let repo = setup().await;
    let post: Post = repo.create(&params(&[("title", "Hello")])).await.unwrap();

    // The form sends only `body`; the handler sets the FK from the URL — verbatim the
    // documented pattern. The derive's changeset validated eagerly and flagged the
    // absent `post_id`; `put` must clear that, not 422.
    let cs = Comment::changeset(&params(&[("body", "first!")])).put(Comment::POST_ID, post.id);
    let comment: Comment = repo.create_with::<Comment>(cs).await.unwrap();
    assert_eq!(comment.post_id, post.id);
    assert_eq!(comment.body, "first!");
}

#[tokio::test]
async fn put_does_not_excuse_other_missing_required_fields() {
    let repo = setup().await;
    let post: Post = repo.create(&params(&[("title", "Hello")])).await.unwrap();

    // `body` is still absent: the put fixes only `post_id`, the create still 422s —
    // and on the right field.
    let cs = Comment::changeset(&params(&[])).put(Comment::POST_ID, post.id);
    let err = repo.create_with::<Comment>(cs).await.unwrap_err();
    match err {
        Error::Validation(v) => {
            assert!(v.get("body").is_some());
            assert!(v.get("post_id").is_none(), "put field must not be flagged");
        }
        other => panic!("expected a validation error, got: {other}"),
    }
}

// --- partial updates (Ecto-like update semantics) ----------------------------------

#[tokio::test]
async fn partial_update_writes_only_the_sent_fields() {
    let repo = setup().await;
    let a: Article = repo
        .create(&params(&[("title", "Draft"), ("body", "keep me")]))
        .await
        .unwrap();

    // A PATCH-style body with only `title`: no "body can't be blank", and the stored
    // body survives — verified through a fresh fetch, not just the returned record.
    let updated: Article = repo
        .update(a.id, &params(&[("title", "Final")]))
        .await
        .unwrap();
    assert_eq!(updated.title, "Final");
    assert_eq!(updated.body, "keep me");
    let fetched: Article = repo.fetch_or_404(a.id).await.unwrap();
    assert_eq!(fetched.title, "Final");
    assert_eq!(fetched.body, "keep me");
}

#[tokio::test]
async fn explicitly_blank_required_field_still_fails_update() {
    let repo = setup().await;
    let a: Article = repo
        .create(&params(&[("title", "Draft"), ("body", "keep me")]))
        .await
        .unwrap();

    // Sending the field blank IS a change: an update can't blank out a required
    // column — empty and whitespace-only alike.
    for blank in ["", "   "] {
        let err = repo
            .update::<Article>(a.id, &params(&[("body", blank)]))
            .await
            .unwrap_err();
        assert_blank_error(err, "body");
    }
    let fetched: Article = repo.fetch_or_404(a.id).await.unwrap();
    assert_eq!(fetched.body, "keep me"); // nothing was written
}

#[tokio::test]
async fn other_validations_still_apply_to_sent_fields_on_update() {
    let repo = setup().await;
    let a: Article = repo
        .create(&params(&[("title", "Draft"), ("body", "b")]))
        .await
        .unwrap();

    // Only requiredness is relaxed for absent fields; a sent field still runs its
    // declared validations (here: max_length on title).
    let err = repo
        .update::<Article>(
            a.id,
            &params(&[("title", "a title far too long for the limit")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
}

#[tokio::test]
async fn update_with_gets_the_same_partial_semantics() {
    let repo = setup().await;
    let a: Article = repo
        .create(&params(&[("title", "Draft"), ("body", "keep me")]))
        .await
        .unwrap();

    // The pre-built-changeset path (what a hand-written controller uses) relaxes the
    // same way: `Article::changeset` flagged the absent `body`, `update_with` drops it.
    let cs = Article::changeset(&params(&[("title", "Via changeset")]));
    let updated: Article = repo.update_with(a.id, cs).await.unwrap();
    assert_eq!(updated.title, "Via changeset");
    assert_eq!(updated.body, "keep me");
}

#[tokio::test]
async fn create_still_requires_every_required_field() {
    let repo = setup().await;
    // The relaxation is update-only: a create with an absent required field keeps
    // failing loudly.
    let err = repo
        .create::<Article>(&params(&[("title", "no body")]))
        .await
        .unwrap_err();
    assert_blank_error(err, "body");
}

#[tokio::test]
async fn actor_scoped_update_is_partial_too() {
    let repo = setup().await;
    let memo: Memo = repo
        .as_actor(Actor::user(1))
        .create(&params(&[("title", "Mine"), ("body", "original")]))
        .await
        .unwrap();

    // The owner PATCHes just the title; the required body keeps its current value.
    let updated: Memo = repo
        .as_actor(Actor::user(1))
        .update(memo.id, &params(&[("title", "Renamed")]))
        .await
        .unwrap();
    assert_eq!(updated.title, "Renamed");
    assert_eq!(updated.body, "original");

    // Blanking a required field is still refused on the actor path.
    let err = repo
        .as_actor(Actor::user(1))
        .update::<Memo>(memo.id, &params(&[("title", "")]))
        .await
        .unwrap_err();
    assert_blank_error(err, "title");
}
