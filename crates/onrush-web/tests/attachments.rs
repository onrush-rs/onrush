//! Attachment lifecycle helpers (M-49, Task C2): `store` streams an upload into
//! `Storage`, points the record's `#[rush(attachment)]` column at the new key,
//! and purges the previous blob on replace; `url`/`presigned` resolve a stored
//! key; `purge` removes every attachment blob for a record.

use std::collections::BTreeMap;

use onrush_orm::{Repo, Resource};
use onrush_web::attachments;
use onrush_web::axum::body::Bytes;
use onrush_web::storage::MemoryStorage;
use onrush_web::{Storage, UploadedFile};

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

fn upload(filename: &str, bytes: &[u8]) -> UploadedFile {
    UploadedFile::from_bytes(
        "cover",
        filename,
        Some("image/png".into()),
        Bytes::copy_from_slice(bytes),
    )
}

async fn repo_with_doc() -> (Repo, onrush_orm::uuid::Uuid) {
    let repo = Repo::builder()
        .register::<Doc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let params: BTreeMap<String, String> = [("title".to_string(), "hello".to_string())].into();
    let doc = repo.create::<Doc>(&params).await.unwrap();
    (repo, doc.id)
}

#[tokio::test]
async fn store_sets_key_and_persists_blob() {
    let (repo, id) = repo_with_doc().await;
    let storage = MemoryStorage::new();
    let key = attachments::store::<Doc>(&repo, &storage, id, "cover", &upload("c.png", b"img"))
        .await
        .unwrap();
    // Key convention "{ResourceName}/{id}/{field}/{rand}.bin"; ResourceSchema::name
    // is the struct name verbatim ("Doc").
    assert!(key.starts_with(&format!("Doc/{id}/cover/")), "key = {key}");
    assert!(key.ends_with(".bin"));
    assert_eq!(
        storage.load(&key).await.unwrap().as_deref(),
        Some(&b"img"[..])
    );
    let doc = repo.fetch::<Doc>(id).await.unwrap().unwrap();
    assert_eq!(doc.attachment_key("cover"), Some(key.as_str()));
}

#[tokio::test]
async fn store_replaces_and_purges_old_blob() {
    let (repo, id) = repo_with_doc().await;
    let storage = MemoryStorage::new();
    let k1 = attachments::store::<Doc>(&repo, &storage, id, "cover", &upload("a.png", b"one"))
        .await
        .unwrap();
    let k2 = attachments::store::<Doc>(&repo, &storage, id, "cover", &upload("b.png", b"two"))
        .await
        .unwrap();
    assert_ne!(k1, k2);
    assert!(
        storage.load(&k1).await.unwrap().is_none(),
        "old blob purged"
    );
    assert_eq!(
        storage.load(&k2).await.unwrap().as_deref(),
        Some(&b"two"[..])
    );
    assert_eq!(
        repo.fetch::<Doc>(id)
            .await
            .unwrap()
            .unwrap()
            .attachment_key("cover"),
        Some(k2.as_str())
    );
}

#[tokio::test]
async fn purge_removes_all_attachment_blobs() {
    let (repo, id) = repo_with_doc().await;
    let storage = MemoryStorage::new();
    let key = attachments::store::<Doc>(&repo, &storage, id, "cover", &upload("c.png", b"img"))
        .await
        .unwrap();
    let n = attachments::purge::<Doc>(&repo, &storage, id)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(storage.load(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn store_fails_for_nonexistent_id() {
    // A repo with the schema synced but the target id absent (nothing created).
    let repo = Repo::builder()
        .register::<Doc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let storage = MemoryStorage::new();

    // (a) storing against a missing row is a loud not-found, not a false success.
    let err = attachments::store::<Doc>(
        &repo,
        &storage,
        onrush_orm::uuid::Uuid::from_u128(999_999),
        "cover",
        &upload("c.png", b"img"),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status_code(), 404, "expected not-found, got: {err}");

    // (b) and it leaves NO orphaned blob behind — the failure happened before any write.
    assert!(
        storage.is_empty(),
        "store must not leave an orphaned blob for a missing record"
    );
}

#[tokio::test]
async fn url_is_none_without_a_url_backend_or_key() {
    let (repo, id) = repo_with_doc().await;
    let storage = MemoryStorage::new(); // MemoryStorage has no public url()
    attachments::store::<Doc>(&repo, &storage, id, "cover", &upload("c.png", b"img"))
        .await
        .unwrap();
    let doc = repo.fetch::<Doc>(id).await.unwrap().unwrap();
    assert_eq!(attachments::url::<Doc>(&storage, &doc, "cover"), None); // set key, no url backend
    let (repo2, id2) = repo_with_doc().await;
    let doc2 = repo2.fetch::<Doc>(id2).await.unwrap().unwrap();
    assert_eq!(attachments::url::<Doc>(&storage, &doc2, "cover"), None); // unset key
}

#[derive(Clone, toasty::Model, Resource)]
struct OwnedDoc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(actor)]
    owner_id: i64,
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

#[tokio::test]
async fn attachment_mutations_authorize_owner_and_never_serve_uploaded_html() {
    use onrush_orm::Actor;
    let repo = Repo::builder()
        .register::<OwnedDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let params: BTreeMap<String, String> = [("title".into(), "private".into())].into();
    let doc = repo
        .as_actor(Actor::user(1))
        .create::<OwnedDoc>(&params)
        .await
        .unwrap();
    let storage = MemoryStorage::new();
    let file = upload("attack.html", b"<script>alert(1)</script>");
    assert!(
        attachments::store::<OwnedDoc>(&repo, &storage, doc.id, "cover", &file)
            .await
            .is_err()
    );
    let error = attachments::store_as_actor::<OwnedDoc>(
        &repo,
        &storage,
        Actor::user(2),
        doc.id,
        "cover",
        &file,
    )
    .await
    .unwrap_err();
    assert_eq!(error.status_code(), 404);
    // A missing row gives the very same error (the message is public: it reaches the client
    // as the error page's detail or the JSON `error`), so it cannot tell which ids exist.
    let missing = attachments::store_as_actor::<OwnedDoc>(
        &repo,
        &storage,
        Actor::user(2),
        onrush_orm::uuid::Uuid::new_v4(),
        "cover",
        &file,
    )
    .await
    .unwrap_err();
    assert_eq!(missing.status_code(), 404);
    assert_eq!(
        error.to_string(),
        missing.to_string(),
        "a foreign row and a missing one must be indistinguishable"
    );
    assert!(storage.is_empty(), "no blob for a refused store");
    let key = attachments::store_as_actor::<OwnedDoc>(
        &repo,
        &storage,
        Actor::user(1),
        doc.id,
        "cover",
        &file,
    )
    .await
    .unwrap();
    assert!(key.ends_with(".bin"));
    assert!(!key.contains("attack.html"));
    assert!(
        attachments::purge::<OwnedDoc>(&repo, &storage, doc.id)
            .await
            .is_err()
    );
    // A foreign row and a missing one answer alike (`Ok(0)`, as `ActorRepo::destroy` answers
    // `Ok(false)` for both), so the call cannot be used to probe which ids exist; and nothing
    // is removed.
    let foreign =
        attachments::purge_as_actor::<OwnedDoc>(&repo, &storage, Actor::user(2), doc.id).await;
    let missing = attachments::purge_as_actor::<OwnedDoc>(
        &repo,
        &storage,
        Actor::user(2),
        onrush_orm::uuid::Uuid::new_v4(),
    )
    .await;
    assert_eq!(foreign.unwrap(), 0);
    assert_eq!(missing.unwrap(), 0);
    assert!(storage.load(&key).await.unwrap().is_some());
    assert_eq!(
        attachments::purge_as_actor::<OwnedDoc>(&repo, &storage, Actor::user(1), doc.id)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn foreign_and_anonymous_actors_get_a_404_and_write_nothing() {
    use onrush_orm::Actor;
    let repo = Repo::builder()
        .register::<OwnedDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let params: BTreeMap<String, String> = [("title".into(), "private".into())].into();
    let doc = repo
        .as_actor(Actor::user(1))
        .create::<OwnedDoc>(&params)
        .await
        .unwrap();
    let storage = MemoryStorage::new();
    let file = upload("a.png", b"bytes");
    for actor in [Actor::user(2), Actor::Anonymous] {
        let error =
            attachments::store_as_actor::<OwnedDoc>(&repo, &storage, actor, doc.id, "cover", &file)
                .await
                .unwrap_err();
        assert_eq!(error.status_code(), 404, "{actor:?}");
    }
    // Nothing was written to the row.
    assert!(
        repo.fetch::<OwnedDoc>(doc.id)
            .await
            .unwrap()
            .unwrap()
            .cover
            .is_none()
    );
}

/// Storage whose first `store` first hands the record to another owner — standing in for a
/// concurrent ownership change between `store_as_actor`'s `authorize` check and its write.
struct HandOverStorage {
    inner: MemoryStorage,
    repo: Repo,
    doc_id: onrush_orm::uuid::Uuid,
}

#[async_trait::async_trait]
impl Storage for HandOverStorage {
    async fn store(
        &self,
        key: &str,
        bytes: Bytes,
        content_type: Option<String>,
    ) -> onrush_orm::Result<String> {
        self.repo
            .query::<OwnedDoc>()
            .filter(OwnedDoc::ID.eq(self.doc_id))
            .update_all(onrush_orm::Changeset::new().put(OwnedDoc::OWNER_ID, 3i64))
            .await?;
        self.inner.store(key, bytes, content_type).await
    }
    async fn load(&self, key: &str) -> onrush_orm::Result<Option<Bytes>> {
        self.inner.load(key).await
    }
    async fn delete(&self, key: &str) -> onrush_orm::Result<bool> {
        self.inner.delete(key).await
    }
    async fn exists(&self, key: &str) -> onrush_orm::Result<bool> {
        self.inner.exists(key).await
    }
}

#[tokio::test]
async fn the_seeded_write_refuses_a_row_authorize_already_passed() {
    // `authorize(Update)` passes for user 1 (they own the row at fetch time), then the row
    // changes owner before the column write. The write is owner-scoped by the same seeded
    // query as every actor read, so it matches nothing: a 404, the blob is cleaned up and
    // the new owner's row is untouched.
    use onrush_orm::Actor;
    let repo = Repo::builder()
        .register::<OwnedDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let params: BTreeMap<String, String> = [("title".into(), "private".into())].into();
    let doc = repo
        .as_actor(Actor::user(1))
        .create::<OwnedDoc>(&params)
        .await
        .unwrap();
    let storage = HandOverStorage {
        inner: MemoryStorage::new(),
        repo: repo.clone(),
        doc_id: doc.id,
    };
    let error = attachments::store_as_actor::<OwnedDoc>(
        &repo,
        &storage,
        Actor::user(1),
        doc.id,
        "cover",
        &upload("a.png", b"bytes"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status_code(), 404, "{error}");
    assert!(storage.inner.is_empty(), "orphaned blob must be cleaned up");
    let row = repo.fetch::<OwnedDoc>(doc.id).await.unwrap().unwrap();
    assert_eq!(row.owner_id, 3);
    assert!(row.cover.is_none(), "the foreign-by-now row is not written");
}

fn hooked_doc_rules(cs: onrush_orm::Changeset<HookedDoc>) -> onrush_orm::Changeset<HookedDoc> {
    cs.validate_with(HookedDoc::TITLE, "must not be empty", |v| v.is_some())
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hooked_doc_rules)]
struct HookedDoc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

/// The attachment write is a server-side bulk write on the app's own model: a resource
/// with a `#[rush(validate = …)]` hook (which `update_all` refuses) still takes uploads.
#[tokio::test]
async fn store_works_on_a_resource_with_a_validation_hook() {
    let repo = Repo::builder()
        .register::<HookedDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let params: BTreeMap<String, String> = [("title".to_string(), "hello".to_string())].into();
    let doc = repo.create::<HookedDoc>(&params).await.unwrap();
    let storage = MemoryStorage::new();
    let key =
        attachments::store::<HookedDoc>(&repo, &storage, doc.id, "cover", &upload("c.png", b"img"))
            .await
            .expect("an upload to a hooked resource must not be refused");
    let doc = repo.fetch::<HookedDoc>(doc.id).await.unwrap().unwrap();
    assert_eq!(doc.attachment_key("cover"), Some(key.as_str()));
}

// --- declared policies: attachments decide by the same `#[policy]` as every other write ------

#[derive(Clone, toasty::Model, Resource)]
#[table = "policy_docs"]
struct PolicyDoc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(actor)]
    owner_id: i64,
    title: String,
    locked: bool,
    archived: bool,
    #[rush(attachment)]
    cover: Option<String>,
}

#[onrush_orm::actions]
impl PolicyDoc {
    /// Archived docs are hidden from everyone, their owner included.
    #[policy(read)]
    fn readable(actor: &onrush_orm::Actor) -> onrush_orm::Filter<PolicyDoc> {
        onrush_orm::Filter::owned_by(actor).and(PolicyDoc::ARCHIVED.eq(false))
    }

    /// A locked doc cannot be edited or destroyed, not even by its owner.
    #[policy(update)]
    fn editable(actor: &onrush_orm::Actor) -> onrush_orm::Filter<PolicyDoc> {
        onrush_orm::Filter::owned_by(actor).and(PolicyDoc::LOCKED.eq(false))
    }

    #[policy(destroy)]
    fn removable(actor: &onrush_orm::Actor) -> onrush_orm::Filter<PolicyDoc> {
        onrush_orm::Filter::owned_by(actor).and(PolicyDoc::LOCKED.eq(false))
    }
}

#[tokio::test]
async fn attachment_purge_and_store_follow_the_declared_policies() {
    use onrush_orm::{Actor, Changeset};
    let repo = Repo::builder()
        .register::<PolicyDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let storage = MemoryStorage::new();
    let mk = |locked: bool, archived: bool| {
        Changeset::new()
            .put(PolicyDoc::OWNER_ID, 1_i64)
            .put(PolicyDoc::TITLE, "t")
            .put(PolicyDoc::LOCKED, locked)
            .put(PolicyDoc::ARCHIVED, archived)
    };
    let open = repo
        .create_with::<PolicyDoc>(mk(false, false))
        .await
        .unwrap();
    let locked = repo
        .create_with::<PolicyDoc>(mk(true, false))
        .await
        .unwrap();
    let archived = repo
        .create_with::<PolicyDoc>(mk(false, true))
        .await
        .unwrap();
    let owner = Actor::user(1);
    let file = upload("a.png", b"bytes");

    // Seed a blob on each row through the trusted path.
    let mut keys = Vec::new();
    for id in [open.id, locked.id, archived.id] {
        let key = format!("PolicyDoc/{id}/cover/seed.bin");
        storage
            .store(&key, Bytes::from_static(b"seed"), None)
            .await
            .unwrap();
        repo.update_with::<PolicyDoc>(id, Changeset::new().put(PolicyDoc::COVER, key.clone()))
            .await
            .unwrap();
        keys.push(key);
    }

    // purge: the destroy policy refuses a locked doc (403, readable), the read policy hides an
    // archived one (404); neither blob may be removed.
    let e = attachments::purge_as_actor::<PolicyDoc>(&repo, &storage, owner, locked.id)
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 403, "locked: {e}");
    assert!(storage.load(&keys[1]).await.unwrap().is_some());
    let e = attachments::purge_as_actor::<PolicyDoc>(&repo, &storage, owner, archived.id)
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 404, "archived: {e}");
    assert!(storage.load(&keys[2]).await.unwrap().is_some());

    // store: same rules (update policy), and nothing is written.
    let e =
        attachments::store_as_actor::<PolicyDoc>(&repo, &storage, owner, locked.id, "cover", &file)
            .await
            .unwrap_err();
    assert_eq!(e.status_code(), 403, "locked store: {e}");
    let e = attachments::store_as_actor::<PolicyDoc>(
        &repo,
        &storage,
        owner,
        archived.id,
        "cover",
        &file,
    )
    .await
    .unwrap_err();
    assert_eq!(e.status_code(), 404, "archived store: {e}");
    let e = attachments::store_as_actor::<PolicyDoc>(
        &repo,
        &storage,
        Actor::user(2),
        open.id,
        "cover",
        &file,
    )
    .await
    .unwrap_err();
    assert_eq!(e.status_code(), 404, "foreign store: {e}");

    // the open doc: both work for its owner.
    attachments::store_as_actor::<PolicyDoc>(&repo, &storage, owner, open.id, "cover", &file)
        .await
        .unwrap();
    assert_eq!(
        attachments::purge_as_actor::<PolicyDoc>(&repo, &storage, owner, open.id)
            .await
            .unwrap(),
        1
    );
}

// --- an `Access` update policy: decided per record, on the locked row ------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "access_docs"]
struct AccessDoc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(actor)]
    owner_id: i64,
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

#[onrush_orm::actions]
impl AccessDoc {
    #[policy(read)]
    fn readable(actor: &onrush_orm::Actor) -> onrush_orm::Filter<AccessDoc> {
        onrush_orm::Filter::owned_by(actor)
    }

    /// A per-record rule SQL cannot say: only a doc titled "open" may be edited.
    #[policy(update)]
    fn editable(_actor: &onrush_orm::Actor, doc: &AccessDoc) -> onrush_orm::Access {
        if doc.title == "open" {
            onrush_orm::Access::allow()
        } else {
            onrush_orm::Access::deny()
        }
    }
}

#[tokio::test]
async fn store_works_under_an_access_update_policy() {
    use onrush_orm::{Actor, Changeset};
    let repo = Repo::builder()
        .register::<AccessDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let storage = MemoryStorage::new();
    let mk = |title: &str| {
        Changeset::new()
            .put(AccessDoc::OWNER_ID, 1_i64)
            .put(AccessDoc::TITLE, title.to_string())
    };
    let open = repo.create_with::<AccessDoc>(mk("open")).await.unwrap();
    let shut = repo.create_with::<AccessDoc>(mk("shut")).await.unwrap();
    let owner = Actor::user(1);
    let file = upload("a.png", b"bytes");

    // Allowed: stored, the column points at the new blob, and a second store replaces it.
    let first =
        attachments::store_as_actor::<AccessDoc>(&repo, &storage, owner, open.id, "cover", &file)
            .await
            .unwrap();
    let row = repo.fetch::<AccessDoc>(open.id).await.unwrap().unwrap();
    assert_eq!(row.cover.as_deref(), Some(first.as_str()));
    let second =
        attachments::store_as_actor::<AccessDoc>(&repo, &storage, owner, open.id, "cover", &file)
            .await
            .unwrap();
    assert_ne!(first, second);
    assert!(
        storage.load(&first).await.unwrap().is_none(),
        "replaced blob purged"
    );
    assert!(storage.load(&second).await.unwrap().is_some());

    // Refused (readable, the rule says no): 403, nothing written, no blob left behind.
    let e =
        attachments::store_as_actor::<AccessDoc>(&repo, &storage, owner, shut.id, "cover", &file)
            .await
            .unwrap_err();
    assert_eq!(e.status_code(), 403, "{e}");
    let row = repo.fetch::<AccessDoc>(shut.id).await.unwrap().unwrap();
    assert!(row.cover.is_none());

    // Hidden by the read policy: 404.
    let e = attachments::store_as_actor::<AccessDoc>(
        &repo,
        &storage,
        Actor::user(2),
        open.id,
        "cover",
        &file,
    )
    .await
    .unwrap_err();
    assert_eq!(e.status_code(), 404, "{e}");
}

/// `set_column_authorized` (doc-hidden, public because `onrush-web` calls it across the crate
/// boundary) writes attachment columns only: not a plain column, and never the owner column,
/// which `update_with` and `update_all` refuse to reassign.
#[tokio::test]
async fn set_column_authorized_writes_attachment_columns_only() {
    use onrush_orm::{Actor, Changeset};
    let repo = Repo::builder()
        .register::<AccessDoc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let doc = repo
        .create_with::<AccessDoc>(
            Changeset::new()
                .put(AccessDoc::OWNER_ID, 1_i64)
                .put(AccessDoc::TITLE, "open".to_string()),
        )
        .await
        .unwrap();
    let owner = repo.as_actor(Actor::user(1));
    for (field, value) in [("title", "rewritten"), ("owner_id", "2"), ("nope", "x")] {
        let e = owner
            .set_column_authorized::<AccessDoc>(doc.id, field, value.to_string())
            .await
            .err()
            .unwrap_or_else(|| panic!("`{field}` is not an attachment column, yet it was written"));
        assert_eq!(e.status_code(), 500, "{field}: {e}");
    }
    let row = repo.fetch::<AccessDoc>(doc.id).await.unwrap().unwrap();
    assert_eq!((row.title.as_str(), row.owner_id), ("open", 1));
    // The attachment column itself is still written.
    owner
        .set_column_authorized::<AccessDoc>(doc.id, "cover", "k".to_string())
        .await
        .unwrap();
    let row = repo.fetch::<AccessDoc>(doc.id).await.unwrap().unwrap();
    assert_eq!(row.cover.as_deref(), Some("k"));
}
