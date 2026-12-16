//! `test_config` and `TestDatabase`: a database for each test.
//!
//! The PostgreSQL tests run when `TEST_DATABASE_URL` is a `postgres://` URL (build with
//! `--features postgres`). Without it they return at once, and the SQLite test still runs.

use onrush_orm::Repo;
use onrush_orm::prelude::*;
use onrush_test::{TestDatabase, test_config};

fn postgres_url() -> Option<String> {
    let raw = std::env::var("TEST_DATABASE_URL").ok()?;
    let raw = raw.trim().to_string();
    (raw.starts_with("postgres://") || raw.starts_with("postgresql://")).then_some(raw)
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "db_helper_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
}

async fn database_exists(admin: &Repo, name: &str) -> bool {
    let mut conn = admin.db().connection().await.unwrap();
    let rows = toasty::sql::query(format!(
        "SELECT datname::text FROM pg_database WHERE datname = '{name}'"
    ))
    .column_types([toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .unwrap();
    !rows.is_empty()
}

#[tokio::test]
async fn without_a_postgres_url_a_test_gets_its_own_memory_database() {
    if postgres_url().is_some() {
        return;
    }
    let (a, b) = (test_config().await, test_config().await);
    assert!(a.database_url.starts_with("sqlite:"));
    assert_eq!(a.database_url, b.database_url);
    // Each connection to `sqlite::memory:` is private, so tests never share rows.
    let one = Repo::builder()
        .register::<Note>()
        .connect(&a.database_url)
        .await
        .unwrap();
    let two = Repo::builder()
        .register::<Note>()
        .connect(&b.database_url)
        .await
        .unwrap();
    one.sync_schema().await.unwrap();
    two.sync_schema().await.unwrap();
    one.create_with(Changeset::<Note>::new().put(Note::BODY, "mine"))
        .await
        .unwrap();
    assert_eq!(two.count::<Note>().await.unwrap(), 0);
}

#[tokio::test]
async fn the_guard_creates_a_database_and_drops_it() {
    let Some(base) = postgres_url() else { return };
    let admin = Repo::builder().connect(&base).await.unwrap();

    let db = TestDatabase::create(&base).await;
    let name = db.name().to_string();
    assert!(name.starts_with("onrush_test_"));
    assert!(database_exists(&admin, &name).await, "{name} should exist");

    // A pool open on the database does not block the drop (`WITH (FORCE)`).
    let repo = Repo::builder()
        .register::<Note>()
        .connect(db.url())
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.create_with(Changeset::<Note>::new().put(Note::BODY, "hi"))
        .await
        .unwrap();

    drop(db);
    assert!(
        !database_exists(&admin, &name).await,
        "{name} should be gone"
    );
}

#[tokio::test]
async fn databases_of_two_tests_are_separate() {
    let Some(base) = postgres_url() else { return };
    let (one, two) = (
        TestDatabase::create(&base).await,
        TestDatabase::create(&base).await,
    );
    assert_ne!(one.url(), two.url());
    let a = Repo::builder()
        .register::<Note>()
        .connect(one.url())
        .await
        .unwrap();
    let b = Repo::builder()
        .register::<Note>()
        .connect(two.url())
        .await
        .unwrap();
    a.sync_schema().await.unwrap();
    b.sync_schema().await.unwrap();
    a.create_with(Changeset::<Note>::new().put(Note::BODY, "only in one"))
        .await
        .unwrap();
    assert_eq!(b.count::<Note>().await.unwrap(), 0);
}

#[tokio::test]
async fn test_config_ties_the_database_to_the_app() {
    let Some(base) = postgres_url() else { return };
    let admin = Repo::builder().connect(&base).await.unwrap();

    let config = test_config().await;
    let name = config
        .database_url
        .rsplit('/')
        .next()
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .to_string();
    assert!(name.starts_with("onrush_test_"), "{}", config.database_url);
    assert!(database_exists(&admin, &name).await);

    // The app (here: the managed value of the config, as `startup()` builds it) owns the
    // database. Dropping the config drops it.
    drop(config);
    assert!(
        !database_exists(&admin, &name).await,
        "{name} should be gone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_test_drops_its_database_on_a_multi_thread_runtime() {
    let Some(base) = postgres_url() else { return };
    let admin = Repo::builder().connect(&base).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    // The task panics while it holds the guard: the unwind drops it, inside the runtime.
    let task = tokio::spawn(async move {
        let db = TestDatabase::create(&base).await;
        tx.send(db.name().to_string()).unwrap();
        panic!("the test fails");
    });
    let name = rx.await.unwrap();
    assert!(task.await.unwrap_err().is_panic());
    assert!(
        !database_exists(&admin, &name).await,
        "{name} should be gone"
    );
}

#[tokio::test]
async fn the_debug_output_of_the_guard_hides_the_password() {
    let Some(base) = postgres_url() else { return };
    let db = TestDatabase::create(&base).await;
    let shown = format!("{db:?}");
    assert!(shown.contains(db.name()), "{shown}");
    assert!(!shown.contains("postgres://"), "{shown}");
}

#[tokio::test]
async fn the_booted_app_keeps_the_database_until_it_drops() {
    let Some(base) = postgres_url() else { return };
    let admin = Repo::builder().connect(&base).await.unwrap();

    let config = test_config().await;
    let name = config.database_url.rsplit('/').next().unwrap().to_string();
    let repo = Repo::builder()
        .register::<Note>()
        .connect(&config.database_url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // As `build_app` does: the config moves into the app, and `startup()` applies the override.
    let app = onrush_web::Onrush::new(config, repo)
        .startup()
        .await
        .unwrap();
    let state = app.state().clone();
    let router = app
        .final_router(axum::Router::new().route("/", axum::routing::get(|| async { "ok" })))
        .await
        .unwrap();
    let client = onrush_test::TestClient::from_final(router, state.clone());
    client.get("/").await.assert_ok();
    state
        .repo()
        .create_with(Changeset::<Note>::new().put(Note::BODY, "kept"))
        .await
        .unwrap();
    assert!(
        database_exists(&admin, &name).await,
        "{name} lives with the app"
    );

    drop(client);
    drop(state);
    assert!(
        !database_exists(&admin, &name).await,
        "{name} should be gone with the app"
    );
}
