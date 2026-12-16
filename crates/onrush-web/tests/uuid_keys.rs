//! K5: HTML controllers and attachments on a `#[key] #[auto] id: Uuid` resource.
//! `conn.id_for::<R>()` serves the record for any form `Uuid::from_str` accepts and
//! 404s garbage (while `conn.id()` stays `i64`); `attachments::store`/`purge` take the
//! uuid and the storage key holds the hyphenated id.
//!
//! Runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and
//! the crate is built with `--features onrush-orm/postgres` (CI's `postgres` job).

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use onrush_web::attachments;
use onrush_web::axum::body::Bytes;
use onrush_web::storage::MemoryStorage;
use onrush_web::{Storage, UploadedFile};

#[derive(Clone, toasty::Model, Resource)]
#[table = "k5_web_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

/// K6: an actor-aware resource keyed by a `Uuid`, owned by an `i64` user.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k6_web_mine"]
struct Mine {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

/// K6: a uuid-keyed, uuid-owned resource with an attachment.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k6_web_owned"]
struct Owned {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: Uuid,
    #[rush(attachment)]
    cover: Option<String>,
}

struct MineController;

impl Controller for MineController {
    fn base_path() -> &'static str {
        "/mine"
    }
    async fn show(conn: Conn) -> Result<Response> {
        let actor =
            onrush_web::authz::actor_from_session_checked(conn.session(), conn.state()).await;
        let rec = conn
            .repo()
            .as_actor(actor)
            .fetch_or_404::<Mine>(conn.id_for::<Mine>()?)
            .await?;
        Ok(Html(format!("{}|{}", rec.id, rec.title)).into_response())
    }
}

struct DocsController;

impl Controller for DocsController {
    fn base_path() -> &'static str {
        "/docs"
    }
    async fn show(conn: Conn) -> Result<Response> {
        let doc = conn
            .repo()
            .fetch_or_404::<Doc>(conn.id_for::<Doc>()?)
            .await?;
        Ok(Html(format!("{}|{}", doc.id, doc.title)).into_response())
    }
}

/// `conn.id()` is still an `i64`: a uuid segment is a 404 there, never a wrong match.
async fn legacy(conn: Conn) -> Result<Response> {
    let id = conn.id()?;
    Ok(Html(format!("int {id}")).into_response())
}

/// Serializes the tests when they share one PostgreSQL database.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `None` = skip (PostgreSQL requested but the driver is not built in).
async fn repo() -> Option<Repo> {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = match Repo::builder()
        .register::<Doc>()
        .register::<Mine>()
        .register::<Owned>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return None;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    let mut conn = repo.db().connection().await.unwrap();
    for table in ["k5_web_docs", "k6_web_mine", "k6_web_owned"] {
        toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
            .exec(&mut conn)
            .await
            .unwrap();
    }
    drop(conn);
    repo.sync_schema().await.unwrap();
    Some(repo)
}

async fn new_doc(repo: &Repo, title: &str) -> Doc {
    let params = [("title".to_string(), title.to_string())].into();
    repo.create::<Doc>(&params).await.unwrap()
}

fn upload(bytes: &[u8]) -> UploadedFile {
    UploadedFile::from_bytes(
        "cover",
        "c.png",
        Some("image/png".into()),
        Bytes::copy_from_slice(bytes),
    )
}

#[tokio::test]
async fn id_for_serves_the_record_and_404s_garbage() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let doc = new_doc(&repo, "hello").await;
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = Router::new()
        .resources::<DocsController>()
        .route("/legacy/{id}", get(legacy))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);

    let canonical = doc.id.hyphenated().to_string();
    let r = client.get(&format!("/docs/{canonical}")).await;
    r.assert_ok();
    assert_eq!(r.text(), format!("{canonical}|hello"));
    // Any form `Uuid::from_str` accepts reaches the same record.
    for form in [canonical.to_uppercase(), doc.id.simple().to_string()] {
        let r = client.get(&format!("/docs/{form}")).await;
        r.assert_ok();
        assert_eq!(r.text(), format!("{canonical}|hello"), "{form}");
    }
    // Garbage, an integer and an absent uuid are all plain 404s.
    for bad in [
        "banana",
        "42".to_string().as_str(),
        &Uuid::nil().to_string(),
    ] {
        client.get(&format!("/docs/{bad}")).await.assert_status(404);
    }
    // `conn.id()` stays i64: an integer works, a uuid is a 404.
    client.get("/legacy/7").await.assert_ok();
    client
        .get(&format!("/legacy/{canonical}"))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn attachments_store_and_purge_by_uuid() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let doc = new_doc(&repo, "cover me").await;
    let storage = MemoryStorage::new();

    let key = attachments::store::<Doc>(&repo, &storage, doc.id, "cover", &upload(b"one"))
        .await
        .unwrap();
    // The storage key holds the hyphenated id.
    assert!(
        key.starts_with(&format!("Doc/{}/cover/", doc.id.hyphenated())),
        "key = {key}"
    );
    assert_eq!(
        storage.load(&key).await.unwrap().as_deref(),
        Some(&b"one"[..])
    );
    let fetched = repo.fetch::<Doc>(doc.id).await.unwrap().unwrap();
    assert_eq!(fetched.attachment_key("cover"), Some(key.as_str()));

    // Replace purges the old blob.
    let key2 = attachments::store::<Doc>(&repo, &storage, doc.id, "cover", &upload(b"two"))
        .await
        .unwrap();
    assert!(storage.load(&key).await.unwrap().is_none());

    // An absent uuid is a not-found and writes no blob.
    let err = attachments::store::<Doc>(&repo, &storage, Uuid::nil(), "cover", &upload(b"x"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);

    let removed = attachments::purge::<Doc>(&repo, &storage, doc.id)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(storage.load(&key2).await.unwrap().is_none());
}

/// K5 verifier probe: an HTML `id_for` + `as_actor` controller on a uuid-keyed, actor-aware
/// resource serves the owner and 404s another user, in every uuid form.
#[tokio::test]
async fn id_for_with_as_actor_404s_a_foreign_uuid_record() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let params = [("title".to_string(), "secret".to_string())].into();
    let rec = repo
        .as_actor(Actor::user(1_i64))
        .create::<Mine>(&params)
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = Router::new()
        .resources::<MineController>()
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);

    let canonical = rec.id.hyphenated().to_string();
    for form in [
        canonical.clone(),
        canonical.to_uppercase(),
        rec.id.simple().to_string(),
    ] {
        client.log_in(1);
        let r = client.get(&format!("/mine/{form}")).await;
        r.assert_ok();
        assert_eq!(r.text(), format!("{canonical}|secret"), "{form}");
        client.log_in(2);
        let r = client.get(&format!("/mine/{form}")).await;
        r.assert_status(404);
        assert!(!r.text().contains("secret"), "{form}");
    }
}

/// K6: attachments on a uuid-owned resource: the owner stores and purges, anyone else
/// (another uuid, an integer actor) gets a 404 and writes no blob.
#[tokio::test]
async fn attachments_with_a_uuid_owner() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let (alice, bob) = (Uuid::now_v7(), Uuid::now_v7());
    let params = [("title".to_string(), "mine".to_string())].into();
    let rec = repo
        .as_actor(Actor::user(alice))
        .create::<Owned>(&params)
        .await
        .unwrap();
    assert_eq!(rec.owner_id, alice);
    let storage = MemoryStorage::new();

    for stranger in [Actor::user(bob), Actor::user(5_i64), Actor::Anonymous] {
        let err = attachments::store_as_actor::<Owned>(
            &repo,
            &storage,
            stranger,
            rec.id,
            "cover",
            &upload(b"nope"),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status_code(), 404, "{stranger:?}: {err}");
    }
    assert!(
        repo.fetch::<Owned>(rec.id)
            .await
            .unwrap()
            .unwrap()
            .cover
            .is_none(),
        "a refused store wrote nothing"
    );

    let key = attachments::store_as_actor::<Owned>(
        &repo,
        &storage,
        Actor::user(alice),
        rec.id,
        "cover",
        &upload(b"mine"),
    )
    .await
    .unwrap();
    assert_eq!(
        storage.load(&key).await.unwrap().as_deref(),
        Some(&b"mine"[..])
    );
    let stored = repo.fetch::<Owned>(rec.id).await.unwrap().unwrap();
    assert_eq!(stored.attachment_key("cover"), Some(key.as_str()));

    // Another user, and a user id of the wrong kind, get what a missing row gets: `Ok(0)`
    // (as `ActorRepo::destroy` answers `Ok(false)` for both), and nothing is removed.
    for stranger in [Actor::user(bob), Actor::user(5_i64)] {
        let foreign = attachments::purge_as_actor::<Owned>(&repo, &storage, stranger, rec.id)
            .await
            .unwrap();
        assert_eq!(foreign, 0, "{stranger:?}");
        let missing =
            attachments::purge_as_actor::<Owned>(&repo, &storage, stranger, Uuid::new_v4())
                .await
                .unwrap();
        assert_eq!(missing, 0, "{stranger:?}");
    }
    assert!(storage.load(&key).await.unwrap().is_some(), "still there");
    let removed = attachments::purge_as_actor::<Owned>(&repo, &storage, Actor::user(alice), rec.id)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(storage.load(&key).await.unwrap().is_none());
}
