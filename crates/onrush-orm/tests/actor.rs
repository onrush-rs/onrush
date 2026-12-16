//! End-to-end tests for actor-based authorization in the data layer (`Repo::as_actor`).
//!
//! Exercises the `#[rush(actor)]` codegen against a real (in-memory) database: owner
//! stamping on create, SQL-level scoped reads, owner-only mutations, the secure-by-default
//! denial of non-actor-aware resources, and the `Actor::System` bypass.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionCall, ActionOutput, Actions, Actor, Changeset, Filter, Repo, Resource, Result, actions,
    toasty,
};

/// An owned resource: `#[rush(actor)]` marks `author_id` as the owner column.
#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    author_id: i64,
}

/// An owned resource with a typed action: `run_as` runs it through the data layer.
#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Doc {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }
}

/// A resource that declares a write policy and no owner column: `as_actor` cannot scope a
/// collection read, so `list` and `count` fail closed.
#[derive(Clone, toasty::Model, Resource)]
struct Hidden {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[actions]
impl Hidden {
    #[policy(update)]
    fn nobody(_actor: &Actor) -> Filter<Hidden> {
        Filter::never()
    }
}

/// A resource with no actor declaration — not actor-aware, so `as_actor` must deny it.
#[derive(Clone, toasty::Model, Resource)]
struct Public {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Public>()
        .register::<Doc>()
        .register::<Hidden>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn create_stamps_owner_from_actor() {
    let repo = setup().await;

    let note = repo
        .as_actor(Actor::user(7))
        .create::<Note>(&params(&[("title", "hello")]))
        .await
        .unwrap();

    // The owner is taken from the actor, not from client input.
    assert_eq!(note.author_id, 7);
    assert_eq!(note.title, "hello");
}

#[tokio::test]
async fn client_cannot_set_owner() {
    let repo = setup().await;

    // `author_id` is not mass-assignable; a hostile param is ignored and the actor wins.
    let note = repo
        .as_actor(Actor::user(7))
        .create::<Note>(&params(&[("title", "x"), ("author_id", "999")]))
        .await
        .unwrap();
    assert_eq!(note.author_id, 7);
}

#[tokio::test]
async fn list_is_scoped_to_the_actor() {
    let repo = setup().await;
    repo.as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "a1")]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "a2")]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "b1")]))
        .await
        .unwrap();

    let mine = repo.as_actor(Actor::user(1)).list::<Note>().await.unwrap();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().all(|n| n.author_id == 1));

    let theirs = repo.as_actor(Actor::user(2)).list::<Note>().await.unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].title, "b1");
}

#[tokio::test]
async fn fetch_hides_other_actors_records() {
    let repo = setup().await;
    let note = repo
        .as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "secret")]))
        .await
        .unwrap();

    // The owner sees it…
    assert!(
        repo.as_actor(Actor::user(1))
            .fetch::<Note>(note.id)
            .await
            .unwrap()
            .is_some()
    );
    // …a different actor gets None (hidden, not a 403 that would leak existence).
    assert!(
        repo.as_actor(Actor::user(2))
            .fetch::<Note>(note.id)
            .await
            .unwrap()
            .is_none()
    );
    // fetch_or_404 surfaces that as a 404.
    let err = repo
        .as_actor(Actor::user(2))
        .fetch_or_404::<Note>(note.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);
}

#[tokio::test]
async fn mutations_are_owner_only() {
    let repo = setup().await;
    let note = repo
        .as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "mine")]))
        .await
        .unwrap();

    // A non-owner can neither update nor destroy — and a non-owned record is *hidden*, not
    // revealed: update → 404 (same as a missing record), destroy → Ok(false) (same as
    // "nothing removed"). No 403 that would confirm the record exists.
    let err = repo
        .as_actor(Actor::user(2))
        .update::<Note>(note.id, &params(&[("title", "hax")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);

    assert!(
        !repo
            .as_actor(Actor::user(2))
            .destroy::<Note>(note.id)
            .await
            .unwrap()
    );

    // The owner can.
    let updated = repo
        .as_actor(Actor::user(1))
        .update::<Note>(note.id, &params(&[("title", "renamed")]))
        .await
        .unwrap();
    assert_eq!(updated.title, "renamed");
    assert!(
        repo.as_actor(Actor::user(1))
            .destroy::<Note>(note.id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn anonymous_is_unauthenticated_not_forbidden() {
    let repo = setup().await;
    // An anonymous caller on a create/collection path isn't *forbidden* (403) — it's
    // *unauthenticated* (401, "sign in"). These paths have no per-record existence to hide.
    let err = repo
        .as_actor(Actor::Anonymous)
        .create::<Note>(&params(&[("title", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 401);

    let err = repo
        .as_actor(Actor::Anonymous)
        .list::<Note>()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 401);

    let err = repo
        .as_actor(Actor::Anonymous)
        .count::<Note>()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 401);

    // But a member action on a non-owned/anonymous request still hides existence — by its
    // method's own "absent" signal (update → 404, destroy → Ok(false)), never a 401/403 that
    // would confirm the row exists.
    let note = repo
        .as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "secret")]))
        .await
        .unwrap();
    let err = repo
        .as_actor(Actor::Anonymous)
        .update::<Note>(note.id, &params(&[("title", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);
    assert!(
        !repo
            .as_actor(Actor::Anonymous)
            .destroy::<Note>(note.id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn non_actor_aware_resource_is_denied() {
    let repo = setup().await;
    // `Public` declares no owner/policy → as_actor denies it (secure by default).
    let err = repo
        .as_actor(Actor::user(1))
        .create::<Public>(&params(&[("name", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);

    let err = repo
        .as_actor(Actor::user(1))
        .list::<Public>()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);

    // The plain repo, by contrast, runs unchecked.
    repo.create::<Public>(&params(&[("name", "ok")]))
        .await
        .unwrap();
    assert_eq!(repo.list::<Public>().await.unwrap().len(), 1);
}

#[tokio::test]
async fn system_bypasses_checks_and_scoping() {
    let repo = setup().await;
    repo.as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "a")]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "b")]))
        .await
        .unwrap();

    // System sees every row (scoping bypassed)…
    let all = repo.as_actor(Actor::System).list::<Note>().await.unwrap();
    assert_eq!(all.len(), 2);

    // …and may touch a non-actor-aware resource (behaves like the plain repo).
    repo.as_actor(Actor::System)
        .create::<Public>(&params(&[("name", "x")]))
        .await
        .unwrap();
    assert_eq!(
        repo.as_actor(Actor::System)
            .list::<Public>()
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn count_is_scoped_to_the_actor() {
    let repo = setup().await;
    repo.as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "a1")]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "a2")]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "b1")]))
        .await
        .unwrap();

    assert_eq!(
        repo.as_actor(Actor::user(1)).count::<Note>().await.unwrap(),
        2
    );
    assert_eq!(
        repo.as_actor(Actor::user(2)).count::<Note>().await.unwrap(),
        1
    );
    // System bypasses scoping and counts every row.
    assert_eq!(
        repo.as_actor(Actor::System).count::<Note>().await.unwrap(),
        3
    );
}

#[tokio::test]
async fn run_as_scopes_actor_aware_resources() {
    let repo = setup().await;
    Note::run_as(
        &repo,
        Actor::user(1),
        "create",
        ActionCall::new().params(params(&[("title", "a")])),
    )
    .await
    .unwrap();
    Note::run_as(
        &repo,
        Actor::user(2),
        "create",
        ActionCall::new().params(params(&[("title", "b")])),
    )
    .await
    .unwrap();

    // `run_as` lists only the actor's own rows (the edge layers call exactly this).
    match Note::run_as(&repo, Actor::user(1), "list", ActionCall::new())
        .await
        .unwrap()
    {
        ActionOutput::Collection(v) => {
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].author_id, 1);
        }
        _ => panic!("expected a collection"),
    }
}

#[tokio::test]
async fn plain_create_on_owned_resource_is_a_clear_error() {
    // The trusted plain repo doesn't stamp an owner; for an owned resource that must be a
    // clear, public 400 ("create via as_actor / set the owner") — not an opaque NOT NULL 500.
    let repo = setup().await;
    let err = repo
        .create::<Note>(&params(&[("title", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert!(err.is_public());
}

#[tokio::test]
async fn owner_column_is_present_in_serialized_output() {
    // Ownership is not a secret: unlike #[rush(private)], the owner column serializes.
    let repo = setup().await;
    let note = repo
        .as_actor(Actor::user(5))
        .create::<Note>(&params(&[("title", "x")]))
        .await
        .unwrap();
    let v = serde_json::to_value(&note).unwrap();
    assert_eq!(v["author_id"], 5);
}

#[tokio::test]
async fn typed_action_through_run_as_is_owner_scoped() {
    let repo = setup().await;
    let doc = repo
        .as_actor(Actor::user(1))
        .create::<Doc>(&params(&[("title", "d")]))
        .await
        .unwrap();

    // The owner runs the typed action through actor-scoped dispatch.
    match Doc::run_as(
        &repo,
        Actor::user(1),
        "publish",
        ActionCall::new().id(doc.id),
    )
    .await
    .ok()
    .unwrap()
    {
        ActionOutput::Record(d) => assert!(d.published),
        _ => panic!("expected a record"),
    }
    // A foreign actor cannot see the row: 404, never 403. (`ActionOutput` is not `Debug`.)
    let err = match Doc::run_as(
        &repo,
        Actor::user(2),
        "publish",
        ActionCall::new().id(doc.id),
    )
    .await
    {
        Ok(_) => panic!("a foreign actor must not run the action"),
        Err(e) => e,
    };
    assert_eq!(err.status_code(), 404);
    // A name that is not a CRUD name or a typed action is a 404 too.
    let err = match Doc::run_as(
        &repo,
        Actor::user(1),
        "archive",
        ActionCall::new().id(doc.id),
    )
    .await
    {
        Ok(_) => panic!("unknown action"),
        Err(e) => e,
    };
    assert_eq!(err.status_code(), 404);
}

#[tokio::test]
async fn list_denied_for_actor_aware_without_owner_column() {
    let repo = setup().await;
    let err = repo
        .as_actor(Actor::user(1))
        .list::<Hidden>()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    let err = repo
        .as_actor(Actor::user(1))
        .count::<Hidden>()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
}

#[tokio::test]
async fn run_as_falls_back_for_non_actor_aware() {
    // `Public` isn't actor-aware: `run_as` defers to plain `run` (the caller's edge policy is
    // in charge), so the create succeeds here regardless of actor — no resource-level gate.
    let repo = setup().await;
    match Public::run_as(
        &repo,
        Actor::Anonymous,
        "create",
        ActionCall::new().params(params(&[("name", "x")])),
    )
    .await
    .unwrap()
    {
        ActionOutput::Record(r) => assert_eq!(r.name, "x"),
        _ => panic!("expected a record"),
    }
}

// ---------------------------------------------------------------------------------------
// D8: `ActorRepo::query` and the missing actor verbs. Negative tests first: a foreign
// owner's rows must never be visible or writable through any new verb or any `Query`
// method; `System` sees all; `Anonymous` is refused where create/list would be.
// ---------------------------------------------------------------------------------------

use onrush_orm::SortDir;

/// Owned, soft-deletable, with a unique slug, a summable score and a has-many child.
#[derive(Clone, toasty::Model, Resource)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    slug: String,
    score: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    tags: toasty::Deferred<Vec<Tag>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Tag {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[index]
    memo_id: Uuid,
    #[belongs_to(key = memo_id, references = id)]
    memo: toasty::Deferred<Memo>,
}

/// Users 1 and 2 own two memos each (scores 10/20 and 100/200). Memo "a2" (user 1) and
/// "b2" (user 2) are soft-deleted. Returns the repo and the ids `[a1, a2, b1, b2]`.
async fn memo_repo() -> (Repo, [Uuid; 4]) {
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Tag>()
        .register::<Note>()
        .register::<Public>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut ids = [Uuid::nil(); 4];
    for (i, (user, slug, score)) in [(1, "a1", 10), (1, "a2", 20), (2, "b1", 100), (2, "b2", 200)]
        .into_iter()
        .enumerate()
    {
        let m = repo
            .as_actor(Actor::user(user))
            .create::<Memo>(&params(&[("slug", slug), ("score", &score.to_string())]))
            .await
            .unwrap();
        ids[i] = m.id;
    }
    for id in [ids[1], ids[3]] {
        repo.destroy::<Memo>(id).await.unwrap();
    }
    // A tag on a foreign memo, to exercise preload / relation predicates.
    repo.create::<Tag>(&params(&[
        ("label", "foreign"),
        ("memo_id", &ids[2].to_string()),
    ]))
    .await
    .unwrap();
    repo.create::<Tag>(&params(&[
        ("label", "mine"),
        ("memo_id", &ids[0].to_string()),
    ]))
    .await
    .unwrap();
    (repo, ids)
}

fn slugs(memos: &[Memo]) -> Vec<String> {
    let mut v: Vec<String> = memos.iter().map(|m| m.slug.clone()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn query_refuses_anonymous_and_non_actor_aware() {
    let (repo, _) = memo_repo().await;
    assert_eq!(
        repo.as_actor(Actor::Anonymous)
            .query::<Memo>()
            .err()
            .unwrap()
            .status_code(),
        401
    );
    assert_eq!(
        repo.as_actor(Actor::user(1))
            .query::<Public>()
            .err()
            .unwrap()
            .status_code(),
        403
    );
}

#[tokio::test]
async fn query_all_first_count_only_see_own_rows() {
    let (repo, [a1, ..]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    assert_eq!(
        slugs(&me.query::<Memo>().unwrap().all().await.unwrap()),
        ["a1"]
    );
    assert_eq!(me.query::<Memo>().unwrap().count().await.unwrap(), 1);
    assert_eq!(
        me.query::<Memo>()
            .unwrap()
            .first()
            .await
            .unwrap()
            .unwrap()
            .id,
        a1
    );
    // System sees every live row.
    let sys = repo.as_actor(Actor::System);
    assert_eq!(sys.query::<Memo>().unwrap().count().await.unwrap(), 2);
}

#[tokio::test]
async fn query_filter_order_limit_offset_keep_the_seed() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    // A filter that would match the foreign row finds nothing of it.
    let hit = me
        .query::<Memo>()
        .unwrap()
        .filter(Memo::SLUG.eq("b1"))
        .all()
        .await
        .unwrap();
    assert!(hit.is_empty());
    // An OR that includes a foreign-only branch still cannot widen the seed.
    let or = me
        .query::<Memo>()
        .unwrap()
        .filter(Memo::SLUG.eq("b1").or(Memo::SLUG.eq("a1")))
        .order_by(Memo::SCORE, SortDir::Desc)
        .limit(10)
        .offset(0)
        .all()
        .await
        .unwrap();
    assert_eq!(slugs(&or), ["a1"]);
    let big = me
        .query::<Memo>()
        .unwrap()
        .filter(Memo::SCORE.gt(50))
        .count()
        .await
        .unwrap();
    assert_eq!(big, 0);
}

#[tokio::test]
async fn query_paginate_total_and_items_are_scoped() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    let page = me.query::<Memo>().unwrap().paginate(1, 10).await.unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(slugs(&page.items), ["a1"]);
    let trashed = me
        .query::<Memo>()
        .unwrap()
        .with_trashed()
        .paginate(1, 1)
        .await
        .unwrap();
    assert_eq!(
        trashed.total, 2,
        "total counts only my rows, trashed included"
    );
    assert_eq!(trashed.items.len(), 1);
    let page2 = me
        .query::<Memo>()
        .unwrap()
        .with_trashed()
        .paginate(2, 1)
        .await
        .unwrap();
    assert!(page2.items.iter().all(|m| m.owner_id == 1));
}

#[tokio::test]
async fn query_aggregates_only_see_own_rows() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    assert_eq!(
        me.query::<Memo>().unwrap().sum(Memo::SCORE).await.unwrap(),
        Some(10)
    );
    assert_eq!(
        me.query::<Memo>().unwrap().avg(Memo::SCORE).await.unwrap(),
        Some(10.0)
    );
    assert_eq!(
        me.query::<Memo>().unwrap().min(Memo::SCORE).await.unwrap(),
        Some(10)
    );
    assert_eq!(
        me.query::<Memo>().unwrap().max(Memo::SCORE).await.unwrap(),
        Some(10)
    );
    assert_eq!(
        me.query::<Memo>()
            .unwrap()
            .with_trashed()
            .sum(Memo::SCORE)
            .await
            .unwrap(),
        Some(30)
    );
    assert_eq!(
        me.query::<Memo>()
            .unwrap()
            .with_trashed()
            .max(Memo::SCORE)
            .await
            .unwrap(),
        Some(20)
    );
    let groups = me
        .query::<Memo>()
        .unwrap()
        .with_trashed()
        .group_count(Memo::OWNER_ID)
        .await
        .unwrap();
    assert_eq!(groups, vec![(1, 2)]);
    // System sees both owners.
    let sys = repo.as_actor(Actor::System);
    assert_eq!(
        sys.query::<Memo>().unwrap().sum(Memo::SCORE).await.unwrap(),
        Some(110)
    );
}

#[tokio::test]
async fn query_with_trashed_only_reveals_own_trash() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    let all = me
        .query::<Memo>()
        .unwrap()
        .with_trashed()
        .all()
        .await
        .unwrap();
    assert_eq!(slugs(&all), ["a1", "a2"]);
    let trash = me
        .query::<Memo>()
        .unwrap()
        .with_trashed()
        .filter(Memo::DELETED_AT.is_not_null())
        .all()
        .await
        .unwrap();
    assert_eq!(slugs(&trash), ["a2"]);
    let sys = repo.as_actor(Actor::System);
    assert_eq!(
        sys.query::<Memo>()
            .unwrap()
            .with_trashed()
            .count()
            .await
            .unwrap(),
        4
    );
}

#[tokio::test]
async fn preload_and_predicates_over_a_plain_child_still_work() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    let memos = me
        .query::<Memo>()
        .unwrap()
        .preload(Memo::TAGS)
        .all()
        .await
        .unwrap();
    assert_eq!(slugs(&memos), ["a1"]);
    assert_eq!(memos[0].tags.get().len(), 1);
    // A relation predicate matching only the foreign memo's tag returns nothing.
    let none = me
        .query::<Memo>()
        .unwrap()
        .filter(Memo::TAGS.any(Tag::LABEL.eq("foreign")))
        .all()
        .await
        .unwrap();
    assert!(none.is_empty());
    let some = me
        .query::<Memo>()
        .unwrap()
        .filter(Memo::TAGS.any(Tag::LABEL.eq("mine")))
        .count()
        .await
        .unwrap();
    assert_eq!(some, 1);
}

#[tokio::test]
async fn query_bulk_writes_never_touch_foreign_rows() {
    let (repo, [_, _, b1, _]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    // update_all over "everything" only writes my live row.
    let n = me
        .query::<Memo>()
        .unwrap()
        .update_all(Changeset::new().put(Memo::SCORE, 1))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(repo.fetch::<Memo>(b1).await.unwrap().unwrap().score, 100);
    // destroy_all stamps only mine.
    assert_eq!(me.query::<Memo>().unwrap().destroy_all().await.unwrap(), 1);
    assert!(repo.fetch::<Memo>(b1).await.unwrap().is_some());
    // purge_all removes only my rows (trashed included).
    assert_eq!(
        me.query::<Memo>()
            .unwrap()
            .with_trashed()
            .purge_all()
            .await
            .unwrap(),
        2
    );
    let left = repo.query::<Memo>().with_trashed().all().await.unwrap();
    assert_eq!(slugs(&left), ["b1", "b2"]);
}

#[tokio::test]
async fn query_update_all_cannot_reassign_the_owner() {
    let (repo, [a1, _, _, _]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    for owner in [2, 1] {
        let err = me
            .query::<Memo>()
            .unwrap()
            .filter(Memo::ID.eq(a1))
            .update_all(Changeset::new().put(Memo::OWNER_ID, owner))
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 403);
    }
    assert_eq!(repo.fetch::<Memo>(a1).await.unwrap().unwrap().owner_id, 1);
}

#[tokio::test]
async fn query_filter_dyn_cannot_widen_the_seed() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    let widened = me
        .query::<Memo>()
        .unwrap()
        .filter_dyn(onrush_orm::FilterNode::Cmp(onrush_orm::FilterSpec {
            field: "owner_id",
            op: onrush_orm::FilterOp::Eq,
            value: onrush_orm::Value::Int(2),
        }))
        .all()
        .await
        .unwrap();
    assert!(widened.is_empty());
}

/// R7-8: `find_by` on a column that is not `#[unique]` compiles, then refuses at run time. The
/// error names the column, the unique ones and the query that works.
#[tokio::test]
async fn find_by_a_non_unique_column_names_the_fix() {
    let (repo, _) = memo_repo().await;
    let err = repo.find_by(Memo::SCORE, 3).await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let text = err.to_string();
    assert!(text.contains("`score` on `Memo`"), "{text}");
    assert!(text.contains("unique columns of `Memo`: slug"), "{text}");
    assert!(text.contains("Memo::SCORE.eq(..)"), "{text}");
    // A name that is no column says so, and gives no handle that does not exist.
    let err = repo.find_by_column::<Memo>("scroe", "3").await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("`Memo` has no column `scroe`"), "{text}");
    assert!(text.contains("score"), "{text}");
    assert!(!text.contains("Memo::SCROE"), "{text}");
    // The owner column is refused because it would read across owners, not for want of
    // `#[unique]`.
    let err = repo.find_by(Memo::OWNER_ID, 1i64).await.unwrap_err();
    let text = err.to_string();
    assert!(text.contains("`owner_id` is the owner column"), "{text}");
    assert!(!text.contains("Add `#[unique]`"), "{text}");
}

#[tokio::test]
async fn create_with_stamps_owner_and_rejects_a_conflicting_put() {
    let (repo, _) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    let m = me
        .create_with::<Memo>(Changeset::new().put(Memo::SLUG, "c1").put(Memo::SCORE, 3))
        .await
        .unwrap();
    assert_eq!(m.owner_id, 1);
    // A put of the actor's own id is fine.
    let ok = me
        .create_with::<Memo>(
            Changeset::new()
                .put(Memo::SLUG, "c2")
                .put(Memo::SCORE, 3)
                .put(Memo::OWNER_ID, 1),
        )
        .await
        .unwrap();
    assert_eq!(ok.owner_id, 1);
    // A foreign owner is Forbidden, and nothing is written.
    let err = me
        .create_with::<Memo>(
            Changeset::new()
                .put(Memo::SLUG, "c3")
                .put(Memo::SCORE, 3)
                .put(Memo::OWNER_ID, 2),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert!(repo.find_by(Memo::SLUG, "c3").await.unwrap().is_none());
    // Anonymous is refused; non-actor-aware is refused.
    let err = repo
        .as_actor(Actor::Anonymous)
        .create_with::<Memo>(Changeset::new().put(Memo::SLUG, "c4").put(Memo::SCORE, 1))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 401);
    let err = me
        .create_with::<Public>(Changeset::new().put(Public::NAME, "x"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    // System may set any owner.
    let sys = repo
        .as_actor(Actor::System)
        .create_with::<Memo>(
            Changeset::new()
                .put(Memo::SLUG, "c5")
                .put(Memo::SCORE, 1)
                .put(Memo::OWNER_ID, 9),
        )
        .await
        .unwrap();
    assert_eq!(sys.owner_id, 9);
}

#[tokio::test]
async fn update_with_is_owner_only_and_cannot_reassign() {
    let (repo, [a1, _, b1, _]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    let upd = me
        .update_with::<Memo>(a1, Changeset::new().put(Memo::SCORE, 77))
        .await
        .unwrap();
    assert_eq!(upd.score, 77);
    // A foreign row is a 404 and is untouched.
    let err = me
        .update_with::<Memo>(b1, Changeset::new().put(Memo::SCORE, 1))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);
    assert_eq!(repo.fetch::<Memo>(b1).await.unwrap().unwrap().score, 100);
    // Reassigning the owner is refused.
    let err = me
        .update_with::<Memo>(a1, Changeset::new().put(Memo::OWNER_ID, 2))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert_eq!(repo.fetch::<Memo>(a1).await.unwrap().unwrap().owner_id, 1);
    // Anonymous: 404 (hidden), System: allowed on any row.
    let err = repo
        .as_actor(Actor::Anonymous)
        .update_with::<Memo>(a1, Changeset::new().put(Memo::SCORE, 1))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);
    let sys = repo
        .as_actor(Actor::System)
        .update_with::<Memo>(b1, Changeset::new().put(Memo::SCORE, 5))
        .await
        .unwrap();
    assert_eq!(sys.score, 5);
}

#[tokio::test]
async fn find_by_hides_a_foreign_row() {
    let (repo, [a1, ..]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    assert_eq!(me.find_by(Memo::SLUG, "a1").await.unwrap().unwrap().id, a1);
    assert!(me.find_by(Memo::SLUG, "b1").await.unwrap().is_none());
    assert!(
        repo.as_actor(Actor::Anonymous)
            .find_by(Memo::SLUG, "a1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repo.as_actor(Actor::System)
            .find_by(Memo::SLUG, "b1")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        me.find_by_column::<Public>("name", "x")
            .await
            .unwrap_err()
            .status_code(),
        403
    );
}

#[tokio::test]
async fn restore_and_purge_of_a_foreign_row_are_refused() {
    let (repo, [_, a2, _, b2]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    // Foreign trashed row: false, and still trashed / still present.
    assert!(!me.restore::<Memo>(b2).await.unwrap());
    assert!(!me.purge::<Memo>(b2).await.unwrap());
    let still = repo
        .query::<Memo>()
        .with_trashed()
        .filter(Memo::ID.eq(b2))
        .all()
        .await
        .unwrap();
    assert_eq!(still.len(), 1);
    assert!(
        still[0].deleted_at.is_some(),
        "foreign row must stay trashed"
    );
    // Anonymous: also false.
    let anon = repo.as_actor(Actor::Anonymous);
    assert!(!anon.restore::<Memo>(a2).await.unwrap());
    assert!(!anon.purge::<Memo>(a2).await.unwrap());
    // Own trashed row: restore works, then purge removes it for real.
    assert!(me.restore::<Memo>(a2).await.unwrap());
    assert!(repo.fetch::<Memo>(a2).await.unwrap().is_some());
    assert!(me.purge::<Memo>(a2).await.unwrap());
    assert!(
        repo.query::<Memo>()
            .with_trashed()
            .filter(Memo::ID.eq(a2))
            .all()
            .await
            .unwrap()
            .is_empty()
    );
    // System reaches the foreign row.
    let sys = repo.as_actor(Actor::System);
    assert!(sys.restore::<Memo>(b2).await.unwrap());
    // Non-actor-aware resource: refused.
    assert_eq!(
        me.purge::<Public>(Uuid::nil())
            .await
            .unwrap_err()
            .status_code(),
        403
    );
}

#[tokio::test]
async fn restore_on_a_resource_without_soft_delete_is_refused_for_every_id() {
    let repo = setup().await;
    let mine = repo
        .as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "mine")]))
        .await
        .unwrap();
    let theirs = repo
        .as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "theirs")]))
        .await
        .unwrap();
    let me = repo.as_actor(Actor::user(1));
    // Own, foreign and missing ids all fail the same way: nothing about ownership or
    // existence is observable through the refusal.
    for id in [mine.id, theirs.id, Uuid::nil()] {
        let err = me.restore::<Note>(id).await.unwrap_err();
        assert_eq!(err.status_code(), 500, "id {id}: {err}");
        assert!(
            err.to_string().contains("not a soft-delete resource"),
            "id {id}: {err}"
        );
    }
    // The plain repo reports the same error.
    let err = repo.restore::<Note>(mine.id).await.unwrap_err();
    assert!(err.to_string().contains("not a soft-delete resource"));
}

#[tokio::test]
async fn purge_on_a_resource_without_soft_delete_is_a_hard_delete_for_own_rows_only() {
    let repo = setup().await;
    let mine = repo
        .as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "mine")]))
        .await
        .unwrap();
    let theirs = repo
        .as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "theirs")]))
        .await
        .unwrap();
    let me = repo.as_actor(Actor::user(1));
    // Same answer as `Repo::purge` ("identical to destroy"): foreign and missing are
    // `Ok(false)`, own is a real delete.
    assert!(!me.purge::<Note>(theirs.id).await.unwrap());
    assert!(!me.purge::<Note>(Uuid::nil()).await.unwrap());
    assert!(repo.fetch::<Note>(theirs.id).await.unwrap().is_some());
    assert!(me.purge::<Note>(mine.id).await.unwrap());
    assert!(repo.fetch::<Note>(mine.id).await.unwrap().is_none());
}

#[tokio::test]
async fn restore_of_an_own_live_row_matches_repo_restore() {
    let (repo, [a1, ..]) = memo_repo().await;
    let me = repo.as_actor(Actor::user(1));
    // `Repo::restore` says `Ok(false)` for an already-live row; the actor's own row is
    // answered identically (and stays live).
    assert!(!repo.restore::<Memo>(a1).await.unwrap());
    assert!(!me.restore::<Memo>(a1).await.unwrap());
    assert!(repo.fetch::<Memo>(a1).await.unwrap().is_some());
}
