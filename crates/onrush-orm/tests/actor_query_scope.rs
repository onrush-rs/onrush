//! D8 follow-up: an owner-seeded `ActorRepo::query` must never reach another owner's rows
//! through a preload, a relation predicate or `delete_unless_last`'s survivor count.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Repo, Resource, SiblingGuard, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    secrets: toasty::Deferred<Vec<Secret>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Secret {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    folder_id: Uuid,
    #[belongs_to(key = folder_id, references = id)]
    folder: toasty::Deferred<Folder>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Slot {
    #[key]
    #[auto]
    id: Uuid,
    grp: String,
    #[rush(actor)]
    owner_id: i64,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A refusal must be the specific internal error, naming what was refused.
fn assert_refused<T>(res: onrush_orm::Result<T>, needle: &str) {
    match res {
        Ok(_) => panic!("expected a refusal containing `{needle}`, got Ok"),
        Err(e) => {
            assert_eq!(e.status_code(), 500, "{e}");
            assert!(e.to_string().contains(needle), "{e}");
        }
    }
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Folder>()
        .register::<Secret>()
        .register::<Slot>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

/// User 1 owns a folder holding user 2's secret; user 2 owns a secret in a folder owned by 1.
async fn folder_with_foreign_secret(repo: &Repo) -> (Uuid, Uuid) {
    let f = repo
        .as_actor(Actor::user(1))
        .create::<Folder>(&params(&[("name", "user1-private-folder")]))
        .await
        .unwrap();
    // The server attaches it: user 2 could not name user 1's folder (ADR 0015).
    let s = repo
        .create_with::<Secret>(
            Changeset::new()
                .put(Secret::BODY, "user2-private")
                .put(Secret::WRITER_ID, 2)
                .put(Secret::FOLDER_ID, f.id),
        )
        .await
        .unwrap();
    (f.id, s.id)
}

#[tokio::test]
async fn preload_of_an_actor_aware_child_is_refused() {
    let repo = setup().await;
    folder_with_foreign_secret(&repo).await;
    let res = repo
        .as_actor(Actor::user(1))
        .query::<Folder>()
        .unwrap()
        .preload(Folder::SECRETS)
        .all()
        .await;
    assert_refused(res, "cannot preload");
}

#[tokio::test]
async fn preload_of_an_actor_aware_parent_is_refused() {
    let repo = setup().await;
    folder_with_foreign_secret(&repo).await;
    let res = repo
        .as_actor(Actor::user(2))
        .query::<Secret>()
        .unwrap()
        .preload(Secret::FOLDER)
        .all()
        .await;
    assert_refused(res, "cannot preload");
}

#[tokio::test]
async fn relation_predicate_over_an_actor_aware_child_is_refused() {
    let repo = setup().await;
    folder_with_foreign_secret(&repo).await;
    let me = repo.as_actor(Actor::user(1));
    let oracle = me
        .query::<Folder>()
        .unwrap()
        .filter(Folder::SECRETS.any(Secret::BODY.like("user2%")))
        .count()
        .await;
    assert_refused(oracle, "relation predicate");
    // Also when nested in a combinator.
    let nested = me
        .query::<Folder>()
        .unwrap()
        .filter(
            Folder::NAME
                .eq("x")
                .or(Folder::SECRETS.none(Secret::BODY.eq("y"))),
        )
        .all()
        .await;
    assert_refused(nested, "relation predicate");
    // A raw tree with a relation predicate is refused as well.
    let raw = me
        .query::<Folder>()
        .unwrap()
        .filter_dyn(Folder::SECRETS.any(Secret::BODY.eq("y")).node().clone())
        .all()
        .await;
    assert_refused(raw, "relation predicate");
}

#[tokio::test]
async fn system_and_plain_repo_may_still_preload_and_filter_relations() {
    let repo = setup().await;
    folder_with_foreign_secret(&repo).await;
    let rows = repo
        .as_actor(Actor::System)
        .query::<Folder>()
        .unwrap()
        .preload(Folder::SECRETS)
        .all()
        .await
        .unwrap();
    assert_eq!(rows[0].secrets.get().len(), 1);
    let n = repo
        .query::<Folder>()
        .filter(Folder::SECRETS.any(Secret::BODY.like("user2%")))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 1);
}

async fn slot(repo: &Repo, user: i64, grp: &str) -> Uuid {
    repo.as_actor(Actor::user(user))
        .create::<Slot>(&params(&[("grp", grp)]))
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn delete_unless_last_does_not_count_foreign_siblings() {
    let repo = setup().await;
    let mine = slot(&repo, 1, "g").await;
    let theirs = slot(&repo, 2, "g").await;
    let me = repo.as_actor(Actor::user(1));
    // My row is the last of mine in the group: the foreign row is not a survivor.
    let n = me
        .query::<Slot>()
        .unwrap()
        .filter(Slot::ID.eq(mine))
        .delete_unless_last(SiblingGuard::Require, "grp")
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert!(repo.fetch::<Slot>(mine).await.unwrap().is_some());
    // The foreign row is unreachable as a target.
    let n = me
        .query::<Slot>()
        .unwrap()
        .filter(Slot::ID.eq(theirs))
        .delete_unless_last(SiblingGuard::Waive, "grp")
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert!(repo.fetch::<Slot>(theirs).await.unwrap().is_some());
    // With a second row of my own in the group, deletion proceeds.
    let _second = slot(&repo, 1, "g").await;
    let n = me
        .query::<Slot>()
        .unwrap()
        .filter(Slot::ID.eq(mine))
        .delete_unless_last(SiblingGuard::Require, "grp")
        .await
        .unwrap();
    assert_eq!(n, 1);
}

/// An empty `is_not_in([])` folds to "always true" and is dropped from the filter
/// list; the owner seed is a separate top-level filter, so it must survive the fold
/// on every terminal — a read, an `OR` group, an aggregate and the bulk writes.
#[tokio::test]
async fn an_empty_is_not_in_never_widens_the_owner_scope() {
    let repo = setup().await;
    for owner in [1, 2] {
        for grp in ["a", "b"] {
            repo.as_actor(Actor::user(owner))
                .create::<Slot>(&params(&[("grp", grp)]))
                .await
                .unwrap();
        }
    }
    let none: Vec<&str> = Vec::new();
    let mine = repo.as_actor(Actor::user(1));
    let n = mine
        .query::<Slot>()
        .unwrap()
        .filter(Slot::GRP.is_not_in(none.clone()))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);
    let n = mine
        .query::<Slot>()
        .unwrap()
        .filter(Slot::GRP.is_not_in(none.clone()).or(Slot::GRP.eq("zzz")))
        .all()
        .await
        .unwrap()
        .len();
    assert_eq!(n, 2);
    let groups = mine
        .query::<Slot>()
        .unwrap()
        .filter(Slot::GRP.is_not_in(none.clone()))
        .group_count(Slot::GRP)
        .await
        .unwrap();
    assert_eq!(groups.iter().map(|(_, c)| *c).sum::<u64>(), 2, "{groups:?}");
    let gone = mine
        .query::<Slot>()
        .unwrap()
        .filter(Slot::GRP.is_not_in(none.clone()))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(gone, 2);
    assert_eq!(
        repo.count::<Slot>().await.unwrap(),
        2,
        "user 2's rows survive"
    );
}
