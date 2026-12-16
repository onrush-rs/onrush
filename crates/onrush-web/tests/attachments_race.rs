//! `attachments::store_as_actor` on a resource with an `Access` update policy decides the rule
//! **on the row locked inside the write's own transaction**, not on the pre-check's view.
//!
//! The pre-check passes (the doc is titled "open"), then, while the upload streams to storage,
//! a concurrent transaction retitles the doc "shut" and holds its row lock until after the
//! store has asked for the same lock. The store must then see "shut" and answer `403`, with no
//! blob left behind and the column untouched. Without the row lock, PostgreSQL's read committed
//! snapshot still shows "open" to the check, the `UPDATE` waits for the other transaction and
//! then writes: a store that succeeds against a row its policy refuses.
//!
//! Runs on a SQLite file (where `BEGIN IMMEDIATE` is the serialization), and against
//! PostgreSQL when `TEST_DATABASE_URL` is set and the crate is built with
//! `--features onrush-orm/postgres` (CI's `postgres` job).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use onrush_orm::{Actor, Changeset, Repo, Resource};
use onrush_web::attachments;
use onrush_web::axum::body::Bytes;
use onrush_web::storage::MemoryStorage;
use onrush_web::{Result, Storage, UploadedFile, async_trait};
use tokio::sync::{Notify, oneshot};

#[derive(Clone, toasty::Model, Resource)]
#[table = "race_access_docs"]
struct RaceDoc {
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
impl RaceDoc {
    #[policy(read)]
    fn readable(actor: &onrush_orm::Actor) -> onrush_orm::Filter<RaceDoc> {
        onrush_orm::Filter::owned_by(actor)
    }

    /// A per-record rule: only a doc titled "open" may be edited.
    #[policy(update)]
    fn editable(_actor: &onrush_orm::Actor, doc: &RaceDoc) -> onrush_orm::Access {
        if doc.title == "open" {
            onrush_orm::Access::allow()
        } else {
            onrush_orm::Access::deny()
        }
    }
}

/// `MemoryStorage` that pauses inside `store`: it reports that the pre-check is behind it, and
/// waits for the test to say the concurrent writer holds the row.
struct GatedStorage {
    inner: MemoryStorage,
    reached: Mutex<Option<oneshot::Sender<()>>>,
    go: Notify,
}

#[async_trait]
impl Storage for GatedStorage {
    async fn store(&self, key: &str, bytes: Bytes, content_type: Option<String>) -> Result<String> {
        let reached = self.reached.lock().unwrap().take();
        if let Some(tx) = reached {
            let _ = tx.send(());
            self.go.notified().await;
        }
        self.inner.store(key, bytes, content_type).await
    }
    async fn load(&self, key: &str) -> Result<Option<Bytes>> {
        self.inner.load(key).await
    }
    async fn delete(&self, key: &str) -> Result<bool> {
        self.inner.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool> {
        self.inner.exists(key).await
    }
}

async fn race(repo: Repo) {
    repo.sync_schema().await.unwrap();
    let doc = repo
        .create_with::<RaceDoc>(
            Changeset::new()
                .put(RaceDoc::OWNER_ID, 1_i64)
                .put(RaceDoc::TITLE, "open".to_string()),
        )
        .await
        .unwrap();
    let (reached_tx, reached_rx) = oneshot::channel();
    let storage = Arc::new(GatedStorage {
        inner: MemoryStorage::new(),
        reached: Mutex::new(Some(reached_tx)),
        go: Notify::new(),
    });

    let store = {
        let (repo, storage) = (repo.clone(), storage.clone());
        tokio::spawn(async move {
            let file = UploadedFile::from_bytes(
                "cover",
                "a.png",
                Some("image/png".into()),
                Bytes::from_static(b"bytes"),
            );
            attachments::store_as_actor::<RaceDoc>(
                &repo,
                &*storage,
                Actor::user(1),
                doc.id,
                "cover",
                &file,
            )
            .await
        })
    };

    // The pre-check passed (it runs before the bytes are streamed).
    reached_rx.await.unwrap();
    let (locked_tx, locked_rx) = oneshot::channel();
    let closer = {
        let repo = repo.clone();
        let storage = storage.clone();
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                tx.update_with::<RaceDoc>(
                    doc.id,
                    Changeset::new().put(RaceDoc::TITLE, "shut".to_string()),
                )
                .await?;
                // The row is now locked by this transaction: let the store go, and keep the
                // lock long enough for the store to reach its own lock-and-check.
                let _ = locked_tx.send(());
                storage.go.notify_one();
                tokio::time::sleep(Duration::from_millis(400)).await;
                Ok(())
            })
            .await
            .unwrap()
        })
    };
    locked_rx.await.unwrap();
    let outcome = store.await.unwrap();
    closer.await.unwrap();

    let row = repo.fetch::<RaceDoc>(doc.id).await.unwrap().unwrap();
    assert_eq!(row.title, "shut");
    let err = outcome.expect_err("a store against a row the policy refuses must fail");
    assert_eq!(err.status_code(), 403, "{err}");
    assert!(
        row.cover.is_none(),
        "the column was written: {:?}",
        row.cover
    );
    assert!(
        storage.inner.is_empty(),
        "the streamed blob was not cleaned up"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_never_lands_on_a_row_the_policy_refuses_once_locked() {
    let (url, dir) = match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => (url, None),
        Err(_) => {
            let dir = onrush_test::unique_temp_dir("attachments-race");
            std::fs::create_dir_all(&dir).unwrap();
            (
                format!("sqlite:{}", dir.join("race.sqlite").display()),
                Some(dir),
            )
        }
    };
    let repo = match Repo::builder().register::<RaceDoc>().connect(&url).await {
        Ok(repo) => repo,
        Err(e) => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return;
        }
    };
    race(repo).await;
    if let Some(dir) = dir {
        let _ = std::fs::remove_dir_all(dir);
    }
}
