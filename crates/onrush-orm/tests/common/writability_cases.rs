//! The runtime writability guards (ADR 0006, P0): what a changeset can and cannot write.
//! B1 and B2: a bulk write refuses the key and every other managed column. B3: a `cast` of
//! the owner column is dropped. B4: a `cast` of an attachment column is dropped, and a `put`
//! of one writes on create. Shared by the SQLite test (`writability_guards.rs`) and the
//! PostgreSQL lane (`postgres.rs`), so both backends run the same assertions.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Error, FieldRef, Repo, Resource, toasty};

const ALICE: i64 = 1;

// Hand-built handles take the default `Writable` class, so the compiler lets them through
// where the derived consts would not (ADR 0006, W7). These cases test the RUNTIME guard
// that still holds for such code: a generic helper, a `RawChangeset`, an edge.
const RAW_ID: FieldRef<WgPost, Uuid> = FieldRef::new("id");
const RAW_CREATED_AT: FieldRef<WgPost, i64> = FieldRef::new("created_at");
const RAW_UPDATED_AT: FieldRef<WgPost, i64> = FieldRef::new("updated_at");
const RAW_DELETED_AT: FieldRef<WgPost, Option<i64>> = FieldRef::new("deleted_at");
const RAW_NOTE: FieldRef<WgPost, Option<String>> = FieldRef::new("note");
const RAW_OWNER_ID: FieldRef<WgPost, i64> = FieldRef::new("owner_id");
const RAW_COVER: FieldRef<WgPost, Option<String>> = FieldRef::new("cover");

/// A resource with one column of each managed class, an owner and an attachment.
#[derive(Clone, toasty::Model, Resource)]
pub struct WgPost {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(attachment)]
    pub cover: Option<String>,
    #[rush(skip)]
    pub note: Option<String>,
    #[rush(created_at)]
    pub created_at: i64,
    #[rush(updated_at)]
    pub updated_at: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[has_many]
    pub comments: onrush_orm::HasMany<WgComment>,
}

/// A child of `WgPost`: the rows that a rewritten key would orphan.
#[derive(Clone, toasty::Model, Resource)]
pub struct WgComment {
    #[key]
    #[auto]
    pub id: Uuid,
    pub body: String,
    #[index]
    pub wg_post_id: Uuid,
    #[belongs_to(key = wg_post_id, references = id)]
    pub wg_post: onrush_orm::BelongsTo<WgPost>,
}

/// A resource that declares a `#[policy]`, with an attachment and an `updated_at` column: the
/// attachments helper writes it through `ActorRepo::set_column_authorized`.
#[derive(Clone, toasty::Model, Resource)]
pub struct WgPolicyDoc {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(attachment)]
    pub scan: Option<String>,
    #[rush(updated_at)]
    pub updated_at: i64,
}

#[onrush_orm::actions]
impl WgPolicyDoc {
    /// The owner may update.
    #[policy(update)]
    fn owner_updates(actor: &Actor, row: &WgPolicyDoc) -> Access {
        if actor.user_id_as::<i64>() == Some(row.owner_id) {
            Access::allow()
        } else {
            Access::deny()
        }
    }
}

pub const TABLES: [&str; 3] = ["wg_posts", "wg_comments", "wg_policy_docs"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn seed(repo: &Repo) -> WgPost {
    repo.as_actor(Actor::user(ALICE))
        .create::<WgPost>(&params(&[("title", "first")]))
        .await
        .unwrap()
}

fn assert_managed(err: Error, column: &str, class: &str) {
    assert!(matches!(err, Error::Internal(_)), "a 500, got {err:?}");
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("`{column}` is a managed column")) && msg.contains(class),
        "the error names the column and its class: {msg}"
    );
}

/// B1: a bulk write never rewrites the key. The children keep their parent.
pub async fn case_update_all_refuses_the_key(repo: &Repo) {
    let post = seed(repo).await;
    repo.create_with::<WgComment>(
        Changeset::new()
            .put(WgComment::BODY, "c1")
            .put(WgComment::WG_POST_ID, post.id),
    )
    .await
    .unwrap();

    let new_key = Uuid::now_v7();
    let rewrite = || Changeset::<WgPost>::new().put(RAW_ID, new_key);
    let q = || repo.query::<WgPost>().filter(WgPost::ID.eq(post.id));
    assert_managed(
        q().update_all_skipping_hook(rewrite()).await.unwrap_err(),
        "id",
        "primary key",
    );
    assert_managed(
        q().update_all(rewrite()).await.unwrap_err(),
        "id",
        "primary key",
    );
    // The scoped query of an actor refuses it too.
    let me = repo.as_actor(Actor::user(ALICE));
    assert_managed(
        me.query::<WgPost>()
            .unwrap()
            .update_all(rewrite())
            .await
            .unwrap_err(),
        "id",
        "primary key",
    );
    // A `cast` of the key reaches the same guard.
    let cast = Changeset::<WgPost>::new().cast(&params(&[("id", &new_key.to_string())]), RAW_ID);
    assert!(q().update_all(cast).await.is_err());

    assert!(repo.fetch::<WgPost>(new_key).await.unwrap().is_none());
    assert!(repo.fetch::<WgPost>(post.id).await.unwrap().is_some());
    let kids = repo
        .query::<WgComment>()
        .filter(WgComment::WG_POST_ID.eq(post.id))
        .count()
        .await
        .unwrap();
    assert_eq!(kids, 1, "the child keeps its parent");
}

/// B2: a bulk write refuses the timestamps, the soft-delete marker and a `skip` column, by
/// `put` and by `cast`. The framework's own bulk paths (`destroy_all`, `restore`) still work.
pub async fn case_update_all_refuses_managed_columns(repo: &Repo) {
    let post = seed(repo).await;
    let q = || repo.query::<WgPost>().filter(WgPost::ID.eq(post.id));

    assert_managed(
        q().update_all(Changeset::new().put(RAW_CREATED_AT, 1_i64))
            .await
            .unwrap_err(),
        "created_at",
        "created_at",
    );
    assert_managed(
        q().update_all(Changeset::new().put(RAW_UPDATED_AT, 1_i64))
            .await
            .unwrap_err(),
        "updated_at",
        "updated_at",
    );
    assert_managed(
        q().update_all(Changeset::new().put(RAW_DELETED_AT, Some(1_i64)))
            .await
            .unwrap_err(),
        "deleted_at",
        "soft_delete",
    );
    assert_managed(
        q().update_all(Changeset::new().put(RAW_NOTE, Some("x".to_string())))
            .await
            .unwrap_err(),
        "note",
        "skip",
    );
    // A `cast` of `created_at` is a write that names the column too.
    assert_managed(
        q().update_all(Changeset::new().cast(&params(&[("created_at", "1")]), RAW_CREATED_AT))
            .await
            .unwrap_err(),
        "created_at",
        "created_at",
    );

    let stored = repo.fetch::<WgPost>(post.id).await.unwrap().unwrap();
    assert_eq!(stored.created_at, post.created_at);
    assert_eq!(stored.updated_at, post.updated_at);
    assert!(stored.deleted_at.is_none());

    // A plain bulk write still works and stamps `updated_at`.
    let n = q()
        .update_all(Changeset::new().put(WgPost::TITLE, "renamed"))
        .await
        .unwrap();
    assert_eq!(n, 1);
    let stored = repo.fetch::<WgPost>(post.id).await.unwrap().unwrap();
    assert_eq!(stored.title, "renamed");
    assert!(stored.updated_at >= post.updated_at);

    // The framework writes the marker itself: destroy_all and restore are unaffected.
    assert_eq!(q().destroy_all().await.unwrap(), 1);
    assert!(repo.fetch::<WgPost>(post.id).await.unwrap().is_none());
    assert!(repo.restore::<WgPost>(post.id).await.unwrap());
    assert!(repo.fetch::<WgPost>(post.id).await.unwrap().is_some());
}

/// B3: a `cast` of the owner column is dropped on the trusted `Repo`, as a `put` is the only
/// way to set it.
pub async fn case_a_cast_owner_is_dropped(repo: &Repo) {
    let post = seed(repo).await;
    assert_eq!(post.owner_id, ALICE);
    let attack = params(&[("owner_id", "9"), ("title", "mine")]);
    let allow = (WgPost::TITLE, RAW_OWNER_ID);

    let updated = repo
        .update_with::<WgPost>(post.id, Changeset::new().cast(&attack, allow))
        .await
        .unwrap();
    assert_eq!(updated.title, "mine");
    assert_eq!(updated.owner_id, ALICE, "the cast owner is dropped");

    repo.query::<WgPost>()
        .filter(WgPost::ID.eq(post.id))
        .update_all(Changeset::new().cast(&attack, allow))
        .await
        .unwrap();
    let stored = repo.fetch::<WgPost>(post.id).await.unwrap().unwrap();
    assert_eq!(stored.owner_id, ALICE, "a bulk cast owner is dropped");

    // A server `put` of the owner still writes.
    let moved = repo
        .update_with::<WgPost>(post.id, Changeset::new().put(WgPost::OWNER_ID, 5_i64))
        .await
        .unwrap();
    assert_eq!(moved.owner_id, 5);
}

/// B4: a `cast` of an attachment column is dropped on create and update. A `put` writes it
/// on create and on update.
pub async fn case_attachment_columns(repo: &Repo) {
    let post = seed(repo).await;
    assert!(post.cover.is_none());
    let attack = params(&[("cover", "../evil"), ("title", "t")]);
    let allow = (WgPost::TITLE, RAW_COVER);

    let updated = repo
        .update_with::<WgPost>(post.id, Changeset::new().cast(&attack, allow))
        .await
        .unwrap();
    assert_eq!(updated.title, "t");
    assert!(updated.cover.is_none(), "the cast storage key is dropped");

    let me = repo.as_actor(Actor::user(ALICE));
    let updated = me
        .update_with::<WgPost>(post.id, Changeset::new().cast(&attack, allow))
        .await
        .unwrap();
    assert!(updated.cover.is_none(), "dropped on an ActorRepo too");

    let created = repo
        .create_with::<WgPost>(
            Changeset::new()
                .cast(&attack, allow)
                .put(WgPost::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    assert!(created.cover.is_none(), "a cast cover on create is dropped");

    let created = repo
        .create_with::<WgPost>(
            Changeset::new()
                .put(WgPost::TITLE, "uploaded")
                .put(WgPost::OWNER_ID, ALICE)
                .put(WgPost::COVER, Some("posts/1/cover.png".to_string())),
        )
        .await
        .unwrap();
    assert_eq!(created.cover.as_deref(), Some("posts/1/cover.png"));

    let updated = repo
        .update_with::<WgPost>(
            post.id,
            Changeset::new().put(WgPost::COVER, Some("posts/2/cover.png".to_string())),
        )
        .await
        .unwrap();
    assert_eq!(updated.cover.as_deref(), Some("posts/2/cover.png"));
}

/// The attachment write of a resource with a `#[policy]` (`set_column_authorized`) leaves
/// `updated_at` to the update bridge. It does not put the managed column itself.
pub async fn case_policy_attachment_write_stamps_updated_at(repo: &Repo) {
    let me = repo.as_actor(Actor::user(ALICE));
    let doc = me
        .create::<WgPolicyDoc>(&params(&[("title", "scan")]))
        .await
        .unwrap();
    let before = me
        .set_column_authorized::<WgPolicyDoc>(doc.id, "scan", "docs/1/scan.bin".to_string())
        .await
        .unwrap();
    assert!(
        before.scan.is_none(),
        "it returns the row as it was before the write"
    );
    let stored = repo.fetch::<WgPolicyDoc>(doc.id).await.unwrap().unwrap();
    assert_eq!(stored.scan.as_deref(), Some("docs/1/scan.bin"));
    assert!(stored.updated_at >= doc.updated_at);
}

/// Runs every case, each on a fresh table.
pub async fn exercise(repo: &Repo) {
    case_update_all_refuses_the_key(repo).await;
    case_update_all_refuses_managed_columns(repo).await;
    case_a_cast_owner_is_dropped(repo).await;
    case_attachment_columns(repo).await;
    case_policy_attachment_write_stamps_updated_at(repo).await;
}
