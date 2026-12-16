//! The merged view of the update hook holds the key and the managed columns (ADR 0006, P3).
//! Shared by the SQLite test (`hook_merged_managed.rs`) and the PostgreSQL lane
//! (`postgres.rs`), so both backends run the same assertions.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, toasty};

/// A resource with a hook and one column of each managed class.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = observe)]
pub struct HmPost {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    pub memo: Option<String>,
    /// What the hook read, as text (the hook cannot reach a static from a test).
    #[rush(readonly)]
    pub seen: Option<String>,
    #[rush(skip)]
    pub note: Option<String>,
    #[rush(private)]
    pub secret: Option<String>,
    #[rush(created_at)]
    pub created_at: i64,
    #[rush(updated_at)]
    pub updated_at: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// Records what it reads. A title change is refused when the row is older than the
/// year 2001 (every real row is): a rule over `created_at`.
fn observe(cs: Changeset<HmPost>) -> Changeset<HmPost> {
    // An update that sent nothing stays empty: the managed values must not count as changes.
    if cs.changes().is_empty() {
        return cs;
    }
    let seen = format!(
        "id={:?} created={:?} updated={:?} deleted={:?} note={:?} secret={:?} \
         chg_id={:?} chg_created={:?} has_updated={} has_deleted={} has_id={}",
        cs.get(HmPost::ID),
        cs.get(HmPost::CREATED_AT),
        cs.get(HmPost::UPDATED_AT),
        cs.get(HmPost::DELETED_AT),
        cs.get(HmPost::NOTE),
        cs.get(HmPost::SECRET),
        cs.change(HmPost::ID),
        cs.change(HmPost::CREATED_AT),
        cs.has_change(HmPost::UPDATED_AT),
        cs.has_change(HmPost::DELETED_AT),
        cs.has_change(HmPost::ID),
    );
    let cs = cs.put(HmPost::SEEN, seen);
    if cs.has_change(HmPost::TITLE) && cs.get(HmPost::CREATED_AT).is_some_and(|c| c > 978_307_200) {
        cs.add_error(HmPost::TITLE, "is locked once the row exists")
    } else {
        cs
    }
}

#[onrush_orm::actions]
impl HmPost {
    /// Sets the memo.
    #[action]
    fn annotate(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(HmPost::MEMO, "via action".to_string()))
    }
}

/// An `i64` key with a hook: `get` of the key decodes as `i64`.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = observe_int)]
pub struct HmIntPost {
    #[key]
    #[auto]
    pub id: i64,
    pub title: String,
    #[rush(readonly)]
    pub seen: Option<String>,
}

fn observe_int(cs: Changeset<HmIntPost>) -> Changeset<HmIntPost> {
    let seen = format!("id={:?}", cs.get(HmIntPost::ID));
    cs.put(HmIntPost::SEEN, seen)
}

pub const TABLES: [&str; 2] = ["hm_posts", "hm_int_posts"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn expected(row: &HmPost) -> String {
    format!(
        "id=Some({}) created=Some({}) updated=Some({}) deleted=None note={:?} secret=None \
         chg_id=None chg_created=None has_updated=false has_deleted=false has_id=false",
        row.id, row.created_at, row.updated_at, row.note
    )
}

/// Writes the `skip` column outside the changeset (no changeset can set it), so the
/// merged view has a stored value to read.
async fn store_note(repo: &Repo, id: Uuid, note: &str) -> HmPost {
    let mut conn = repo.db().connection().await.unwrap();
    HmPost::filter_by_id(id)
        .update()
        .note(Some(note.to_string()))
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    repo.fetch::<HmPost>(id).await.unwrap().unwrap()
}

async fn seed(repo: &Repo) -> HmPost {
    repo.create::<HmPost>(&params(&[("title", "first")]))
        .await
        .unwrap()
}

/// On create the key and the stamps are unknown before the insert: `get` is `None`.
pub async fn case_create_reads_none(repo: &Repo) {
    let row = seed(repo).await;
    assert_eq!(
        row.seen.as_deref(),
        Some(
            "id=None created=None updated=None deleted=None note=None secret=None \
             chg_id=None chg_created=None has_updated=false has_deleted=false has_id=false"
        )
    );
}

/// On update `get` reads the stored key and managed columns. `change` and `has_change`
/// still see none of them, and the write leaves them alone (`updated_at` is stamped fresh).
pub async fn case_update_reads_stored(repo: &Repo) {
    let seeded = seed(repo).await;
    let before = store_note(repo, seeded.id, "kept").await;
    assert_eq!(before.note.as_deref(), Some("kept"));
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let after = repo
        .update::<HmPost>(before.id, &params(&[("memo", "hi")]))
        .await
        .unwrap();
    assert_eq!(after.seen.as_deref(), Some(expected(&before).as_str()));
    assert_eq!(after.id, before.id);
    assert_eq!(after.created_at, before.created_at);
    assert!(after.updated_at > before.updated_at, "stamped fresh");
    assert_eq!(after.deleted_at, None);
    assert_eq!(
        after.note.as_deref(),
        Some("kept"),
        "the skip column is untouched"
    );
}

/// A rule over `created_at` works, and an unrelated edit passes.
pub async fn case_created_at_rule(repo: &Repo) {
    let row = seed(repo).await;
    let err = repo
        .update::<HmPost>(row.id, &params(&[("title", "renamed")]))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Validation(e) if e.get("title").is_some()),
        "{err:?}"
    );
    let stored = repo.fetch::<HmPost>(row.id).await.unwrap().unwrap();
    assert_eq!(stored.title, "first");
    repo.update::<HmPost>(row.id, &params(&[("memo", "ok")]))
        .await
        .unwrap();
}

/// `update_with` and a typed action run the same hook with the same view.
pub async fn case_update_with_and_action(repo: &Repo) {
    let before = seed(repo).await;
    let via_with = repo
        .update_with::<HmPost>(
            before.id,
            Changeset::new().put(HmPost::MEMO, "w".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(via_with.seen.as_deref(), Some(expected(&before).as_str()));
    let mid = repo.fetch::<HmPost>(before.id).await.unwrap().unwrap();
    let via_action = repo.run(HmPost::ACTION_ANNOTATE, before.id).await.unwrap();
    assert_eq!(via_action.memo.as_deref(), Some("via action"));
    assert_eq!(via_action.seen.as_deref(), Some(expected(&mid).as_str()));
}

/// A transaction update reads the stored row too.
pub async fn case_transaction_update(repo: &Repo) {
    let before = seed(repo).await;
    let id = before.id;
    let after = repo
        .transaction(async |tx| {
            tx.update_with::<HmPost>(id, Changeset::new().put(HmPost::MEMO, "t".to_string()))
                .await
        })
        .await
        .unwrap();
    assert_eq!(after.seen.as_deref(), Some(expected(&before).as_str()));
}

/// The dirty check still holds: an update that changes nothing is a 422.
pub async fn case_no_change_still_invalid(repo: &Repo) {
    let row = seed(repo).await;
    let err = repo
        .update::<HmPost>(row.id, &params(&[]))
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

/// A private column stays `None` in the merged view (a secret never reaches a hook).
pub async fn case_private_stays_none(repo: &Repo) {
    let row = repo
        .create_with::<HmPost>(
            Changeset::new()
                .put(HmPost::TITLE, "p".to_string())
                .put(HmPost::SECRET, Some("s3cret".to_string())),
        )
        .await
        .unwrap();
    let after = repo
        .update::<HmPost>(row.id, &params(&[("memo", "m")]))
        .await
        .unwrap();
    assert!(after.seen.as_deref().unwrap().contains("secret=None"));
}

/// An `i64` key reads as `i64` on update and as `None` on create.
pub async fn case_int_key(repo: &Repo) {
    let row = repo
        .create::<HmIntPost>(&params(&[("title", "a")]))
        .await
        .unwrap();
    assert_eq!(row.seen.as_deref(), Some("id=None"));
    let after = repo
        .update::<HmIntPost>(row.id, &params(&[("title", "b")]))
        .await
        .unwrap();
    assert_eq!(after.seen, Some(format!("id=Some({})", row.id)));
}

pub async fn exercise(repo: &Repo) {
    case_create_reads_none(repo).await;
    case_update_reads_stored(repo).await;
    case_created_at_rule(repo).await;
    case_update_with_and_action(repo).await;
    case_transaction_update(repo).await;
    case_no_change_still_invalid(repo).await;
    case_private_stays_none(repo).await;
    case_int_key(repo).await;
}
