//! After-commit change notices at the data layer (the design's §7 matrix, items 1-9). Shared by
//! the SQLite test (`change_notices.rs`, one `#[tokio::test]` per case) and the PostgreSQL lane
//! (`postgres.rs`, every case on one database).
//!
//! Every case reads the notices through `onrush_test::ChangeLog`, a sink that records exactly
//! what a subscriber would receive: the notices of committed writes, after the outermost
//! commit.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, Actor, AnyId, BulkOp, ChangeKind, ChangeNotice, Changeset, Error, Filter, Repo,
    Resource, Result, SiblingGuard, actions, toasty,
};
use onrush_test::ChangeLog;

/// A plain (not actor-aware), soft-deletable record with a private column.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(private)]
    pub secret: Option<String>,
    #[rush(readonly)]
    pub status: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// A plain record the guarded delete runs on (no soft delete, no policies).
#[derive(Clone, toasty::Model, Resource)]
pub struct CnTag {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
}

fn hook(cs: Changeset<CnDoc>) -> Changeset<CnDoc> {
    if cs.get(CnDoc::TITLE).as_deref() == Some("banned") {
        return cs.add_error(CnDoc::TITLE, "is banned");
    }
    cs
}

/// An owner-scoped record with a validation hook and typed actions.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
pub struct CnDoc {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl CnDoc {
    /// Publish a document.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(CnDoc::STATUS, "published"))
    }

    /// Start a draft with just a title.
    #[action(args(CnDoc::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(CnDoc::STATUS, "draft"))
    }

    /// Writes through the unscoped transaction, then publishes: the notices of both writes
    /// belong to the action's transaction.
    #[action(many)]
    async fn stamp(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.unscoped_tx()
            .await
            .create_with::<CnTag>(Changeset::new().put(CnTag::LABEL, "stamp"))
            .await?;
        Ok(Changeset::new().put(CnDoc::STATUS, "stamped"))
    }
}

/// An owner-scoped record whose rules are declared policies.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnGated {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl CnGated {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<CnGated> {
        Filter::owned_by(actor)
    }

    #[policy(create)]
    fn labelled(_actor: &Actor) -> Filter<CnGated> {
        CnGated::LABEL.ne("nope")
    }

    #[policy(update)]
    fn writable(actor: &Actor) -> Filter<CnGated> {
        Filter::owned_by(actor)
    }

    #[policy(destroy)]
    fn removable(actor: &Actor) -> Filter<CnGated> {
        Filter::owned_by(actor)
    }

    /// Relabel it.
    #[action]
    fn relabel(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(CnGated::LABEL, "relabelled"))
    }
}

/// An owner-scoped parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub cards: onrush_orm::HasMany<CnCard>,
}

/// A soft-deletable child of `CnBoard`, owner-scoped itself.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnCard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 40)]
    pub title: String,
    #[rush(parent)]
    #[index]
    pub cn_board_id: Uuid,
    #[rush(actor)]
    pub writer_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[belongs_to(key = cn_board_id, references = id)]
    pub cn_board: onrush_orm::BelongsTo<CnBoard>,
    #[has_many]
    pub items: onrush_orm::HasMany<CnItem>,
}

/// A child of `CnCard`, so a grandchild of `CnBoard`: parent-scoped, hard-deleted.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(parent)]
    #[index]
    pub cn_card_id: Uuid,
    #[belongs_to(key = cn_card_id, references = id)]
    pub cn_card: onrush_orm::BelongsTo<CnCard>,
}

/// A soft-deletable parent of plain children.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnFolder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[has_many]
    pub files: onrush_orm::HasMany<CnFile>,
}

/// A plain child of `CnFolder`.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnFile {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[index]
    pub cn_folder_id: Uuid,
    #[belongs_to(key = cn_folder_id, references = id)]
    pub cn_folder: onrush_orm::BelongsTo<CnFolder>,
}

/// A parent whose children keep a nullable key: destroying it detaches them.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnGroup {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[has_many]
    pub members: onrush_orm::HasMany<CnMember>,
}

/// A child of `CnGroup` with a nullable foreign key.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnMember {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[index]
    pub cn_group_id: Option<Uuid>,
    #[belongs_to(key = cn_group_id, references = id)]
    pub cn_group: onrush_orm::BelongsTo<Option<CnGroup>>,
}

/// A tree: a topic's children keep a nullable key to it, so destroying a topic detaches them.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnTopic {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[index]
    pub up_id: Option<Uuid>,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<Option<CnTopic>>,
    #[has_many(pair = up)]
    pub subtopics: onrush_orm::HasMany<CnTopic>,
}

/// An account with a required `has_one`: the engine deletes the account with its badge.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnAccount {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[has_one]
    pub badge: onrush_orm::HasOne<CnBadge>,
    #[has_many]
    pub logins: onrush_orm::HasMany<CnLogin>,
}

/// The required `has_one` child of `CnAccount`.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnBadge {
    #[key]
    #[auto]
    pub id: Uuid,
    pub code: String,
    #[unique]
    pub cn_account_id: Uuid,
    #[belongs_to(key = cn_account_id, references = id)]
    pub cn_account: onrush_orm::BelongsTo<CnAccount>,
}

/// A plain child of `CnAccount`.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnLogin {
    #[key]
    #[auto]
    pub id: Uuid,
    pub at: i64,
    #[index]
    pub cn_account_id: Uuid,
    #[belongs_to(key = cn_account_id, references = id)]
    pub cn_account: onrush_orm::BelongsTo<CnAccount>,
}

/// A vault with a required `has_one` whose `belongs_to` is nullable.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnVault {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[has_one]
    pub vault_key: onrush_orm::HasOne<CnVaultKey>,
}

/// The `has_one` child of `CnVault`, with a nullable key.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnVaultKey {
    #[key]
    #[auto]
    pub id: Uuid,
    pub code: String,
    #[unique]
    pub cn_vault_id: Option<Uuid>,
    #[belongs_to(key = cn_vault_id, references = id)]
    pub cn_vault: onrush_orm::BelongsTo<Option<CnVault>>,
}

/// A parent whose child stores a nullable key but declares a required `belongs_to`.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnShelf {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[has_many]
    pub jars: onrush_orm::HasMany<CnJar>,
}

/// The engine reads the `belongs_to` (required), not the column (nullable): it deletes a jar.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnJar {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[index]
    pub cn_shelf_id: Option<Uuid>,
    #[belongs_to(key = cn_shelf_id, references = id)]
    pub cn_shelf: onrush_orm::BelongsTo<CnShelf>,
}

/// A parent whose children keep a private, nullable key.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnClub {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[has_many]
    pub fans: onrush_orm::HasMany<CnFan>,
}

/// A child of `CnClub` whose key column is `#[rush(private)]`.
#[derive(Clone, toasty::Model, Resource)]
pub struct CnFan {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(private)]
    #[index]
    pub cn_club_id: Option<Uuid>,
    #[belongs_to(key = cn_club_id, references = id)]
    pub cn_club: onrush_orm::BelongsTo<Option<CnClub>>,
}

pub const TABLES: [&str; 21] = [
    "cn_notes",
    "cn_tags",
    "cn_docs",
    "cn_gateds",
    "cn_boards",
    "cn_cards",
    "cn_items",
    "cn_folders",
    "cn_files",
    "cn_groups",
    "cn_members",
    "cn_topics",
    "cn_accounts",
    "cn_badges",
    "cn_logins",
    "cn_shelves",
    "cn_jars",
    "cn_clubs",
    "cn_fans",
    "cn_vaults",
    "cn_vault_keys",
];

const ALICE: i64 = 1;
const BOB: i64 = 2;

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub async fn sqlite_repo() -> Repo {
    let repo = register(Repo::builder())
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

pub fn register(builder: onrush_orm::RepoBuilder) -> onrush_orm::RepoBuilder {
    builder
        .register::<CnNote>()
        .register::<CnTag>()
        .register::<CnDoc>()
        .register::<CnGated>()
        .register::<CnBoard>()
        .register::<CnCard>()
        .register::<CnItem>()
        .register::<CnFolder>()
        .register::<CnFile>()
        .register::<CnGroup>()
        .register::<CnMember>()
        .register::<CnTopic>()
        .register::<CnAccount>()
        .register::<CnBadge>()
        .register::<CnLogin>()
        .register::<CnShelf>()
        .register::<CnJar>()
        .register::<CnClub>()
        .register::<CnFan>()
        .register::<CnVault>()
        .register::<CnVaultKey>()
}

async fn note(repo: &Repo, title: &str) -> CnNote {
    repo.create::<CnNote>(&params(&[("title", title)]))
        .await
        .unwrap()
}

async fn doc(repo: &Repo, owner: i64, title: &str) -> CnDoc {
    repo.as_actor(Actor::user(owner))
        .create::<CnDoc>(&params(&[("title", title)]))
        .await
        .unwrap()
}

fn aid(id: Uuid) -> AnyId {
    AnyId::Uuid(id)
}

fn only(log: &ChangeLog) -> ChangeNotice {
    let mut all = log.notices();
    assert_eq!(all.len(), 1, "expected exactly one notice, got {all:?}");
    all.remove(0)
}

/// Item 1: autocommit create/update/destroy/restore/purge each emit once, with the right kind,
/// id and fields, and a private column is never listed.
pub async fn case_autocommit_writes_emit_once(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);

    let n = repo
        .create_with::<CnNote>(
            CnNote::changeset(&params(&[("title", "first")])).put(CnNote::SECRET, "hunter2"),
        )
        .await
        .unwrap();
    let created = only(&log);
    assert_eq!(created.kind, ChangeKind::Created);
    assert_eq!(created.ids, vec![aid(n.id)]);
    assert_eq!(created.count, 1);
    assert!(created.fields.contains(&"title".to_string()), "{created:?}");
    assert!(
        !created.fields.contains(&"secret".to_string()),
        "a private column is never listed: {created:?}"
    );
    assert_eq!(created.action, None);
    assert_eq!(created.parent, None);
    log.clear();

    repo.update::<CnNote>(n.id, &params(&[("title", "second")]))
        .await
        .unwrap();
    let updated = only(&log);
    assert_eq!(updated.kind, ChangeKind::Updated);
    assert_eq!(updated.ids, vec![aid(n.id)]);
    assert_eq!(updated.fields, vec!["title".to_string()]);
    log.clear();

    // Writing only a private column still notifies, and names no column.
    repo.update_with::<CnNote>(n.id, Changeset::new().put(CnNote::SECRET, "rotated"))
        .await
        .unwrap();
    let rotated = only(&log);
    assert_eq!(rotated.kind, ChangeKind::Updated);
    assert!(rotated.fields.is_empty(), "{rotated:?}");
    log.clear();

    assert!(repo.destroy::<CnNote>(n.id).await.unwrap());
    let destroyed = only(&log);
    assert_eq!(destroyed.kind, ChangeKind::Destroyed);
    assert_eq!(destroyed.ids, vec![aid(n.id)]);
    assert!(destroyed.fields.is_empty());
    log.clear();

    assert!(repo.restore::<CnNote>(n.id).await.unwrap());
    let restored = only(&log);
    assert_eq!(restored.kind, ChangeKind::Restored);
    assert_eq!(restored.ids, vec![aid(n.id)]);
    log.clear();

    assert!(repo.purge::<CnNote>(n.id).await.unwrap());
    let purged = only(&log);
    assert_eq!(purged.kind, ChangeKind::Purged);
    assert_eq!(purged.ids, vec![aid(n.id)]);

    // The table key, not the struct name, keys the notice.
    assert_eq!(purged.resource, "cn_notes");
}

/// A notice carries no row data and no actor: structurally (the wire has no field for either)
/// and in fact (no value from the row shows up in the bytes).
pub async fn case_a_notice_carries_no_row_data_or_actor(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    let d = doc(repo, ALICE, "a-very-telling-title").await;
    repo.as_actor(Actor::user(ALICE))
        .run(CnDoc::ACTION_PUBLISH, d.id)
        .await
        .unwrap();
    let notices = log.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    for notice in &notices {
        let bytes = notice.encode();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            !text.contains("a-very-telling-title"),
            "row data leaked: {text}"
        );
        assert!(!text.contains("published"), "row data leaked: {text}");
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let mut keys: Vec<&str> = wire
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["a", "f", "ids", "k", "n", "p", "r", "v"],
            "{text}"
        );
        // Decoding is lossless: the notice is exactly its fields.
        assert_eq!(ChangeNotice::decode(&bytes).as_ref(), Some(notice));
    }
}

/// Item 2: a transaction's notices appear only after its commit, in write order.
pub async fn case_notices_publish_only_after_commit(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    let inside = log.clone();
    let id = repo
        .transaction(async |tx| {
            let a = tx.create::<CnNote>(&params(&[("title", "tx-a")])).await?;
            assert!(inside.notices().is_empty(), "nothing before the commit");
            tx.update::<CnNote>(a.id, &params(&[("title", "tx-b")]))
                .await?;
            assert!(
                inside.notices().is_empty(),
                "still nothing before the commit"
            );
            Ok(a.id)
        })
        .await
        .unwrap();
    let notices = log.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[0].kind, ChangeKind::Created);
    assert_eq!(notices[1].kind, ChangeKind::Updated);
    assert!(notices.iter().all(|n| n.ids == vec![aid(id)]));
}

/// Item 3: `Err`, a validation error, a panic and a cancelled future each emit nothing.
pub async fn case_rollback_emits_nothing(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    let before = repo.count::<CnNote>().await.unwrap();

    // An `Err` from the closure.
    let err = repo
        .transaction(async |tx| {
            tx.create::<CnNote>(&params(&[("title", "rolled-back")]))
                .await?;
            Err::<(), _>(Error::bad_request("no"))
        })
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 400);

    // A validation error on a later write rolls the earlier one back too.
    let err = repo
        .transaction(async |tx| {
            tx.create::<CnNote>(&params(&[("title", "also-rolled-back")]))
                .await?;
            tx.create::<CnNote>(&params(&[("title", "")])).await?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");

    // A panic inside the closure (on a spawned task, so it can be caught).
    let task_repo = repo.clone();
    let joined = tokio::spawn(async move {
        task_repo
            .transaction(async |tx| {
                tx.create::<CnNote>(&params(&[("title", "panicked")]))
                    .await?;
                if true {
                    panic!("boom");
                }
                Ok(())
            })
            .await
    })
    .await;
    assert!(joined.is_err_and(|e| e.is_panic()), "the task must panic");

    // A cancelled (dropped) future.
    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        repo.transaction(async |tx| {
            tx.create::<CnNote>(&params(&[("title", "cancelled")]))
                .await?;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(())
        }),
    )
    .await;
    assert!(cancelled.is_err(), "the transaction must be cut off");

    // Give the fire-and-forget rollback of the dropped transaction a moment.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(log.notices().is_empty(), "{:?}", log.notices());
    assert_eq!(repo.count::<CnNote>().await.unwrap(), before);
}

/// Item 4: a savepoint that rolls back drops its own notices, a released one merges into its
/// parent, and an outer rollback drops everything, three savepoints deep.
pub async fn case_savepoints_merge_or_drop(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);

    // An inner `Err` inside an outer `Ok`: only the outer's notices.
    let kept = repo
        .transaction(async |tx| {
            let a = tx
                .create::<CnNote>(&params(&[("title", "outer-a")]))
                .await?;
            let inner = tx
                .transaction(async |sp| {
                    sp.create::<CnNote>(&params(&[("title", "dropped")]))
                        .await?;
                    Err::<(), _>(Error::bad_request("inner"))
                })
                .await;
            assert!(inner.is_err());
            let c = tx
                .create::<CnNote>(&params(&[("title", "outer-c")]))
                .await?;
            Ok((a.id, c.id))
        })
        .await
        .unwrap();
    let ids: Vec<_> = log.notices().iter().flat_map(|n| n.ids.clone()).collect();
    assert_eq!(ids, vec![aid(kept.0), aid(kept.1)]);
    log.clear();

    // An inner `Ok` inside an outer `Err`: nothing.
    let err = repo
        .transaction(async |tx| {
            tx.transaction(async |sp| {
                sp.create::<CnNote>(&params(&[("title", "released-then-lost")]))
                    .await?;
                Ok(())
            })
            .await?;
            Err::<(), _>(Error::bad_request("outer"))
        })
        .await;
    assert!(err.is_err());
    assert!(log.notices().is_empty(), "{:?}", log.notices());

    // Three deep: s3 rolls back (dropped), s2 and s1 release (merged in order), outer commits.
    let ids = repo
        .transaction(async |tx| {
            let a = tx.create::<CnNote>(&params(&[("title", "d0")])).await?;
            let (b, c) = tx
                .transaction(async |s1| {
                    let b = s1.create::<CnNote>(&params(&[("title", "d1")])).await?;
                    let c = s1
                        .transaction(async |s2| {
                            let c = s2.create::<CnNote>(&params(&[("title", "d2")])).await?;
                            let lost = s2
                                .transaction(async |s3| {
                                    s3.create::<CnNote>(&params(&[("title", "d3")])).await?;
                                    Err::<(), _>(Error::bad_request("s3"))
                                })
                                .await;
                            assert!(lost.is_err());
                            Ok(c)
                        })
                        .await?;
                    Ok((b, c))
                })
                .await?;
            Ok((a.id, b.id, c.id))
        })
        .await
        .unwrap();
    let got: Vec<_> = log.notices().iter().flat_map(|n| n.ids.clone()).collect();
    assert_eq!(got, vec![aid(ids.0), aid(ids.1), aid(ids.2)]);
    log.clear();

    // s2 releases into s1, then s1 fails: everything s2 merged goes with it.
    let err = repo
        .transaction(async |tx| {
            tx.transaction(async |s1| {
                s1.transaction(async |s2| {
                    s2.create::<CnNote>(&params(&[("title", "e2")])).await?;
                    Ok(())
                })
                .await?;
                Err::<(), _>(Error::bad_request("s1"))
            })
            .await
            .ok();
            Ok(())
        })
        .await;
    assert!(err.is_ok());
    assert!(log.notices().is_empty(), "{:?}", log.notices());
}

/// Item 6: a write that changes nothing emits nothing.
pub async fn case_a_no_op_write_emits_nothing(repo: &Repo) {
    let n = note(repo, "no-op").await;
    let d = doc(repo, ALICE, "no-op").await;
    let log = ChangeLog::attach_repo(repo);

    assert!(!repo.destroy::<CnNote>(Uuid::now_v7()).await.unwrap());
    assert!(!repo.purge::<CnNote>(Uuid::now_v7()).await.unwrap());
    assert!(
        !repo.restore::<CnNote>(n.id).await.unwrap(),
        "a live row is not restored"
    );

    // A destroy of a row the actor does not own is `Ok(false)`, hidden, no notice.
    assert!(
        !repo
            .as_actor(Actor::user(BOB))
            .destroy::<CnDoc>(d.id)
            .await
            .unwrap()
    );

    // An update with no changes is a validation error, not a write.
    let err = repo
        .update_with::<CnNote>(n.id, Changeset::new())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    // A second destroy of an already-hidden row removes nothing.
    assert!(repo.destroy::<CnNote>(n.id).await.unwrap());
    log.clear();
    assert!(!repo.destroy::<CnNote>(n.id).await.unwrap());
    assert!(log.notices().is_empty(), "{:?}", log.notices());
}

/// Item 7: typed actions: `Updated` + the action name; a refused `run_many` emits nothing; a
/// collection action is `Created` + the action name.
pub async fn case_typed_actions_name_the_action(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let d = doc(repo, ALICE, "act").await;
    let log = ChangeLog::attach_repo(repo);

    repo.as_actor(alice)
        .run(CnDoc::ACTION_PUBLISH, d.id)
        .await
        .unwrap();
    let ran = only(&log);
    assert_eq!(ran.kind, ChangeKind::Updated);
    assert_eq!(ran.action.as_deref(), Some("publish"));
    assert_eq!(ran.ids, vec![aid(d.id)]);
    assert_eq!(ran.fields, vec!["status".to_string()]);
    log.clear();

    // `run_many` over three ids, the third somebody else's: all or nothing.
    let mine = [doc(repo, ALICE, "m1").await, doc(repo, ALICE, "m2").await];
    let theirs = doc(repo, BOB, "b1").await;
    log.clear();
    let err = repo
        .as_actor(alice)
        .run_many(CnDoc::ACTION_PUBLISH, &[mine[0].id, mine[1].id, theirs.id])
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404, "{err:?}");
    assert!(log.notices().is_empty(), "{:?}", log.notices());

    // The same call without the foreign id: three notices from one transaction.
    repo.as_actor(alice)
        .run_many(CnDoc::ACTION_PUBLISH, &[mine[0].id, mine[1].id])
        .await
        .unwrap();
    let notices = log.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(
        notices
            .iter()
            .all(|n| n.action.as_deref() == Some("publish"))
    );

    // An action that also writes through the unscoped transaction: both notices.
    log.clear();
    repo.as_actor(alice)
        .run(CnDoc::ACTION_STAMP, d.id)
        .await
        .unwrap();
    let notices = log.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[0].kind, ChangeKind::Created);
    assert_eq!(notices[0].resource, "cn_tags");
    assert_eq!(notices[0].action, None);
    assert_eq!(notices[1].action.as_deref(), Some("stamp"));
    log.clear();

    // A collection action creates a row.
    let drafted = repo
        .as_actor(alice)
        .run_collection_with_args(CnDoc::ACTION_DRAFT, &params(&[("title", "drafty")]))
        .await
        .unwrap();
    let created = only(&log);
    assert_eq!(created.kind, ChangeKind::Created);
    assert_eq!(created.action.as_deref(), Some("draft"));
    assert_eq!(created.ids, vec![aid(drafted.id)]);
}

/// Item 8: a create refused by the create policy rolls back and emits nothing; the actor-scoped
/// paths with a policy, a hook and a child guard each emit exactly once.
pub async fn case_actor_paths_emit_once(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let log = ChangeLog::attach_repo(repo);

    // Refused create: the inserted row is rolled back, no notice.
    let before = repo
        .as_actor(Actor::System)
        .count::<CnGated>()
        .await
        .unwrap();
    let err = repo
        .as_actor(alice)
        .create::<CnGated>(&params(&[("label", "nope")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "{err:?}");
    assert!(log.notices().is_empty(), "{:?}", log.notices());
    assert_eq!(
        repo.as_actor(Actor::System)
            .count::<CnGated>()
            .await
            .unwrap(),
        before
    );

    // Policy paths: create, update, typed action, destroy: once each.
    let g = repo
        .as_actor(alice)
        .create::<CnGated>(&params(&[("label", "fine")]))
        .await
        .unwrap();
    assert_eq!(only(&log).kind, ChangeKind::Created);
    log.clear();
    repo.as_actor(alice)
        .update::<CnGated>(g.id, &params(&[("label", "fresh")]))
        .await
        .unwrap();
    assert_eq!(only(&log).kind, ChangeKind::Updated);
    log.clear();
    repo.as_actor(alice)
        .run(CnGated::ACTION_RELABEL, g.id)
        .await
        .unwrap();
    assert_eq!(only(&log).action.as_deref(), Some("relabel"));
    log.clear();
    assert!(repo.as_actor(alice).destroy::<CnGated>(g.id).await.unwrap());
    assert_eq!(only(&log).kind, ChangeKind::Destroyed);
    log.clear();

    // A hook (CnDoc has one): the update runs in a locked transaction, still once.
    let d = doc(repo, ALICE, "hooked").await;
    log.clear();
    repo.as_actor(alice)
        .update_with::<CnDoc>(d.id, Changeset::new().put(CnDoc::TITLE, "hooked-2"))
        .await
        .unwrap();
    assert_eq!(only(&log).kind, ChangeKind::Updated);
    log.clear();
    // A hook refusal emits nothing.
    let err = repo
        .as_actor(alice)
        .update_with::<CnDoc>(d.id, Changeset::new().put(CnDoc::TITLE, "banned"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(log.notices().is_empty(), "{:?}", log.notices());
    // The plain repo's hooked update goes through a transaction too.
    repo.update::<CnDoc>(d.id, &params(&[("title", "hooked-3")]))
        .await
        .unwrap();
    assert_eq!(only(&log).kind, ChangeKind::Updated);
    log.clear();

    // A child guard: every write through `under` carries the parent key where it is read back.
    let board = repo
        .as_actor(alice)
        .create::<CnBoard>(&params(&[("name", "b")]))
        .await
        .unwrap();
    log.clear();
    let under = repo
        .as_actor(alice)
        .under::<CnBoard>(board.id)
        .await
        .unwrap();
    let card = under
        .create::<CnCard>(&params(&[("title", "c1")]))
        .await
        .unwrap();
    let created = only(&log);
    assert_eq!(created.kind, ChangeKind::Created);
    assert_eq!(created.parent, Some(aid(board.id)));
    log.clear();
    under
        .update::<CnCard>(card.id, &params(&[("title", "c2")]))
        .await
        .unwrap();
    let updated = only(&log);
    assert_eq!(updated.kind, ChangeKind::Updated);
    assert_eq!(updated.parent, Some(aid(board.id)));
    log.clear();
    // A destroy, restore and purge return only a bool, but the notice still names the parent
    // (read before the write: a hard delete leaves nothing to read after it).
    assert!(under.destroy::<CnCard>(card.id).await.unwrap());
    let destroyed = only(&log);
    assert_eq!(destroyed.kind, ChangeKind::Destroyed);
    assert_eq!(destroyed.parent, Some(aid(board.id)));
    log.clear();
    assert!(under.restore::<CnCard>(card.id).await.unwrap());
    let restored = only(&log);
    assert_eq!(restored.kind, ChangeKind::Restored);
    assert_eq!(restored.parent, Some(aid(board.id)));
    log.clear();
    assert!(under.purge::<CnCard>(card.id).await.unwrap());
    let purged = only(&log);
    assert_eq!(purged.kind, ChangeKind::Purged);
    assert_eq!(purged.parent, Some(aid(board.id)));
    log.clear();
    // Through the plain repo and inside a transaction too, and a refused write says nothing.
    let again = under
        .create::<CnCard>(&params(&[("title", "c3")]))
        .await
        .unwrap();
    log.clear();
    repo.transaction(async |tx| {
        assert!(tx.destroy::<CnCard>(again.id).await?);
        assert!(tx.restore::<CnCard>(again.id).await?);
        assert!(tx.purge::<CnCard>(again.id).await?);
        Ok(())
    })
    .await
    .unwrap();
    let batch = log.notices();
    assert_eq!(batch.len(), 3, "{batch:?}");
    assert!(batch.iter().all(|n| n.parent == Some(aid(board.id))));
    log.clear();
    assert!(!repo.destroy::<CnCard>(again.id).await.unwrap());
    assert!(log.notices().is_empty(), "{:?}", log.notices());
}

/// Slice 2: bulk writes name the ids they touched (`RETURNING`), so a record subscriber gets a
/// precise notice instead of a "maybe me"; zero rows still say nothing.
pub async fn case_bulk_writes_name_their_ids(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    let tag = Uuid::now_v7().simple().to_string();
    let prefix = format!("b{}", &tag[..8]);

    // Zero rows: nothing, for every bulk verb.
    let none = || CnNote::TITLE.like(format!("{prefix}-none%"));
    assert_eq!(
        repo.query::<CnNote>()
            .filter(none())
            .update_all(Changeset::new().put(CnNote::STATUS, "x"))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        repo.query::<CnNote>()
            .filter(none())
            .destroy_all()
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        repo.query::<CnNote>()
            .filter(none())
            .purge_all()
            .await
            .unwrap(),
        0
    );
    assert!(log.notices().is_empty(), "{:?}", log.notices());

    let mut made = Vec::new();
    for i in 0..3 {
        made.push(aid(note(repo, &format!("{prefix}-{i}")).await.id));
    }
    made.sort_by_key(|id| id.to_string());
    log.clear();
    let mine = || CnNote::TITLE.like(format!("{prefix}-%"));
    let sorted = |mut ids: Vec<AnyId>| {
        ids.sort_by_key(|id| id.to_string());
        ids
    };

    let n = repo
        .query::<CnNote>()
        .filter(mine())
        .update_all(Changeset::new().put(CnNote::STATUS, "bulked"))
        .await
        .unwrap();
    assert_eq!(n, 3);
    let updated = only(&log);
    assert_eq!(updated.kind, ChangeKind::Updated, "{updated:?}");
    assert_eq!(updated.count, 3);
    assert_eq!(sorted(updated.ids.clone()), made);
    assert_eq!(updated.fields, vec!["status".to_string()]);
    assert_eq!(updated.parent, None);
    log.clear();

    assert_eq!(
        repo.query::<CnNote>()
            .filter(mine())
            .destroy_all()
            .await
            .unwrap(),
        3
    );
    let destroyed = only(&log);
    assert_eq!(destroyed.kind, ChangeKind::Destroyed, "{destroyed:?}");
    assert_eq!(destroyed.count, 3);
    assert_eq!(sorted(destroyed.ids.clone()), made);
    assert!(destroyed.fields.is_empty());
    log.clear();

    // `coarse_notice()` opts one write out of collecting ids: a row count, no ids.
    let coarse = repo
        .query::<CnNote>()
        .filter(mine())
        .with_trashed()
        .coarse_notice()
        .update_all(Changeset::new().put(CnNote::STATUS, "quiet"))
        .await
        .unwrap();
    assert_eq!(coarse, 3);
    let coarse = only(&log);
    assert_eq!(coarse.kind, ChangeKind::Bulk(BulkOp::Update));
    assert_eq!(coarse.count, 3);
    assert!(coarse.ids.is_empty());
    assert_eq!(coarse.fields, vec!["status".to_string()]);
    log.clear();

    assert_eq!(
        repo.query::<CnNote>()
            .filter(mine())
            .with_trashed()
            .purge_all()
            .await
            .unwrap(),
        3
    );
    let purged = only(&log);
    assert_eq!(purged.kind, ChangeKind::Purged, "{purged:?}");
    assert_eq!(purged.count, 3);
    assert_eq!(sorted(purged.ids.clone()), made);
    log.clear();

    // The guarded single-row delete names the row it removed.
    let a = repo
        .create::<CnTag>(&params(&[("label", "guarded")]))
        .await
        .unwrap();
    repo.create::<CnTag>(&params(&[("label", "guarded")]))
        .await
        .unwrap();
    log.clear();
    let removed = repo
        .query::<CnTag>()
        .filter(CnTag::ID.eq(a.id))
        .delete_unless_last(SiblingGuard::Require, "label")
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let guarded = only(&log);
    assert_eq!(guarded.kind, ChangeKind::Destroyed);
    assert_eq!(guarded.ids, vec![aid(a.id)]);
    log.clear();
    // A refused guard (the last sibling) removes nothing and says nothing.
    let last = repo
        .query::<CnTag>()
        .filter(CnTag::LABEL.eq("guarded"))
        .first()
        .await
        .unwrap()
        .unwrap();
    let refused = repo
        .query::<CnTag>()
        .filter(CnTag::ID.eq(last.id))
        .delete_unless_last(SiblingGuard::Require, "label")
        .await
        .unwrap();
    assert_eq!(refused, 0);
    assert!(log.notices().is_empty(), "{:?}", log.notices());
}

/// The id cap: a bulk write over exactly `MAX_BULK_IDS` rows is precise, one row more falls
/// back to a coarse `Bulk` with the true count.
pub async fn case_bulk_ids_stop_at_the_cap(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    let cap = onrush_orm::changes::MAX_BULK_IDS;
    assert_eq!(cap, 1000, "the documented cap");
    let tag = Uuid::now_v7().simple().to_string();
    let label = format!("cap{}", &tag[..8]);
    let fill = |n: usize| {
        let label = label.clone();
        async move {
            repo.transaction(async |tx| {
                for _ in 0..n {
                    tx.create_with::<CnTag>(Changeset::new().put(CnTag::LABEL, label.clone()))
                        .await?;
                }
                Ok(())
            })
            .await
            .unwrap();
        }
    };

    fill(cap).await;
    log.clear();
    let removed = repo
        .query::<CnTag>()
        .filter(CnTag::LABEL.eq(label.clone()))
        .purge_all()
        .await
        .unwrap();
    assert_eq!(removed, cap as u64);
    let at_cap = only(&log);
    assert_eq!(
        at_cap.kind,
        ChangeKind::Purged,
        "exactly the cap stays precise"
    );
    assert_eq!(at_cap.ids.len(), cap);
    assert_eq!(at_cap.count, cap as u64);
    let unique: std::collections::HashSet<_> = at_cap.ids.iter().collect();
    assert_eq!(unique.len(), cap, "every id once");
    log.clear();

    fill(cap + 1).await;
    log.clear();
    let removed = repo
        .query::<CnTag>()
        .filter(CnTag::LABEL.eq(label.clone()))
        .purge_all()
        .await
        .unwrap();
    assert_eq!(removed, cap as u64 + 1);
    let past = only(&log);
    assert_eq!(
        past.kind,
        ChangeKind::Bulk(BulkOp::Purge),
        "one past the cap is coarse"
    );
    assert_eq!(past.count, cap as u64 + 1, "the count stays true");
    assert!(past.ids.is_empty());
}

/// Slice 2: a parent-scoped resource's bulk writes carry the parent: per row from `RETURNING`
/// (one notice per parent, from the plain repo too), and through `under` even when the write
/// is too big to name its rows.
pub async fn case_parent_bulk_writes(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let log = ChangeLog::attach_repo(repo);
    let make_board = |name: &'static str| async move {
        repo.as_actor(alice)
            .create::<CnBoard>(&params(&[("name", name)]))
            .await
            .unwrap()
    };
    let (one, two) = (make_board("one").await, make_board("two").await);
    let card = |board: Uuid, title: String| async move {
        repo.transaction(async |tx| {
            tx.create_with::<CnCard>(
                Changeset::new()
                    .put(CnCard::TITLE, title)
                    .put(CnCard::CN_BOARD_ID, board)
                    .put(CnCard::WRITER_ID, ALICE),
            )
            .await
        })
        .await
        .unwrap()
    };
    let mut ones = Vec::new();
    for i in 0..2 {
        ones.push(card(one.id, format!("o{i}")).await.id);
    }
    let twos = [card(two.id, "t0".into()).await.id];
    log.clear();

    // Through `under`: precise ids, the parent on the notice.
    let under = repo.as_actor(alice).under::<CnBoard>(one.id).await.unwrap();
    let n = under
        .query::<CnCard>()
        .unwrap()
        .update_all(Changeset::new().put(CnCard::TITLE, "renamed"))
        .await
        .unwrap();
    assert_eq!(n, 2);
    let updated = only(&log);
    assert_eq!(updated.kind, ChangeKind::Updated);
    assert_eq!(updated.parent, Some(aid(one.id)));
    assert_eq!(updated.count, 2);
    assert_eq!(updated.ids.len(), 2);
    log.clear();

    // From the plain repo across two parents: one notice per parent, one batch.
    let n = repo
        .query::<CnCard>()
        .filter(CnCard::TITLE.like("%"))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 3);
    let mut notices = log.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    notices.sort_by_key(|n| n.count);
    assert!(notices.iter().all(|n| n.kind == ChangeKind::Destroyed));
    assert_eq!(notices[0].parent, Some(aid(two.id)));
    assert_eq!(
        notices[0].ids,
        twos.iter().copied().map(aid).collect::<Vec<_>>()
    );
    assert_eq!(notices[1].parent, Some(aid(one.id)));
    assert_eq!(notices[1].ids.len(), ones.len());
    log.clear();

    // `under` above the id cap: coarse, but the parent is still named.
    let cap = onrush_orm::changes::MAX_BULK_IDS;
    repo.transaction(async |tx| {
        for i in 0..=cap {
            tx.create_with::<CnCard>(
                Changeset::new()
                    .put(CnCard::TITLE, format!("many-{i}"))
                    .put(CnCard::CN_BOARD_ID, one.id)
                    .put(CnCard::WRITER_ID, ALICE),
            )
            .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    log.clear();
    let under = repo.as_actor(alice).under::<CnBoard>(one.id).await.unwrap();
    let n = under
        .query::<CnCard>()
        .unwrap()
        .filter(CnCard::TITLE.like("many-%"))
        .update_all(Changeset::new().put(CnCard::TITLE, "many"))
        .await
        .unwrap();
    assert_eq!(n, cap as u64 + 1);
    let coarse = only(&log);
    assert_eq!(coarse.kind, ChangeKind::Bulk(BulkOp::Update));
    assert_eq!(coarse.parent, Some(aid(one.id)));
    assert_eq!(coarse.count, cap as u64 + 1);
    assert!(coarse.ids.is_empty());
    log.clear();
    let n = under
        .query::<CnCard>()
        .unwrap()
        .filter(CnCard::TITLE.eq("many"))
        .purge_all()
        .await
        .unwrap();
    assert_eq!(n, cap as u64 + 1);
    let coarse = only(&log);
    assert_eq!(coarse.kind, ChangeKind::Bulk(BulkOp::Purge));
    assert_eq!(coarse.parent, Some(aid(one.id)));
}

/// A row that moves to another parent (a trusted `put` of the parent key) leaves the old
/// parent's list as well as joining the new one: both parent topics hear it. A bulk move cannot
/// name the old parents, so it is coarse (the bulk topic, which every parent view hears).
pub async fn case_a_moved_row_tells_both_parents(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let log = ChangeLog::attach_repo(repo);
    let board = |name: &'static str| async move {
        repo.as_actor(alice)
            .create::<CnBoard>(&params(&[("name", name)]))
            .await
            .unwrap()
    };
    let (from, to) = (board("from").await, board("to").await);
    let card = repo
        .transaction(async |tx| {
            tx.create_with::<CnCard>(
                Changeset::new()
                    .put(CnCard::TITLE, "mover")
                    .put(CnCard::CN_BOARD_ID, from.id)
                    .put(CnCard::WRITER_ID, ALICE),
            )
            .await
        })
        .await
        .unwrap();
    log.clear();

    repo.update_with::<CnCard>(card.id, Changeset::new().put(CnCard::CN_BOARD_ID, to.id))
        .await
        .unwrap();
    let notices = log.notices();
    let mut parents: Vec<_> = notices.iter().map(|n| n.parent).collect();
    parents.sort_by_key(|p| p.map(|p| p.to_string()));
    let mut want = vec![Some(aid(from.id)), Some(aid(to.id))];
    want.sort_by_key(|p| p.map(|p| p.to_string()));
    assert_eq!(parents, want, "{notices:?}");
    assert!(notices.iter().all(|n| n.kind == ChangeKind::Updated));
    assert!(notices.iter().all(|n| n.ids == vec![aid(card.id)]));
    log.clear();

    // An update that keeps the parent says it once.
    repo.update_with::<CnCard>(card.id, Changeset::new().put(CnCard::TITLE, "stays"))
        .await
        .unwrap();
    assert_eq!(only(&log).parent, Some(aid(to.id)));
    log.clear();

    // A bulk move: coarse, with no parent, so every parent view re-reads.
    let n = repo
        .query::<CnCard>()
        .filter(CnCard::ID.eq(card.id))
        .update_all(Changeset::new().put(CnCard::CN_BOARD_ID, from.id))
        .await
        .unwrap();
    assert_eq!(n, 1);
    let moved = only(&log);
    assert_eq!(moved.kind, ChangeKind::Bulk(BulkOp::Update), "{moved:?}");
    assert_eq!(moved.parent, None);
    assert_eq!(moved.count, 1);
}

/// Item 9, the cap: 256 notices for a resource stay individual; the 257th collapses them into
/// one `Bulk` with the running count.
pub async fn case_a_flood_collapses_into_one_bulk(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    repo.transaction(async |tx| {
        for i in 0..256 {
            tx.create::<CnTag>(&params(&[("label", &format!("flood-{i}"))]))
                .await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let notices = log.for_resource::<CnTag>();
    assert_eq!(notices.len(), 256, "the cap itself stays precise");
    assert!(notices.iter().all(|n| n.kind == ChangeKind::Created));
    log.clear();

    repo.transaction(async |tx| {
        for i in 0..257 {
            tx.create::<CnTag>(&params(&[("label", &format!("flood-{i}"))]))
                .await?;
        }
        // Another resource in the same transaction is unaffected by the collapse.
        tx.create::<CnNote>(&params(&[("title", "bystander")]))
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    let tags = log.for_resource::<CnTag>();
    assert_eq!(tags.len(), 1, "{tags:?}");
    assert_eq!(tags[0].kind, ChangeKind::Bulk(BulkOp::Mixed));
    assert_eq!(tags[0].count, 257);
    assert!(tags[0].ids.is_empty());
    let notes = log.for_resource::<CnNote>();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].kind, ChangeKind::Created);
}

/// A notice of a parent-scoped row that does not know its parent (a manual notice, the
/// attachments' key-filtered write) has a coarse bulk notice beside it. Every parent view
/// listens on the bulk topic, so it hears that one. Without it, no parent view hears the write.
pub async fn case_an_unparented_child_notice_reaches_parent_views(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let log = ChangeLog::attach_repo(repo);
    let board = repo
        .as_actor(alice)
        .create::<CnBoard>(&params(&[("name", "unparented")]))
        .await
        .unwrap();
    let card = repo
        .create_with::<CnCard>(
            Changeset::new()
                .put(CnCard::TITLE, "card")
                .put(CnCard::CN_BOARD_ID, board.id)
                .put(CnCard::WRITER_ID, ALICE),
        )
        .await
        .unwrap();
    log.clear();
    let bulk = onrush_orm::changes::bulk_topic::<CnCard>();
    let reaches_bulk =
        |notices: &[ChangeNotice]| notices.iter().any(|n| n.topics().contains(&bulk));

    repo.notify_changed_now::<CnCard>(ChangeKind::Destroyed, [card.id])
        .unwrap();
    let notices = log.notices();
    assert!(reaches_bulk(&notices), "{notices:?}");
    assert!(
        notices
            .iter()
            .any(|n| n.kind == ChangeKind::Destroyed && n.ids == vec![aid(card.id)])
    );
    log.clear();

    let n = repo
        .query::<CnCard>()
        .filter(CnCard::ID.eq(card.id))
        .update_all_by_key_skipping_hook(Changeset::new().put(CnCard::TITLE, "keyed"), card.id)
        .await
        .unwrap();
    assert_eq!(n, 1);
    let notices = log.notices();
    assert!(reaches_bulk(&notices), "{notices:?}");
    log.clear();

    // A resource with no parent column gets no extra notice.
    repo.notify_changed_now::<CnNote>(ChangeKind::Destroyed, [Uuid::now_v7()])
        .unwrap();
    assert_eq!(log.notices().len(), 1);
}

/// E7: a manual notice for a write the ORM did not make is buffered with the transaction's own
/// (dropped on rollback), or published right now outside one.
pub async fn case_manual_notices(repo: &Repo) {
    let log = ChangeLog::attach_repo(repo);
    let id = Uuid::now_v7();

    repo.transaction(async |tx| {
        tx.notify_changed::<CnNote>(ChangeKind::Updated, [id])?;
        assert!(log.notices().is_empty(), "buffered until the commit");
        Ok(())
    })
    .await
    .unwrap();
    let got = only(&log);
    assert_eq!(got.kind, ChangeKind::Updated);
    assert_eq!(got.ids, vec![aid(id)]);
    log.clear();

    let rolled = repo
        .transaction(async |tx| {
            tx.notify_changed::<CnNote>(ChangeKind::Updated, [id])?;
            Err::<(), _>(Error::bad_request("no"))
        })
        .await;
    assert!(rolled.is_err());
    assert!(log.notices().is_empty());

    repo.notify_changed_now::<CnNote>(ChangeKind::Destroyed, [id])
        .unwrap();
    assert_eq!(only(&log).kind, ChangeKind::Destroyed);
}

/// The notices of `log` for one table, in the order they went out.
fn of(log: &ChangeLog, table: &str) -> Vec<ChangeNotice> {
    log.notices()
        .into_iter()
        .filter(|n| n.resource == table)
        .collect()
}

async fn board_with_cards(repo: &Repo, cards: usize) -> (CnBoard, Vec<Uuid>) {
    let board = repo
        .as_actor(Actor::user(ALICE))
        .create::<CnBoard>(&params(&[("name", "cascade")]))
        .await
        .unwrap();
    let mut ids = Vec::new();
    repo.transaction(async |tx| {
        for i in 0..cards {
            let card = tx
                .create_with::<CnCard>(
                    Changeset::new()
                        .put(CnCard::TITLE, format!("card-{i}"))
                        .put(CnCard::CN_BOARD_ID, board.id)
                        .put(CnCard::WRITER_ID, ALICE),
                )
                .await?;
            ids.push(card.id);
        }
        Ok(())
    })
    .await
    .unwrap();
    (board, ids)
}

async fn item(repo: &Repo, card: Uuid, label: &str) -> Uuid {
    repo.create_with::<CnItem>(
        Changeset::new()
            .put(CnItem::LABEL, label)
            .put(CnItem::CN_CARD_ID, card),
    )
    .await
    .unwrap()
    .id
}

fn sorted(mut ids: Vec<AnyId>) -> Vec<AnyId> {
    ids.sort_by_key(ToString::to_string);
    ids
}

/// Destroying a parent that declares `has_many` tells the children's topics too: the same
/// ids and parent keys a direct bulk write on them reports, and a grandchild level as well.
pub async fn case_a_cascade_notifies_every_level(repo: &Repo) {
    let (board, cards) = board_with_cards(repo, 2).await;
    let first = item(repo, cards[0], "a").await;
    let second = item(repo, cards[0], "b").await;
    let third = item(repo, cards[1], "c").await;
    let log = ChangeLog::attach_repo(repo);

    assert!(repo.destroy::<CnBoard>(board.id).await.unwrap());
    // The parent's own notice is unchanged.
    let boards = of(&log, "cn_boards");
    assert_eq!(boards.len(), 1, "{boards:?}");
    assert_eq!(boards[0].kind, ChangeKind::Destroyed);
    assert_eq!(boards[0].ids, vec![aid(board.id)]);

    // The cards are a plain hard delete (the engine ignores their soft-delete column), so the
    // notice says `Purged`. The cards name their board as parent.
    let card_notices = of(&log, "cn_cards");
    assert_eq!(card_notices.len(), 1, "{card_notices:?}");
    assert_eq!(card_notices[0].kind, ChangeKind::Purged);
    assert_eq!(card_notices[0].parent, Some(aid(board.id)));
    assert_eq!(card_notices[0].count, 2);
    assert_eq!(
        sorted(card_notices[0].ids.clone()),
        sorted(cards.iter().copied().map(aid).collect())
    );
    assert!(
        card_notices[0]
            .topics()
            .contains(&onrush_orm::changes::parent_topic::<CnCard>(board.id)),
        "a parent view of the board hears it"
    );

    // The items: one notice per card, each on its card's parent topic.
    let mut item_notices = of(&log, "cn_items");
    item_notices.sort_by_key(|n| n.count);
    assert_eq!(item_notices.len(), 2, "{item_notices:?}");
    assert!(item_notices.iter().all(|n| n.kind == ChangeKind::Destroyed));
    assert_eq!(item_notices[0].parent, Some(aid(cards[1])));
    assert_eq!(item_notices[0].ids, vec![aid(third)]);
    assert_eq!(item_notices[1].parent, Some(aid(cards[0])));
    assert_eq!(
        sorted(item_notices[1].ids.clone()),
        sorted(vec![aid(first), aid(second)])
    );
    assert_eq!(log.notices().len(), 1 + 1 + 2, "nothing else is sent");
    // The rows are gone, as the notices say.
    assert_eq!(repo.count::<CnItem>().await.unwrap(), 0);
    assert!(repo.fetch::<CnCard>(cards[0]).await.unwrap().is_none());
    log.clear();

    // `purge` of a parent with no children sends the parent's notice alone.
    let (empty, _) = board_with_cards(repo, 0).await;
    log.clear();
    assert!(repo.purge::<CnBoard>(empty.id).await.unwrap());
    assert_eq!(log.notices().len(), 1, "{:?}", log.notices());
}

/// The cascade notices join the parent's notice in the transaction's outbox: a rollback sends
/// none of them, a commit sends them all after the commit, and a savepoint that rolls back
/// drops the ones it holds.
pub async fn case_a_rolled_back_cascade_sends_nothing(repo: &Repo) {
    let (board, cards) = board_with_cards(repo, 2).await;
    item(repo, cards[0], "kept").await;
    let log = ChangeLog::attach_repo(repo);

    let err = repo
        .transaction(async |tx| {
            assert!(tx.destroy::<CnBoard>(board.id).await?);
            assert!(log.notices().is_empty(), "nothing before the commit");
            Err::<(), _>(Error::bad_request("no"))
        })
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert!(log.notices().is_empty(), "{:?}", log.notices());
    assert_eq!(repo.count::<CnItem>().await.unwrap(), 1, "rolled back");

    // A savepoint that fails drops its own cascade; the outer commit sends the rest.
    repo.transaction(async |tx| {
        let inner = tx
            .transaction(async |sp| {
                sp.destroy::<CnBoard>(board.id).await?;
                Err::<(), _>(Error::bad_request("no"))
            })
            .await;
        assert!(inner.is_err());
        Ok(())
    })
    .await
    .unwrap();
    assert!(log.notices().is_empty(), "{:?}", log.notices());

    repo.transaction(async |tx| {
        tx.destroy::<CnBoard>(board.id).await?;
        assert!(log.notices().is_empty(), "nothing before the commit");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(of(&log, "cn_boards").len(), 1);
    assert_eq!(of(&log, "cn_cards").len(), 1);
    assert_eq!(of(&log, "cn_items").len(), 1);
}

/// At the id cap a child table stays precise; one row above it the table gets one coarse
/// `Bulk` notice, and a level below it is still precise (its own read is bounded on its own).
pub async fn case_a_cascade_stops_naming_ids_at_the_cap(repo: &Repo) {
    let cap = onrush_orm::changes::MAX_BULK_IDS;
    let log = ChangeLog::attach_repo(repo);

    let (exact, exact_cards) = board_with_cards(repo, cap).await;
    log.clear();
    repo.destroy::<CnBoard>(exact.id).await.unwrap();
    let precise = of(&log, "cn_cards");
    assert_eq!(precise.len(), 1, "{}", precise.len());
    assert_eq!(precise[0].kind, ChangeKind::Purged);
    assert_eq!(precise[0].ids.len(), cap);
    assert_eq!(precise[0].parent, Some(aid(exact.id)));
    assert_eq!(exact_cards.len(), cap);

    let (over, over_cards) = board_with_cards(repo, cap + 1).await;
    let deep = item(repo, over_cards[0], "deep").await;
    log.clear();
    repo.destroy::<CnBoard>(over.id).await.unwrap();
    let coarse = of(&log, "cn_cards");
    assert_eq!(coarse.len(), 1, "{coarse:?}");
    assert_eq!(coarse[0].kind, ChangeKind::Bulk(BulkOp::Purge));
    assert!(coarse[0].ids.is_empty());
    assert!(coarse[0].count > cap as u64, "{:?}", coarse[0]);
    assert!(
        coarse[0]
            .topics()
            .contains(&onrush_orm::changes::bulk_topic::<CnCard>()),
        "a parent view hears a coarse notice on the bulk topic"
    );
    let items = of(&log, "cn_items");
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].kind, ChangeKind::Destroyed);
    assert_eq!(items[0].ids, vec![aid(deep)]);
    assert_eq!(repo.count::<CnItem>().await.unwrap(), 0);
}

/// A soft delete is an update of one column: it cascades nowhere, so it sends only the parent's
/// notice and the children stay. A restore is the same. A purge of the (hidden) parent is a
/// real `DELETE` and cascades like any other.
pub async fn case_a_soft_delete_cascades_nothing(repo: &Repo) {
    let folder = repo
        .create::<CnFolder>(&params(&[("name", "docs")]))
        .await
        .unwrap();
    let mut files = Vec::new();
    for name in ["a", "b"] {
        let file = repo
            .create_with::<CnFile>(
                Changeset::new()
                    .put(CnFile::NAME, name)
                    .put(CnFile::CN_FOLDER_ID, folder.id),
            )
            .await
            .unwrap();
        files.push(file.id);
    }
    let log = ChangeLog::attach_repo(repo);

    assert!(repo.destroy::<CnFolder>(folder.id).await.unwrap());
    assert_eq!(only(&log).kind, ChangeKind::Destroyed);
    assert_eq!(repo.count::<CnFile>().await.unwrap(), 2, "children stay");
    log.clear();

    assert!(repo.restore::<CnFolder>(folder.id).await.unwrap());
    assert_eq!(only(&log).kind, ChangeKind::Restored);
    log.clear();

    // Hide it again, then purge the hidden row: the engine deletes the children.
    repo.destroy::<CnFolder>(folder.id).await.unwrap();
    log.clear();
    assert!(repo.purge::<CnFolder>(folder.id).await.unwrap());
    assert_eq!(of(&log, "cn_folders").len(), 1);
    assert_eq!(of(&log, "cn_folders")[0].kind, ChangeKind::Purged);
    let gone = of(&log, "cn_files");
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert_eq!(gone[0].kind, ChangeKind::Destroyed);
    assert_eq!(
        sorted(gone[0].ids.clone()),
        sorted(files.iter().copied().map(aid).collect())
    );
    assert_eq!(repo.count::<CnFile>().await.unwrap(), 0);
}

/// A child with a nullable foreign key is detached, not deleted: it gets an `Updated` notice
/// that names the key column.
pub async fn case_a_detached_child_is_an_update(repo: &Repo) {
    let group = repo
        .create::<CnGroup>(&params(&[("name", "team")]))
        .await
        .unwrap();
    let member = repo
        .create_with::<CnMember>(
            Changeset::new()
                .put(CnMember::NAME, "ann")
                .put(CnMember::CN_GROUP_ID, group.id),
        )
        .await
        .unwrap();
    let log = ChangeLog::attach_repo(repo);

    assert!(repo.destroy::<CnGroup>(group.id).await.unwrap());
    let detached = of(&log, "cn_members");
    assert_eq!(detached.len(), 1, "{detached:?}");
    assert_eq!(detached[0].kind, ChangeKind::Updated);
    assert_eq!(detached[0].ids, vec![aid(member.id)]);
    assert_eq!(detached[0].fields, vec!["cn_group_id".to_string()]);
    let kept = repo.fetch::<CnMember>(member.id).await.unwrap();
    assert!(kept.is_some_and(|m| m.cn_group_id.is_none()));
}

/// A tree (a relation of a model to itself) with a nullable key: the engine detaches the
/// direct children of a destroyed topic, so each of them gets an `Updated` notice. The
/// grandchildren keep their key, so they get none.
pub async fn case_a_detached_subtree_is_an_update(repo: &Repo) {
    let topic = |name: &'static str, up: Option<Uuid>| async move {
        let mut cs = Changeset::new().put(CnTopic::NAME, name);
        if let Some(up) = up {
            cs = cs.put(CnTopic::UP_ID, up);
        }
        repo.create_with::<CnTopic>(cs).await.unwrap().id
    };
    let root = topic("root", None).await;
    let left = topic("left", Some(root)).await;
    let right = topic("right", Some(root)).await;
    let leaf = topic("leaf", Some(left)).await;
    let log = ChangeLog::attach_repo(repo);

    assert!(repo.destroy::<CnTopic>(root).await.unwrap());
    let notices = of(&log, "cn_topics");
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[0].kind, ChangeKind::Destroyed);
    assert_eq!(notices[0].ids, vec![aid(root)]);
    assert_eq!(notices[1].kind, ChangeKind::Updated);
    assert_eq!(notices[1].fields, vec!["up_id".to_string()]);
    assert_eq!(
        sorted(notices[1].ids.clone()),
        sorted(vec![aid(left), aid(right)])
    );
    // What the notices say is what the engine did.
    for id in [left, right] {
        let row = repo.fetch::<CnTopic>(id).await.unwrap().unwrap();
        assert!(row.up_id.is_none());
    }
    let row = repo.fetch::<CnTopic>(leaf).await.unwrap().unwrap();
    assert_eq!(row.up_id, Some(left));
}

/// A required `has_one` (`HasOne<T>`, not `HasOne<Option<T>>`) makes the engine delete the
/// parent with its child, and the parent's other children with it. Each of them gets a notice.
pub async fn case_a_required_has_one_removes_the_parent(repo: &Repo) {
    // The derive's `create` cannot insert a required `has_one` parent alone: Toasty's own
    // create inserts the account with its badge.
    let account = CnAccount::create()
        .name("acct")
        .badge(CnBadge::create().code("b"))
        .exec(&mut repo.db().connection().await.unwrap())
        .await
        .unwrap();
    let badge = repo
        .query::<CnBadge>()
        .filter(CnBadge::CN_ACCOUNT_ID.eq(account.id))
        .first()
        .await
        .unwrap()
        .unwrap();
    let login = repo
        .create_with::<CnLogin>(
            Changeset::new()
                .put(CnLogin::AT, 1_i64)
                .put(CnLogin::CN_ACCOUNT_ID, account.id),
        )
        .await
        .unwrap();
    let log = ChangeLog::attach_repo(repo);

    assert!(repo.destroy::<CnBadge>(badge.id).await.unwrap());
    assert!(repo.fetch::<CnAccount>(account.id).await.unwrap().is_none());
    assert!(repo.fetch::<CnLogin>(login.id).await.unwrap().is_none());
    let badges = of(&log, "cn_badges");
    assert_eq!(badges.len(), 1, "{badges:?}");
    assert_eq!(
        badges[0].ids,
        vec![aid(badge.id)],
        "the badge once, not twice"
    );
    let accounts = of(&log, "cn_accounts");
    assert_eq!(accounts.len(), 1, "{accounts:?}");
    assert_eq!(accounts[0].kind, ChangeKind::Destroyed);
    assert_eq!(accounts[0].ids, vec![aid(account.id)]);
    let logins = of(&log, "cn_logins");
    assert_eq!(logins.len(), 1, "{logins:?}");
    assert_eq!(logins[0].kind, ChangeKind::Destroyed);
    assert_eq!(logins[0].ids, vec![aid(login.id)]);
    assert_eq!(log.notices().len(), 3, "{:?}", log.notices());

    // From the parent side the badge is an ordinary child.
    let account = CnAccount::create()
        .name("acct2")
        .badge(CnBadge::create().code("c"))
        .exec(&mut repo.db().connection().await.unwrap())
        .await
        .unwrap();
    log.clear();
    assert!(repo.destroy::<CnAccount>(account.id).await.unwrap());
    assert_eq!(of(&log, "cn_badges").len(), 1, "{:?}", log.notices());
    assert_eq!(log.notices().len(), 2, "{:?}", log.notices());

    // The engine does not step back over the relation it came through: the vault it deletes
    // with its key does not detach that key again.
    let vault = CnVault::create()
        .name("v")
        .vault_key(CnVaultKey::create().code("k"))
        .exec(&mut repo.db().connection().await.unwrap())
        .await
        .unwrap();
    let key = repo
        .query::<CnVaultKey>()
        .filter(CnVaultKey::CN_VAULT_ID.eq(vault.id))
        .first()
        .await
        .unwrap()
        .unwrap();
    log.clear();
    assert!(repo.destroy::<CnVaultKey>(key.id).await.unwrap());
    assert!(repo.fetch::<CnVault>(vault.id).await.unwrap().is_none());
    let keys = of(&log, "cn_vault_keys");
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0].kind, ChangeKind::Destroyed);
    assert_eq!(of(&log, "cn_vaults").len(), 1, "{:?}", log.notices());
    assert_eq!(log.notices().len(), 2, "{:?}", log.notices());
}

/// The engine chooses delete or detach by the `belongs_to` field, not by the key column: a
/// required `belongs_to` over a nullable column deletes the child, so its notice is `Destroyed`.
pub async fn case_a_required_belongs_to_deletes_over_a_nullable_key(repo: &Repo) {
    let shelf = repo
        .create::<CnShelf>(&params(&[("name", "top")]))
        .await
        .unwrap();
    let jar = repo
        .create_with::<CnJar>(
            Changeset::new()
                .put(CnJar::NAME, "jam")
                .put(CnJar::CN_SHELF_ID, shelf.id),
        )
        .await
        .unwrap();
    let log = ChangeLog::attach_repo(repo);
    assert!(repo.destroy::<CnShelf>(shelf.id).await.unwrap());
    assert!(repo.fetch::<CnJar>(jar.id).await.unwrap().is_none());
    let jars = of(&log, "cn_jars");
    assert_eq!(jars.len(), 1, "{jars:?}");
    assert_eq!(jars[0].kind, ChangeKind::Destroyed);
    assert_eq!(jars[0].ids, vec![aid(jar.id)]);
}

/// A detach of a `#[rush(private)]` key does not name the column, as an update would not.
pub async fn case_a_detached_private_key_is_not_named(repo: &Repo) {
    let club = repo
        .create::<CnClub>(&params(&[("name", "c")]))
        .await
        .unwrap();
    let fan = repo
        .create_with::<CnFan>(
            Changeset::new()
                .put(CnFan::NAME, "f")
                .put(CnFan::CN_CLUB_ID, club.id),
        )
        .await
        .unwrap();
    let log = ChangeLog::attach_repo(repo);
    assert!(repo.destroy::<CnClub>(club.id).await.unwrap());
    let fans = of(&log, "cn_fans");
    assert_eq!(fans.len(), 1, "{fans:?}");
    assert_eq!(fans[0].kind, ChangeKind::Updated);
    assert_eq!(fans[0].ids, vec![aid(fan.id)]);
    assert!(fans[0].fields.is_empty(), "{:?}", fans[0].fields);
}

/// An autocommit destroy is one commit, so its notice and the cascade's go out as one batch
/// (one cluster envelope).
pub async fn case_an_autocommit_cascade_is_one_batch(repo: &Repo) {
    struct Batches(std::sync::Arc<std::sync::Mutex<Vec<usize>>>);
    impl onrush_orm::changes::ChangeSink for Batches {
        fn publish(&self, batch: &[ChangeNotice]) {
            self.0.lock().unwrap().push(batch.len());
        }
    }
    let (board, cards) = board_with_cards(repo, 1).await;
    item(repo, cards[0], "x").await;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    repo.add_change_sink(std::sync::Arc::new(Batches(seen.clone())));
    assert!(repo.destroy::<CnBoard>(board.id).await.unwrap());
    assert_eq!(*seen.lock().unwrap(), vec![3]);
}

// --- bulk deletes cascade as a single destroy does ---------------------------------

/// A name no other case in the shared PostgreSQL database uses.
fn unique(prefix: &str) -> String {
    let tag = Uuid::now_v7().simple().to_string();
    format!("{prefix}{}", &tag[tag.len() - 8..])
}

async fn count_cards_of(repo: &Repo, boards: &[Uuid]) -> u64 {
    repo.query::<CnCard>()
        .with_trashed()
        .filter(CnCard::CN_BOARD_ID.is_in(boards.to_vec()))
        .count()
        .await
        .unwrap()
}

/// `destroy_all` on a parent removes its children and grandchildren, hard: a card that
/// soft-deletes itself, or is already in the trash, goes too. Other parents keep theirs. The
/// notices are those of a single destroy, grouped per parent, in one batch.
pub async fn case_a_bulk_destroy_cascades_every_level(repo: &Repo) {
    struct Batches(std::sync::Arc<std::sync::Mutex<Vec<usize>>>);
    impl onrush_orm::changes::ChangeSink for Batches {
        fn publish(&self, batch: &[ChangeNotice]) {
            self.0.lock().unwrap().push(batch.len());
        }
    }
    let (b1, c1) = board_with_cards(repo, 2).await;
    let (b2, c2) = board_with_cards(repo, 1).await;
    let (keep, ck) = board_with_cards(repo, 2).await;
    let first = item(repo, c1[0], "a").await;
    let second = item(repo, c1[0], "b").await;
    let third = item(repo, c2[0], "c").await;
    let kept = item(repo, ck[0], "k").await;
    // A card in the trash is still a child of its board.
    assert!(repo.destroy::<CnCard>(c1[1]).await.unwrap());
    let log = ChangeLog::attach_repo(repo);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    repo.add_change_sink(std::sync::Arc::new(Batches(seen.clone())));

    let removed = repo
        .query::<CnBoard>()
        .filter(CnBoard::ID.is_in([b1.id, b2.id]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(removed, 2);
    assert_eq!(count_cards_of(repo, &[b1.id, b2.id]).await, 0);
    assert_eq!(count_cards_of(repo, &[keep.id]).await, 2, "others stay");
    assert!(repo.fetch::<CnItem>(kept).await.unwrap().is_some());
    for gone in [first, second, third] {
        assert!(repo.fetch::<CnItem>(gone).await.unwrap().is_none());
    }

    let boards = of(&log, "cn_boards");
    assert_eq!(boards.len(), 1, "{boards:?}");
    assert_eq!(boards[0].kind, ChangeKind::Destroyed);
    assert_eq!(
        sorted(boards[0].ids.clone()),
        sorted(vec![aid(b1.id), aid(b2.id)])
    );
    let mut cards = of(&log, "cn_cards");
    cards.sort_by_key(|n| n.count);
    assert_eq!(cards.len(), 2, "one per board: {cards:?}");
    assert!(cards.iter().all(|n| n.kind == ChangeKind::Purged));
    assert_eq!(cards[0].parent, Some(aid(b2.id)));
    assert_eq!(cards[0].ids, vec![aid(c2[0])]);
    assert_eq!(cards[1].parent, Some(aid(b1.id)));
    assert_eq!(
        sorted(cards[1].ids.clone()),
        sorted(c1.iter().copied().map(aid).collect())
    );
    let mut items = of(&log, "cn_items");
    items.sort_by_key(|n| n.count);
    assert_eq!(items.len(), 2, "one per card: {items:?}");
    assert!(items.iter().all(|n| n.kind == ChangeKind::Destroyed));
    assert_eq!(items[0].parent, Some(aid(c2[0])));
    assert_eq!(items[0].ids, vec![aid(third)]);
    assert_eq!(items[1].parent, Some(aid(c1[0])));
    assert_eq!(
        sorted(items[1].ids.clone()),
        sorted(vec![aid(first), aid(second)])
    );
    assert_eq!(log.notices().len(), 1 + 2 + 2, "nothing else is sent");
    assert_eq!(*seen.lock().unwrap(), vec![5], "one commit, one batch");
    log.clear();

    // `purge_all` is the same delete; no row to remove sends nothing.
    let none = repo
        .query::<CnBoard>()
        .filter(CnBoard::ID.is_in([b1.id, b2.id]))
        .purge_all()
        .await
        .unwrap();
    assert_eq!(none, 0);
    assert!(log.notices().is_empty());
    let n = repo
        .query::<CnBoard>()
        .filter(CnBoard::ID.eq(keep.id))
        .purge_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(count_cards_of(repo, &[keep.id]).await, 0);
    assert!(repo.fetch::<CnItem>(kept).await.unwrap().is_none());
}

/// A nullable key is detached, not deleted, as a single destroy does it. In a tree the filter
/// may match the very column that the detach changes: the children are chosen before, so only
/// the matched roots go, and the detached children stay.
pub async fn case_a_bulk_destroy_detaches_nullable_children(repo: &Repo) {
    let group = |name: &'static str| async move {
        repo.create::<CnGroup>(&params(&[("name", name)]))
            .await
            .unwrap()
    };
    let (g1, g2, g3) = (group("g1").await, group("g2").await, group("g3").await);
    let member = |name: &'static str, group: Uuid| async move {
        repo.create_with::<CnMember>(
            Changeset::new()
                .put(CnMember::NAME, name)
                .put(CnMember::CN_GROUP_ID, group),
        )
        .await
        .unwrap()
        .id
    };
    let (m1, m2) = (member("m1", g1.id).await, member("m2", g2.id).await);
    let m3 = member("m3", g3.id).await;
    let log = ChangeLog::attach_repo(repo);
    let n = repo
        .query::<CnGroup>()
        .filter(CnGroup::ID.is_in([g1.id, g2.id]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 2);
    for id in [m1, m2] {
        let row = repo.fetch::<CnMember>(id).await.unwrap().unwrap();
        assert_eq!(row.cn_group_id, None, "detached, not deleted");
    }
    let kept = repo.fetch::<CnMember>(m3).await.unwrap().unwrap();
    assert_eq!(
        kept.cn_group_id,
        Some(g3.id),
        "another group's member stays"
    );
    let detached = of(&log, "cn_members");
    assert_eq!(detached.len(), 1, "{detached:?}");
    assert_eq!(detached[0].kind, ChangeKind::Updated);
    assert_eq!(detached[0].fields, vec!["cn_group_id".to_string()]);
    assert_eq!(
        sorted(detached[0].ids.clone()),
        sorted(vec![aid(m1), aid(m2)])
    );
    assert_eq!(of(&log, "cn_groups").len(), 1);
    log.clear();

    // A tree. The filter `up_id IS NULL` matches the roots now, and would match their
    // children once the detach has run.
    let name = unique("tree-");
    let topic = |label: &'static str, up: Option<Uuid>| {
        let name = format!("{name}-{label}");
        async move {
            let mut cs = Changeset::new().put(CnTopic::NAME, name);
            if let Some(up) = up {
                cs = cs.put(CnTopic::UP_ID, up);
            }
            repo.create_with::<CnTopic>(cs).await.unwrap().id
        }
    };
    let root = topic("root", None).await;
    let other = topic("other", None).await;
    let left = topic("left", Some(root)).await;
    let right = topic("right", Some(other)).await;
    let leaf = topic("leaf", Some(left)).await;
    log.clear();
    let n = repo
        .query::<CnTopic>()
        .filter(
            CnTopic::NAME
                .like(format!("{name}-%"))
                .and(CnTopic::UP_ID.is_null()),
        )
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(
        n, 2,
        "the two roots, not the children that the detach freed"
    );
    assert!(repo.fetch::<CnTopic>(root).await.unwrap().is_none());
    assert!(repo.fetch::<CnTopic>(other).await.unwrap().is_none());
    for id in [left, right] {
        let row = repo.fetch::<CnTopic>(id).await.unwrap().unwrap();
        assert!(row.up_id.is_none());
    }
    let row = repo.fetch::<CnTopic>(leaf).await.unwrap().unwrap();
    assert_eq!(row.up_id, Some(left), "a grandchild keeps its key");
    let notices = of(&log, "cn_topics");
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[0].kind, ChangeKind::Destroyed);
    assert_eq!(notices[1].kind, ChangeKind::Updated);
    assert_eq!(
        sorted(notices[1].ids.clone()),
        sorted(vec![aid(left), aid(right)])
    );
}

/// A filter on the children (a relation predicate) still chooses the parents once the cascade
/// has removed those children.
pub async fn case_a_bulk_cascade_keeps_a_relation_filter_true(repo: &Repo) {
    let hit = unique("hit-");
    let (b1, _) = board_with_cards(repo, 2).await;
    let (b2, _) = board_with_cards(repo, 1).await;
    repo.transaction(async |tx| {
        tx.create_with::<CnCard>(
            Changeset::new()
                .put(CnCard::TITLE, hit.clone())
                .put(CnCard::CN_BOARD_ID, b1.id)
                .put(CnCard::WRITER_ID, ALICE),
        )
        .await?;
        Ok(())
    })
    .await
    .unwrap();
    let n = repo
        .query::<CnBoard>()
        .filter(CnBoard::CARDS.any(CnCard::TITLE.eq(hit)))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(repo.fetch::<CnBoard>(b1.id).await.unwrap().is_none());
    assert_eq!(count_cards_of(repo, &[b1.id]).await, 0);
    assert!(repo.fetch::<CnBoard>(b2.id).await.unwrap().is_some());
    assert_eq!(count_cards_of(repo, &[b2.id]).await, 1);
}

/// A soft `destroy_all` is an update of the marker: nothing cascades, as a single soft destroy.
/// `purge_all` is a real `DELETE`, and cascades.
pub async fn case_a_soft_bulk_destroy_cascades_nothing(repo: &Repo) {
    let name = unique("soft-");
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for i in 0..2 {
        let folder = repo
            .create::<CnFolder>(&params(&[("name", &format!("{name}-{i}"))]))
            .await
            .unwrap();
        let file = repo
            .create_with::<CnFile>(
                Changeset::new()
                    .put(CnFile::NAME, "f")
                    .put(CnFile::CN_FOLDER_ID, folder.id),
            )
            .await
            .unwrap();
        folders.push(folder.id);
        files.push(file.id);
    }
    let log = ChangeLog::attach_repo(repo);
    let mine = || CnFolder::NAME.like(format!("{name}-%"));

    let n = repo
        .query::<CnFolder>()
        .filter(mine())
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(
        only(&log).kind,
        ChangeKind::Destroyed,
        "{:?}",
        log.notices()
    );
    for id in &files {
        assert!(
            repo.fetch::<CnFile>(*id).await.unwrap().is_some(),
            "children stay"
        );
    }
    log.clear();

    // The folders are in the trash: `purge_all` removes them and their files.
    let n = repo
        .query::<CnFolder>()
        .with_trashed()
        .filter(mine())
        .purge_all()
        .await
        .unwrap();
    assert_eq!(n, 2);
    for id in &files {
        assert!(repo.fetch::<CnFile>(*id).await.unwrap().is_none());
    }
    let gone = of(&log, "cn_folders");
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].kind, ChangeKind::Purged);
    let removed = of(&log, "cn_files");
    assert_eq!(removed.len(), 1, "{removed:?}");
    assert_eq!(removed[0].kind, ChangeKind::Destroyed);
    assert_eq!(
        sorted(removed[0].ids.clone()),
        sorted(files.iter().copied().map(aid).collect())
    );
}

/// The cascade touches the children of the rows the statement removes, and no others: an owner
/// scope, a narrower filter and an `under` scope each keep every other child.
pub async fn case_a_scoped_bulk_destroy_touches_only_its_children(repo: &Repo) {
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    // Two boards of Alice, one of Bob.
    let (a1, ac1) = board_with_cards(repo, 1).await;
    let (a2, ac2) = board_with_cards(repo, 1).await;
    let bob_board = repo
        .as_actor(bob)
        .create::<CnBoard>(&params(&[("name", "bob")]))
        .await
        .unwrap();
    let bob_card = repo
        .create_with::<CnCard>(
            Changeset::new()
                .put(CnCard::TITLE, "bob-card")
                .put(CnCard::CN_BOARD_ID, bob_board.id)
                .put(CnCard::WRITER_ID, BOB),
        )
        .await
        .unwrap()
        .id;
    let (i1, i2, ib) = (
        item(repo, ac1[0], "a1").await,
        item(repo, ac2[0], "a2").await,
        item(repo, bob_card, "b").await,
    );
    let exists = |id: Uuid| async move { repo.fetch::<CnItem>(id).await.unwrap().is_some() };

    // A narrower filter: board a1 only.
    let n = repo
        .as_actor(alice)
        .query::<CnBoard>()
        .unwrap()
        .filter(CnBoard::ID.eq(a1.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(!exists(i1).await);
    assert!(exists(i2).await, "another board of the same owner");
    assert!(exists(ib).await, "another owner");

    // Alice's scope: Bob's board is not hers, so its children stay though the filter names it.
    let n = repo
        .as_actor(alice)
        .query::<CnBoard>()
        .unwrap()
        .filter(CnBoard::ID.is_in([a2.id, bob_board.id]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1, "the owner scope drops Bob's board");
    assert!(!exists(i2).await);
    assert!(exists(ib).await, "Bob's grandchild stays");
    assert_eq!(count_cards_of(repo, &[bob_board.id]).await, 1);
    assert!(repo.fetch::<CnBoard>(bob_board.id).await.unwrap().is_some());

    // An `under` scope: the cards of one board, the cards of that board that Alice owns.
    let (p, pc) = board_with_cards(repo, 2).await;
    let (q, qc) = board_with_cards(repo, 1).await;
    let foreign = repo
        .create_with::<CnCard>(
            Changeset::new()
                .put(CnCard::TITLE, "bob-in-alice")
                .put(CnCard::CN_BOARD_ID, p.id)
                .put(CnCard::WRITER_ID, BOB),
        )
        .await
        .unwrap()
        .id;
    let (ip, iq, iff) = (
        item(repo, pc[0], "p").await,
        item(repo, qc[0], "q").await,
        item(repo, foreign, "f").await,
    );
    let under = repo.as_actor(alice).under::<CnBoard>(p.id).await.unwrap();
    let n = under.query::<CnCard>().unwrap().purge_all().await.unwrap();
    assert_eq!(n, 2, "Alice's two cards of board p");
    assert!(!exists(ip).await);
    assert!(exists(iq).await, "a card of another board");
    assert!(
        exists(iff).await,
        "a card of another owner in the same board"
    );
    assert_eq!(count_cards_of(repo, &[q.id]).await, 1);
    assert_eq!(count_cards_of(repo, &[p.id]).await, 1);
}

/// SQL that refuses every row of `table` for `verb` (`DELETE` or `UPDATE`), and the SQL that
/// removes it again.
async fn refuse(repo: &Repo, pg: bool, verb: &str, table: &str) -> String {
    let name = format!("refuse_{verb}_{table}").to_lowercase();
    let mut conn = repo.db().connection().await.unwrap();
    let steps: Vec<String> = if pg {
        vec![
            "CREATE OR REPLACE FUNCTION rush_cn_refuse() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'refused'; END $$"
                .into(),
            format!(
                "CREATE TRIGGER {name} BEFORE {verb} ON {table} FOR EACH ROW EXECUTE FUNCTION \
                 rush_cn_refuse()"
            ),
        ]
    } else {
        vec![format!(
            "CREATE TRIGGER {name} BEFORE {verb} ON {table} BEGIN SELECT RAISE(ABORT, 'refused'); END"
        )]
    };
    for sql in steps {
        toasty::sql::statement(sql.as_str())
            .exec(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    if pg {
        format!("DROP TRIGGER {name} ON {table}")
    } else {
        format!("DROP TRIGGER {name}")
    }
}

async fn run_sql(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
}

/// A failure in the middle of the cascade, in any statement (the leaves, the middle, the
/// parent, a detach), changes nothing and sends nothing. The connection stays usable.
pub async fn case_a_bulk_cascade_that_fails_changes_nothing(repo: &Repo, pg: bool) {
    let (board, cards) = board_with_cards(repo, 2).await;
    item(repo, cards[0], "x").await;
    let group = repo
        .create::<CnGroup>(&params(&[("name", "g")]))
        .await
        .unwrap();
    let member = repo
        .create_with::<CnMember>(
            Changeset::new()
                .put(CnMember::NAME, "m")
                .put(CnMember::CN_GROUP_ID, group.id),
        )
        .await
        .unwrap();
    let log = ChangeLog::attach_repo(repo);
    for (verb, table) in [
        ("DELETE", "cn_items"),
        ("DELETE", "cn_cards"),
        ("DELETE", "cn_boards"),
    ] {
        let undo = refuse(repo, pg, verb, table).await;
        let failed = repo
            .query::<CnBoard>()
            .filter(CnBoard::ID.eq(board.id))
            .destroy_all()
            .await;
        assert!(failed.is_err(), "{verb} {table}");
        run_sql(repo, &undo).await;
        assert!(
            repo.fetch::<CnBoard>(board.id).await.unwrap().is_some(),
            "{table}"
        );
        assert_eq!(count_cards_of(repo, &[board.id]).await, 2, "{table}");
        assert_eq!(
            repo.query::<CnItem>()
                .filter(CnItem::CN_CARD_ID.eq(cards[0]))
                .count()
                .await
                .unwrap(),
            1,
            "{table}"
        );
        assert!(log.notices().is_empty(), "{table}: {:?}", log.notices());
    }
    // The detach is a write too.
    let undo = refuse(repo, pg, "UPDATE", "cn_members").await;
    let failed = repo
        .query::<CnGroup>()
        .filter(CnGroup::ID.eq(group.id))
        .destroy_all()
        .await;
    assert!(failed.is_err());
    run_sql(repo, &undo).await;
    assert!(repo.fetch::<CnGroup>(group.id).await.unwrap().is_some());
    let kept = repo.fetch::<CnMember>(member.id).await.unwrap().unwrap();
    assert_eq!(kept.cn_group_id, Some(group.id));
    assert!(log.notices().is_empty(), "{:?}", log.notices());

    // With the refusal gone, the same calls work: nothing is left over from the failures.
    let n = repo
        .query::<CnBoard>()
        .filter(CnBoard::ID.eq(board.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(count_cards_of(repo, &[board.id]).await, 0);
    let n = repo
        .query::<CnGroup>()
        .filter(CnGroup::ID.eq(group.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
}

/// Above the id cap a cascaded table sends one coarse notice, and a table below it stays
/// precise, as for a single destroy.
pub async fn case_a_bulk_cascade_stops_naming_ids_at_the_cap(repo: &Repo) {
    let cap = onrush_orm::changes::MAX_BULK_IDS;
    let log = ChangeLog::attach_repo(repo);
    let (over, over_cards) = board_with_cards(repo, cap + 1).await;
    let deep = item(repo, over_cards[0], "deep").await;
    log.clear();
    let n = repo
        .query::<CnBoard>()
        .filter(CnBoard::ID.eq(over.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    let coarse = of(&log, "cn_cards");
    assert_eq!(coarse.len(), 1, "{coarse:?}");
    assert_eq!(coarse[0].kind, ChangeKind::Bulk(BulkOp::Purge));
    assert!(coarse[0].ids.is_empty());
    assert!(coarse[0].count > cap as u64, "{:?}", coarse[0]);
    let items = of(&log, "cn_items");
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].ids, vec![aid(deep)]);
    assert_eq!(count_cards_of(repo, &[over.id]).await, 0);
}

/// `delete_unless_last` cascades as a single destroy does, in the same transaction. A refused
/// delete (the last sibling) cascades nothing.
pub async fn case_delete_unless_last_cascades(repo: &Repo) {
    let owner = 9_000 + i64::from(Uuid::now_v7().as_bytes()[15]) + 1_000;
    let make = |name: &'static str| async move {
        repo.as_actor(Actor::user(owner))
            .create::<CnBoard>(&params(&[("name", name)]))
            .await
            .unwrap()
    };
    let (b1, b2) = (make("one").await, make("two").await);
    let card = |board: Uuid| async move {
        repo.create_with::<CnCard>(
            Changeset::new()
                .put(CnCard::TITLE, "c")
                .put(CnCard::CN_BOARD_ID, board)
                .put(CnCard::WRITER_ID, owner),
        )
        .await
        .unwrap()
        .id
    };
    let (c1, c2) = (card(b1.id).await, card(b2.id).await);
    let (i1, i2) = (item(repo, c1, "1").await, item(repo, c2, "2").await);
    let log = ChangeLog::attach_repo(repo);
    let last = |id: Uuid, guard: SiblingGuard| async move {
        repo.query::<CnBoard>()
            .filter(CnBoard::ID.eq(id))
            .delete_unless_last(guard, "owner_id")
            .await
            .unwrap()
    };

    assert_eq!(last(b1.id, SiblingGuard::Require).await, 1);
    assert!(repo.fetch::<CnBoard>(b1.id).await.unwrap().is_none());
    assert_eq!(count_cards_of(repo, &[b1.id]).await, 0);
    assert!(repo.fetch::<CnItem>(i1).await.unwrap().is_none());
    assert_eq!(of(&log, "cn_boards").len(), 1);
    let cards = of(&log, "cn_cards");
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert_eq!(cards[0].kind, ChangeKind::Purged);
    assert_eq!(cards[0].ids, vec![aid(c1)]);
    assert_eq!(cards[0].parent, Some(aid(b1.id)));
    let items = of(&log, "cn_items");
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].ids, vec![aid(i1)]);
    assert_eq!(log.notices().len(), 3, "{:?}", log.notices());
    log.clear();

    // The last sibling: refused, and its children stay.
    assert_eq!(last(b2.id, SiblingGuard::Require).await, 0);
    assert!(repo.fetch::<CnBoard>(b2.id).await.unwrap().is_some());
    assert_eq!(count_cards_of(repo, &[b2.id]).await, 1);
    assert!(repo.fetch::<CnItem>(i2).await.unwrap().is_some());
    assert!(log.notices().is_empty());

    assert_eq!(last(b2.id, SiblingGuard::Waive).await, 1);
    assert_eq!(count_cards_of(repo, &[b2.id]).await, 0);
    assert!(repo.fetch::<CnItem>(i2).await.unwrap().is_none());
    assert_eq!(log.notices().len(), 3, "{:?}", log.notices());
}

/// Every case on one repo, in a fixed order (the PostgreSQL lane runs this one function).
pub async fn exercise(repo: &Repo) {
    case_autocommit_writes_emit_once(repo).await;
    case_a_notice_carries_no_row_data_or_actor(repo).await;
    case_notices_publish_only_after_commit(repo).await;
    case_rollback_emits_nothing(repo).await;
    case_savepoints_merge_or_drop(repo).await;
    case_a_no_op_write_emits_nothing(repo).await;
    case_typed_actions_name_the_action(repo).await;
    case_actor_paths_emit_once(repo).await;
    case_bulk_writes_name_their_ids(repo).await;
    case_bulk_ids_stop_at_the_cap(repo).await;
    case_parent_bulk_writes(repo).await;
    case_a_moved_row_tells_both_parents(repo).await;
    case_a_flood_collapses_into_one_bulk(repo).await;
    case_manual_notices(repo).await;
    case_an_unparented_child_notice_reaches_parent_views(repo).await;
    case_a_cascade_notifies_every_level(repo).await;
    case_a_rolled_back_cascade_sends_nothing(repo).await;
    case_a_cascade_stops_naming_ids_at_the_cap(repo).await;
    case_a_soft_delete_cascades_nothing(repo).await;
    case_a_detached_child_is_an_update(repo).await;
    case_a_detached_subtree_is_an_update(repo).await;
    case_a_required_has_one_removes_the_parent(repo).await;
    case_a_required_belongs_to_deletes_over_a_nullable_key(repo).await;
    case_a_detached_private_key_is_not_named(repo).await;
    case_an_autocommit_cascade_is_one_batch(repo).await;
    case_a_bulk_destroy_cascades_every_level(repo).await;
    case_a_bulk_destroy_detaches_nullable_children(repo).await;
    case_a_bulk_cascade_keeps_a_relation_filter_true(repo).await;
    case_a_soft_bulk_destroy_cascades_nothing(repo).await;
    case_a_scoped_bulk_destroy_touches_only_its_children(repo).await;
    case_a_bulk_cascade_stops_naming_ids_at_the_cap(repo).await;
    case_delete_unless_last_cascades(repo).await;
}
