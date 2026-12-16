//! `FOREIGN KEY` constraints for every `belongs_to` on SQLite (ADR 0021). The cases live in
//! `common/fk_cases.rs`; `postgres.rs` runs them on PostgreSQL.

#[path = "common/fk_cases.rs"]
mod cases;

use onrush_orm::{Repo, toasty};

fn file_url(tag: &str) -> (String, std::path::PathBuf) {
    let path = onrush_test::unique_temp_dir(tag).with_extension("sqlite");
    (format!("sqlite:{}", path.display()), path)
}

fn cleanup(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.to_path_buf().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn the_schema_has_the_keys_and_the_database_enforces_them() {
    cases::schema_and_enforcement(&cases::sqlite_repo().await).await;
}

#[tokio::test]
async fn onrush_deletes_still_cascade() {
    cases::cascades(&cases::sqlite_repo().await).await;
}

#[tokio::test]
async fn a_one_sided_key_refuses_the_delete() {
    cases::one_sided(&cases::sqlite_repo().await).await;
}

#[tokio::test]
async fn a_required_has_one_pair_has_no_key() {
    cases::has_one_pair(&cases::sqlite_repo().await).await;
}

#[tokio::test]
async fn toasty_nested_creates_follow_the_data_order() {
    cases::nested_creates(&cases::sqlite_repo().await).await;
}

#[tokio::test]
async fn keys_can_be_switched_off() {
    cases::switched_off("sqlite::memory:").await;
}

#[tokio::test]
async fn baseline_and_diff_write_the_keys() {
    let (url, path) = file_url("orm-fk-baseline");
    let repo = cases::register(Repo::builder())
        .connect(&url)
        .await
        .unwrap();
    cases::baseline_sql(&repo, false).await;
    drop(repo);
    cleanup(&path);
}

/// The tests that emit the missing-key warning run one at a time. A `tracing` callsite that one
/// test registers on another thread while the next test installs its scoped subscriber can keep
/// the interest "never" of the moment before, and the capture then reads no line (a flake).
static WARNS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn an_old_database_boots_and_diff_lists_the_rebuild() {
    let _serial = WARNS.lock().await;
    let (url, path) = file_url("orm-fk-old");
    let repo = cases::register(Repo::builder())
        .connect(&url)
        .await
        .unwrap();
    cases::old_database(&repo, false).await;
    drop(repo);
    cleanup(&path);
}

/// SQLite enforces keys per connection: every connection of a pool has the pragma on.
#[tokio::test(flavor = "multi_thread")]
async fn every_pooled_connection_enforces_keys() {
    let (url, path) = file_url("orm-fk-pool");
    let repo = cases::register(Repo::builder())
        .connect(&url)
        .await
        .unwrap();
    cases::reset(&repo).await;
    repo.sync_schema().await.unwrap();
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(repo.db().connection().await.unwrap());
    }
    for conn in &mut held {
        let rows = toasty::sql::query("SELECT CAST(foreign_keys AS TEXT) FROM pragma_foreign_keys")
            .column_types([toasty::stmt::Type::String])
            .exec(conn)
            .await
            .unwrap();
        assert!(format!("{rows:?}").contains('1'), "{rows:?}");
    }
    drop(held);
    drop(repo);
    cleanup(&path);
}

/// Captures the log lines of the current thread (`tokio::test` runs on one thread).
#[derive(Clone, Default)]
struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

/// The boot of a database without the keys warns once for each missing key, and goes on.
#[tokio::test]
async fn the_boot_warns_once_for_each_missing_key() {
    use tracing_subscriber::util::SubscriberInitExt;
    let _serial = WARNS.lock().await;
    let (url, path) = file_url("orm-fk-warn");
    let repo = cases::register(Repo::builder())
        .connect(&url)
        .await
        .unwrap();
    cases::reset(&repo).await;
    repo.db().push_schema().await.unwrap();
    let buf = Buf::default();
    let guard = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish()
        .set_default();
    repo.check_schema().await.unwrap();
    repo.sync_schema().await.unwrap();
    drop(guard);
    let text = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
    let warned = text
        .lines()
        .filter(|l| l.contains("the database has no FOREIGN KEY for this belongs_to"))
        .count();
    assert_eq!(warned, cases::expected_keys().len(), "{text}");
    assert!(
        text.contains("table=fk_books") && text.contains("rush db diff"),
        "{text}"
    );
    drop(repo);
    cleanup(&path);
}
