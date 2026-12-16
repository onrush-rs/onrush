//! The stale sweep of `TestDatabase::create` drops only old `onrush_test_<uuid v7>` databases.
//!
//! It is a binary of its own: the sweep runs once in each process, at the first `create`.
//! It runs when `TEST_DATABASE_URL` is a `postgres://` URL (build with `--features postgres`).

use onrush_orm::Repo;
use onrush_orm::toasty;
use onrush_test::TestDatabase;

fn postgres_url() -> Option<String> {
    let raw = std::env::var("TEST_DATABASE_URL").ok()?;
    let raw = raw.trim().to_string();
    (raw.starts_with("postgres://") || raw.starts_with("postgresql://")).then_some(raw)
}

async fn exec(admin: &Repo, sql: String) {
    let mut conn = admin.db().connection().await.unwrap();
    toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
}

async fn exists(admin: &Repo, name: &str) -> bool {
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

/// A name with the shape of a uuid v7 that was made `age_ms` ago.
fn v7_name(prefix: &str, age_ms: u64, tail: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    format!("{prefix}{:012x}{tail}", now - age_ms)
}

#[tokio::test]
async fn the_sweep_drops_only_old_test_databases() {
    let Some(base) = postgres_url() else { return };
    let admin = Repo::builder().connect(&base).await.unwrap();
    let hour = 3_600_000;
    let stale = v7_name("onrush_test_", hour, "7000800000000000abcd");
    // A test of another process that runs now: young, so it stays.
    let young = v7_name("onrush_test_", 1_000, "7000800000000000abce");
    // Not the exact shape `onrush_test_<32 hex>`: never touched, however old.
    let keep = [
        "onrush_test_dev".to_string(),
        v7_name("myapp_", hour, "7000800000000000abcd"),
        v7_name("onrush_testx", hour, "7000800000000000abcd"),
        v7_name("onrush_test_", hour, "7000800000000000abcd_x"),
        v7_name("onrush_test_", hour, "7000800000000000abc"),
    ];
    for name in std::iter::once(&stale).chain([&young]).chain(&keep) {
        exec(&admin, format!("DROP DATABASE IF EXISTS {name}")).await;
        exec(&admin, format!("CREATE DATABASE {name}")).await;
    }

    let db = TestDatabase::create(&base).await;

    assert!(!exists(&admin, &stale).await, "{stale} is stale: dropped");
    assert!(exists(&admin, &young).await, "{young} is young: kept");
    for name in &keep {
        assert!(
            exists(&admin, name).await,
            "{name} is not a test database: kept"
        );
    }
    assert!(exists(&admin, db.name()).await);
    for name in std::iter::once(&young).chain(&keep) {
        exec(&admin, format!("DROP DATABASE IF EXISTS {name}")).await;
    }
}
