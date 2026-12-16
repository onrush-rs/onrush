//! The jobs table is part of the migrations of an app (R6-12): `rush db baseline` writes it,
//! a database that is built from the files has it, and `rush db copy` needs no `--skip`.
//! The app never calls `onrush_jobs::sync_schema` here: the table comes from the files.

use serde::{Deserialize, Serialize};

use onrush_jobs::{Job, JobContext};
use onrush_orm::copy::{CopyOptions, copy_database};
use onrush_orm::{Repo, migrations};

#[derive(Serialize, Deserialize)]
struct Ping {
    n: i64,
}

impl Job for Ping {
    const NAME: &'static str = "ping";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

async fn file_repo(dir: &std::path::Path, name: &str) -> Repo {
    Repo::builder()
        .connect(&format!("sqlite:{}", dir.join(name).display()))
        .await
        .unwrap()
}

async fn table_exists(repo: &Repo, table: &str) -> bool {
    // The jobs table has no model, so ask the catalog the way a user would.
    let mut conn = repo.db().connection().await.unwrap();
    let rows =
        onrush_orm::toasty::sql::query("SELECT name FROM sqlite_master WHERE type = 'table'")
            .column_types([onrush_orm::toasty::stmt::Type::String])
            .exec(&mut conn)
            .await
            .unwrap();
    format!("{rows:?}").contains(table)
}

#[tokio::test]
async fn the_jobs_table_is_registered_and_comes_from_the_migrations() {
    // The entry is there because this binary uses the jobs crate (`enqueue` below).
    assert!(
        onrush_orm::framework_tables()
            .iter()
            .any(|t| t.name == "onrush_jobs")
    );

    let root = onrush_test::unique_temp_dir("jobs-migrations");
    std::fs::create_dir_all(&root).unwrap();
    let files = root.join("migrations");

    // Dev database: a baseline of an app with no model, only the jobs.
    let dev = file_repo(&root, "dev.sqlite").await;
    let report = migrations::baseline(&dev, &files, "baseline", false)
        .await
        .unwrap();
    let up = std::fs::read_to_string(&report.path).unwrap();
    assert!(
        up.contains("onrush_jobs"),
        "the baseline holds the jobs table:\n{up}"
    );
    let down = std::fs::read_to_string(report.path.with_extension("down.sql")).unwrap();
    assert!(down.contains("DROP TABLE \"onrush_jobs\""), "{down}");
    migrations::migrate(&dev, &files).await.unwrap();
    assert!(table_exists(&dev, "onrush_jobs").await);
    // The plan is empty: the database matches the models and the extension tables.
    assert!(
        migrations::diff_for_dir(&dev, &files)
            .await
            .unwrap()
            .is_empty()
    );

    // A new server: built from the files alone, with no `sync_schema` call.
    let prod = file_repo(&root, "prod.sqlite").await;
    migrations::migrate(&prod, &files).await.unwrap();
    assert!(table_exists(&prod, "onrush_jobs").await);

    // `rush db copy` needs no `--skip onrush_jobs`.
    onrush_jobs::enqueue(&dev, Ping { n: 7 }).await.unwrap();
    let copied = copy_database(&dev, &prod, CopyOptions::new())
        .await
        .unwrap();
    assert!(
        copied
            .tables
            .iter()
            .any(|t| t.table == "onrush_jobs" && t.rows == 1),
        "{copied:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_app_that_adopted_migrations_before_gets_the_table_from_the_next_diff() {
    let root = onrush_test::unique_temp_dir("jobs-migrations-old");
    std::fs::create_dir_all(&root).unwrap();
    let files = root.join("migrations");
    std::fs::create_dir_all(&files).unwrap();

    // An old baseline: no jobs table in the file (hand-written, as 0.33 wrote it for an
    // app with a model only). The database has the table: the boot call made it.
    std::fs::write(
        files.join("20260101000000_baseline.sql"),
        "-- dialect: sqlite\nCREATE TABLE \"widgets\" (\"id\" INTEGER PRIMARY KEY);\n",
    )
    .unwrap();
    std::fs::write(
        files.join("20260101000000_baseline.down.sql"),
        "DROP TABLE \"widgets\";\n",
    )
    .unwrap();
    let repo = file_repo(&root, "app.sqlite").await;
    migrations::migrate(&repo, &files).await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();

    // `diff` against the live database does not plan the jobs table: the database has it.
    // (This binary links onrush-web, so it plans the idempotency table, which no boot call
    // made here.) `diff_for_dir` sees that no file creates the jobs table: a database that is
    // built from the files would lack it.
    let live: Vec<String> = migrations::diff(&repo)
        .await
        .unwrap()
        .tables
        .into_iter()
        .map(|t| t.table)
        .collect();
    assert_eq!(live, ["onrush_idempotency_keys"], "{live:?}");
    let plan = migrations::diff_for_dir(&repo, &files).await.unwrap();
    let planned: Vec<&str> = plan.tables.iter().map(|t| t.table.as_str()).collect();
    assert_eq!(
        planned,
        ["onrush_idempotency_keys", "onrush_jobs"],
        "{plan:?}"
    );
    assert!(
        plan.tables
            .iter()
            .all(|t| t.statements[0].contains("IF NOT EXISTS"))
    );
    // The file runs on the database that has the table, and on one that has not.
    migrations::write_migration(&files, "add_jobs", &plan).unwrap();
    migrations::migrate(&repo, &files).await.unwrap();
    let fresh = file_repo(&root, "fresh.sqlite").await;
    migrations::migrate(&fresh, &files).await.unwrap();
    assert!(table_exists(&fresh, "onrush_jobs").await);
    assert!(
        migrations::diff_for_dir(&repo, &files)
            .await
            .unwrap()
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&root);
}
