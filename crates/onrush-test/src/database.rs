//! A database for each test.
//!
//! [`test_config`] is the one call that an app's `tests/common` needs. It follows
//! `TEST_DATABASE_URL`:
//!
//! - Unset (or not a PostgreSQL URL): [`Config::for_test`]. Each test gets its own in-memory
//!   SQLite database.
//! - A `postgres://` URL (a server whose role may `CREATE DATABASE`): each test gets a fresh
//!   database `onrush_test_<uuid v7>` on that server. Tests are isolated, so they run in
//!   parallel. onrush drops the database when the app of the test is dropped.
//!
//! [`TestDatabase`] is the guard under it. Use it when a test must own the database
//! directly, without an app.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use onrush_core::Config;
use onrush_orm::Repo;
use onrush_orm::toasty;

/// The prefix of every database that this module creates.
const PREFIX: &str = "onrush_test_";
/// A leftover older than this is dropped by the first test of a run (milliseconds).
const STALE_AFTER_MS: u64 = 600_000;

static SWEPT: AtomicBool = AtomicBool::new(false);

/// A fresh PostgreSQL database that is dropped with this value.
///
/// The guard runs `DROP DATABASE .. WITH (FORCE)` when it drops. That works on a panic too
/// (the unwind drops it). A killed process cannot drop its databases. So the first
/// [`TestDatabase::create`] of each test process also drops the `onrush_test_<32 hex>`
/// databases that are older than ten minutes (the name carries a uuid v7 timestamp). It never
/// touches a database with another name. A test that runs for more than ten minutes can lose
/// its database when another test process starts on the same server.
///
/// `Debug` shows the database name only: the URLs hold the password.
///
/// ```no_run
/// # async fn demo() {
/// let db = onrush_test::TestDatabase::create("postgres://postgres:pw@localhost:5432/postgres").await;
/// let config = db.config(); // `Config::for_test()` with `database_url` set
/// # let _ = config;
/// # }
/// ```
pub struct TestDatabase {
    admin_url: String,
    name: String,
    url: String,
}

impl TestDatabase {
    /// Create a fresh database on the PostgreSQL server `base`.
    ///
    /// `base` is a URL with a database name, for example
    /// `postgres://postgres:password@localhost:5432/postgres`. Panics with directions when
    /// the server is unreachable or the role cannot `CREATE DATABASE`.
    pub async fn create(base: &str) -> TestDatabase {
        let base = base.trim();
        let rest = base
            .strip_prefix("postgres://")
            .or_else(|| base.strip_prefix("postgresql://"))
            .unwrap_or_else(|| panic!("onrush-test: TestDatabase::create needs a postgres:// URL"));
        let (path_and_host, query) = match rest.split_once('?') {
            Some((head, query)) => (head, format!("?{query}")),
            None => (rest, String::new()),
        };
        let (authority, _database) = path_and_host.split_once('/').unwrap_or_else(|| {
            panic!(
                "onrush-test: TEST_DATABASE_URL needs a database name, for example \
                 postgres://user:password@host:5432/postgres"
            )
        });
        let scheme = &base[..base.len() - rest.len()];
        let name = format!("{PREFIX}{}", uuid::Uuid::now_v7().simple());
        let admin = Repo::builder().connect(base).await.unwrap_or_else(|e| {
            panic!(
                "onrush-test: could not connect to TEST_DATABASE_URL: {e}\n(an app built \
                 without PostgreSQL needs `cargo test --features postgres`)"
            )
        });
        let mut conn = admin.db().connection().await.unwrap_or_else(|e| {
            panic!("onrush-test: could not open a connection to TEST_DATABASE_URL: {e}")
        });
        if !SWEPT.swap(true, Ordering::SeqCst) {
            drop_stale_databases(&mut conn).await;
        }
        toasty::sql::statement(format!("CREATE DATABASE {name}"))
            .exec(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("onrush-test: CREATE DATABASE {name} failed: {e}"));
        TestDatabase {
            admin_url: base.to_string(),
            url: format!("{scheme}{authority}/{name}{query}"),
            name,
        }
    }

    /// The URL of this database.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The name of this database (`onrush_test_<uuid>`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `Config::for_test()`, pointed at this database.
    ///
    /// The config does not keep the database alive. Keep this guard, or use
    /// [`test_config`], which ties the database to the app.
    #[must_use]
    pub fn config(&self) -> Config {
        let mut config = Config::for_test();
        config.database_url.clone_from(&self.url);
        config
    }
}

impl std::fmt::Debug for TestDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestDatabase")
            .field("name", &self.name)
            .field("url", &"[redacted]")
            .finish()
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let (admin_url, name) = (self.admin_url.clone(), self.name.clone());
        // A fresh thread with its own runtime: `drop` may run inside any runtime (or none),
        // and a test runtime may be shutting down.
        let worker = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                let Ok(admin) = Repo::builder().connect(&admin_url).await else {
                    return;
                };
                let Ok(mut conn) = admin.db().connection().await else {
                    return;
                };
                let _ =
                    toasty::sql::statement(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .exec(&mut conn)
                        .await;
            });
        });
        let _ = worker.join();
    }
}

/// Best effort: drop `onrush_test_<uuid v7>` databases that are more than ten minutes old.
async fn drop_stale_databases(conn: &mut toasty::db::Connection) {
    let Ok(rows) = toasty::sql::query(
        "SELECT datname::text FROM pg_database WHERE datname LIKE 'onrush\\_test\\_%'".to_string(),
    )
    .column_types([toasty::stmt::Type::String])
    .exec(conn)
    .await
    else {
        return;
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    for row in rows {
        let name = match row {
            toasty::stmt::Value::Record(record) => match record.into_iter().next() {
                Some(toasty::stmt::Value::String(s)) => s,
                _ => continue,
            },
            toasty::stmt::Value::String(s) => s,
            _ => continue,
        };
        let Some(id) = name.strip_prefix(PREFIX) else {
            continue;
        };
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let created_ms = u64::from_str_radix(&id[..12], 16).unwrap_or(u64::MAX);
        if now_ms.saturating_sub(created_ms) > STALE_AFTER_MS {
            let _ = toasty::sql::statement(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                .exec(conn)
                .await;
        }
    }
}

fn is_postgres_url(url: &str) -> bool {
    url.starts_with("postgres://") || url.starts_with("postgresql://")
}

/// The configuration of one test.
///
/// With `TEST_DATABASE_URL` unset (or not a PostgreSQL URL), it is `Config::for_test()`: an
/// in-memory SQLite database that belongs to this test alone. With `TEST_DATABASE_URL` set to
/// a `postgres://` URL, it is a fresh database on that server. The config holds the
/// [`TestDatabase`], so onrush drops the database when the app of the test drops.
pub async fn test_config() -> Config {
    let raw = std::env::var("TEST_DATABASE_URL").unwrap_or_default();
    if is_postgres_url(raw.trim()) {
        postgres_test_config().await
    } else {
        Config::for_test()
    }
}

/// Like [`test_config`], but it always needs PostgreSQL.
///
/// Panics with directions unless `TEST_DATABASE_URL` is a `postgres://` URL. Use it for an
/// app that runs on PostgreSQL only.
pub async fn postgres_test_config() -> Config {
    let raw = std::env::var("TEST_DATABASE_URL").unwrap_or_default();
    let base = raw.trim();
    assert!(
        is_postgres_url(base),
        "onrush-test: this test needs PostgreSQL, so TEST_DATABASE_URL must be a postgres:// URL \
         (a server whose role may CREATE DATABASE), for example \
         TEST_DATABASE_URL=postgres://postgres:password@localhost:5432/postgres; it is {}",
        if base.is_empty() {
            "unset or empty"
        } else {
            "not a PostgreSQL URL"
        }
    );
    let db = TestDatabase::create(base).await;
    let config = db.config();
    // The app keeps this value (the override is cloned into its managed state), so the
    // database lives as long as the app does.
    config.manage_override(Arc::new(db))
}
