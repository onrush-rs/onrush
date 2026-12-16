//! Adopting managed migrations at any point: `baseline`, `mark_applied`, the dialect
//! header, the `sync_schema` guard and the `check_ready_for_diff` guard. Shared by the
//! SQLite test (`baseline.rs`) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;

use onrush_orm::migrations::{self, BaselineOutcome};
use onrush_orm::{Repo, toasty};

/// Version 1 of the model: the table the app was first synced with.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_items"]
pub struct BlItem {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub name: String,
}

/// Version 2: the model gained `stock` after the table existed.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_items"]
pub struct BlItemV2 {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub name: String,
    pub stock: i64,
}

/// Version 3: the model gained a `#[unique]` column. The catch-up backfills one default
/// value into every row, so the unique index fails on a table with two rows.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_items"]
pub struct BlItemV3 {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub name: String,
    #[unique]
    pub code: String,
}

/// Version 4: the model gained an optional `note` after the baseline (a later migration adds it).
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_items"]
pub struct BlItemV4 {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub name: String,
    pub stock: i64,
    pub note: Option<String>,
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_notes"]
pub struct BlNote {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub body: String,
}

async fn v1(url: &str) -> Repo {
    Repo::builder()
        .register::<BlItem>()
        .register::<BlNote>()
        .connect(url)
        .await
        .expect("connect v1")
}

async fn v2(url: &str) -> Repo {
    Repo::builder()
        .register::<BlItemV2>()
        .register::<BlNote>()
        .connect(url)
        .await
        .expect("connect v2")
}

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.expect("connection");
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// `sync_schema`. It also creates the tables of the extensions that this test binary links
/// (onrush-web registers the idempotency keys), as on an app boot.
async fn sync(repo: &Repo) {
    repo.sync_schema().await.unwrap();
}

async fn reset(repo: &Repo) {
    // `onrush_idempotency_keys` is an extension table: onrush-web registers it in this binary.
    for table in [
        "bl_items",
        "bl_notes",
        "schema_migrations",
        "onrush_idempotency_keys",
    ] {
        run(repo, &format!("DROP TABLE IF EXISTS {table}")).await;
    }
}

fn dir(tag: &str) -> std::path::PathBuf {
    onrush_test::unique_temp_dir(&format!("orm-baseline-{tag}"))
}

fn sql_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|e| {
            e.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".sql") && !n.ends_with(".down.sql"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn err_text(result: onrush_orm::Result<impl std::fmt::Debug>) -> String {
    format!("{}", result.expect_err("expected an error"))
}

async fn count_items(repo: &Repo) -> usize {
    repo.list::<BlItemV2>().await.expect("list").len()
}

pub async fn cases(url: &str, pg: bool) {
    let dialect = if pg { "postgres" } else { "sqlite" };
    let repo1 = v1(url).await;
    let repo2 = v2(url).await;

    // 1. A fresh database (a test database): the baseline stays pending, `migrate`
    //    applies it, and `sync_schema` then refuses to share the database.
    reset(&repo1).await;
    let d = dir("fresh");
    let report = migrations::baseline(&repo1, &d, "baseline", false)
        .await
        .unwrap();
    assert_eq!(report.outcome, BaselineOutcome::Pending);
    let up = std::fs::read_to_string(&report.path).unwrap();
    assert!(
        up.contains(&format!("-- dialect: {dialect}")),
        "dialect header: {up}"
    );
    assert!(up.contains("CREATE TABLE \"bl_items\""), "{up}");
    assert!(up.contains("CREATE TABLE \"bl_notes\""), "{up}");
    // R10-s1: the header names `rush db migrate` only.
    assert!(
        up.contains("-- Apply with `rush db migrate`.") && !up.contains("cargo run"),
        "{up}"
    );
    assert!(report.path.with_extension("down.sql").exists());
    let migrated = migrations::migrate(&repo1, &d).await.unwrap();
    assert_eq!(migrated.applied, vec![report.version.clone()]);
    assert!(migrations::diff(&repo1).await.unwrap().is_empty());
    repo1.check_schema().await.expect("schema matches");
    let msg = err_text(repo1.sync_schema().await);
    assert!(
        msg.contains("managed by migrations") && msg.contains("rush db baseline"),
        "{msg}"
    );
    // A second baseline on a managed database or a non-empty directory is refused.
    let msg = err_text(migrations::baseline(&repo1, &d, "again", false).await);
    assert!(msg.contains("already holds migration"), "{msg}");
    let _ = std::fs::remove_dir_all(&d);

    // 2. A database that `sync_schema` filled: the baseline is recorded, not run, and
    //    rows stay. A later model change diffs to ALTER only; a fresh database replays
    //    baseline + ALTER; this is the dev/test/prod loop the guide teaches.
    reset(&repo1).await;
    sync(&repo1).await;
    let _: BlItem = repo1
        .create(&BTreeMap::from([("name".to_string(), "mug".to_string())]))
        .await
        .unwrap();
    let d = dir("synced");
    // `diff` on this database would write ALTER-only files: it is refused.
    let msg = err_text(migrations::check_ready_for_diff(&repo1, &d).await);
    assert!(msg.contains("rush db baseline"), "{msg}");
    let report = migrations::baseline(&repo1, &d, "baseline", false)
        .await
        .unwrap();
    assert_eq!(report.outcome, BaselineOutcome::Recorded);
    let rows = migrations::status(&repo1, &d).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].applied && rows[0].has_down, "{rows:?}");
    let again = migrations::migrate(&repo1, &d).await.unwrap();
    assert!(again.applied.is_empty(), "the baseline did not run twice");
    assert_eq!(repo1.list::<BlItem>().await.unwrap().len(), 1);
    assert!(migrations::diff(&repo1).await.unwrap().is_empty());
    migrations::check_ready_for_diff(&repo1, &d).await.unwrap();
    // The model gains a field: diff writes ALTER only, migrate applies it.
    let plan = migrations::diff(&repo2).await.unwrap();
    assert!(!plan.is_empty());
    std::thread::sleep(std::time::Duration::from_millis(1100)); // a later version stamp
    migrations::write_migration(&d, "add_stock", &plan).unwrap();
    // A pending file blocks the next diff.
    let msg = err_text(migrations::check_ready_for_diff(&repo2, &d).await);
    assert!(msg.contains("pending"), "{msg}");
    // R9-11: the refusal names the order of the two commands.
    assert!(
        msg.contains("Run `rush db migrate` first, then run `rush db diff` again"),
        "{msg}"
    );
    migrations::migrate(&repo2, &d).await.unwrap();
    assert_eq!(count_items(&repo2).await, 1, "the row survived");
    assert!(migrations::diff(&repo2).await.unwrap().is_empty());
    // A fresh database gets the whole history from the files alone.
    reset(&repo2).await;
    let replay = migrations::migrate(&repo2, &d).await.unwrap();
    assert_eq!(replay.applied.len(), 2, "{replay:?}");
    assert!(migrations::diff(&repo2).await.unwrap().is_empty());
    repo2.check_schema().await.expect("replayed schema matches");
    let _ = std::fs::remove_dir_all(&d);

    // 3. The model gained a field since the tables were synced (the dogfood case).
    //    Without `catch_up` the baseline refuses and writes nothing. With it, the
    //    database is brought up to the models, rows stay, and the baseline is recorded.
    reset(&repo1).await;
    sync(&repo1).await;
    let _: BlItem = repo1
        .create(&BTreeMap::from([("name".to_string(), "mug".to_string())]))
        .await
        .unwrap();
    let d = dir("drift");
    let msg = err_text(migrations::baseline(&repo2, &d, "baseline", false).await);
    assert!(
        msg.contains("does not match the models") && msg.contains("--catch-up"),
        "{msg}"
    );
    assert!(
        sql_files(&d).is_empty(),
        "a refused baseline writes nothing"
    );
    let report = migrations::baseline(&repo2, &d, "baseline", true)
        .await
        .unwrap();
    assert!(
        matches!(&report.outcome, BaselineOutcome::CaughtUp(s) if s.len() == 1),
        "{:?}",
        report.outcome
    );
    // `stock` is NOT NULL with no declared default: the catch-up names its zero fill.
    assert_eq!(report.notes.len(), 1, "{:?}", report.notes);
    assert!(
        report.notes[0].contains("bl_items.stock") && report.notes[0].contains("`0`"),
        "{:?}",
        report.notes
    );
    assert_eq!(
        count_items(&repo2).await,
        1,
        "the row survived the catch-up"
    );
    assert!(migrations::diff(&repo2).await.unwrap().is_empty());
    assert!(migrations::status(&repo2, &d).await.unwrap()[0].applied);
    // The baseline describes the v2 models, so a fresh database replays it complete.
    reset(&repo2).await;
    migrations::migrate(&repo2, &d).await.unwrap();
    assert!(migrations::diff(&repo2).await.unwrap().is_empty());

    // 3a. Production, made by `sync_schema` with the v1 models, gets the committed
    //     baseline. A plain `mark_applied` would record a file that the database does not
    //     match. `mark_applied_catch_up` adds the columns first, in one transaction.
    reset(&repo1).await;
    sync(&repo1).await;
    let _: BlItem = repo1
        .create(&BTreeMap::from([("name".to_string(), "jug".to_string())]))
        .await
        .unwrap();
    let msg = err_text(migrations::migrate(&repo2, &d).await);
    assert!(
        msg.contains("--catch-up"),
        "the guard names the catch-up: {msg}"
    );
    let version = report.version.clone();
    let ran = migrations::mark_applied_catch_up(&repo2, &d, &version)
        .await
        .unwrap();
    assert_eq!(ran.statements.len(), 1, "{ran:?}");
    assert_eq!(ran.notes.len(), 1, "{ran:?}");
    assert!(ran.notes[0].contains("bl_items.stock"), "{ran:?}");
    assert_eq!(count_items(&repo2).await, 1, "the row survived");
    assert!(migrations::diff(&repo2).await.unwrap().is_empty());
    assert!(migrations::status(&repo2, &d).await.unwrap()[0].applied);
    let msg = err_text(migrations::mark_applied_catch_up(&repo2, &d, &version).await);
    assert!(msg.contains("already records"), "{msg}");
    // Models that are older than the file (the v1 models, a v2 baseline): the catch-up reads the
    // gap from the file. It adds `stock`, which the models no longer name, as a nullable
    // column, and says so.
    reset(&repo1).await;
    sync(&repo1).await;
    let ran = migrations::mark_applied_catch_up(&repo1, &d, &version)
        .await
        .unwrap();
    assert!(
        ran.statements
            .iter()
            .any(|s| s.contains("ADD COLUMN \"stock\"") && !s.contains("NOT NULL")),
        "{ran:?}"
    );
    assert!(
        ran.notes.iter().any(|n| n.contains("no longer declare")),
        "{ran:?}"
    );
    assert!(
        migrations::status(&repo1, &d)
            .await
            .unwrap()
            .iter()
            .all(|r| r.applied),
        "recorded"
    );
    let _ = std::fs::remove_dir_all(&d);

    // 3b. A catch-up that the database refuses rolls back, and the baseline files go too:
    //     a file left behind would block the next `baseline`, and `migrate` would then
    //     suggest `mark-applied` for a database that does not match the file.
    reset(&repo1).await;
    sync(&repo1).await;
    for name in ["mug", "cup"] {
        let _: BlItem = repo1
            .create(&BTreeMap::from([("name".to_string(), name.to_string())]))
            .await
            .unwrap();
    }
    let repo3 = Repo::builder()
        .register::<BlItemV3>()
        .register::<BlNote>()
        .connect(url)
        .await
        .expect("connect v3");
    let d = dir("refused-catch-up");
    let msg = err_text(migrations::baseline(&repo3, &d, "baseline", true).await);
    assert!(msg.contains("Removed"), "{msg}");
    assert!(sql_files(&d).is_empty(), "the baseline files were removed");
    assert!(
        std::fs::read_dir(&d).map_or(true, |mut e| e.next().is_none()),
        "the .down.sql file was removed too"
    );
    assert_eq!(repo1.list::<BlItem>().await.unwrap().len(), 2, "rows stay");
    assert!(
        migrations::status(&repo1, &d).await.unwrap().is_empty(),
        "nothing recorded"
    );
    assert!(
        !migrations::diff(&repo3).await.unwrap().is_empty(),
        "the catch-up rolled back"
    );
    let _ = std::fs::remove_dir_all(&d);

    // 4. `migrate` on a database that `sync_schema` filled names the cause and the
    //    fix, and `mark_applied` is that fix. Nothing is applied before the refusal.
    reset(&repo1).await;
    let d = dir("marked");
    migrations::baseline(&repo1, &d, "baseline", false)
        .await
        .unwrap(); // pending on the empty database
    sync(&repo1).await; // sync_schema fills it: no ledger yet
    let msg = err_text(migrations::migrate(&repo1, &d).await);
    assert!(
        msg.contains("already has it") && msg.contains("mark-applied"),
        "{msg}"
    );
    let version = migrations::status(&repo1, &d).await.unwrap()[0]
        .version
        .clone();
    let msg = err_text(migrations::mark_applied(&repo1, &d, "20000101000000_nope").await);
    assert!(msg.contains("no migration"), "{msg}");
    migrations::mark_applied(&repo1, &d, &version)
        .await
        .unwrap();
    let msg = err_text(migrations::mark_applied(&repo1, &d, &version).await);
    assert!(msg.contains("already recorded"), "{msg}");
    assert!(
        migrations::migrate(&repo1, &d)
            .await
            .unwrap()
            .applied
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&d);

    // 5. A file written for the other dialect is refused before anything runs.
    reset(&repo1).await;
    let d = dir("dialect");
    std::fs::create_dir_all(&d).unwrap();
    let other = if pg { "sqlite" } else { "postgres" };
    std::fs::write(
        d.join("20260101000000_other.sql"),
        format!("-- Migration\n-- dialect: {other}\n\nCREATE TABLE bl_items (id TEXT);\n"),
    )
    .unwrap();
    let msg = err_text(migrations::migrate(&repo1, &d).await);
    assert!(
        msg.contains(&format!("written for {other}")) && msg.contains("RUSH_MIGRATIONS_DIR"),
        "{msg}"
    );
    let rows = migrations::status(&repo1, &d).await.unwrap();
    assert!(!rows[0].applied);
    // A file with no header (hand-written, or from an older onrush) still applies.
    std::fs::write(
        d.join("20260101000000_other.sql"),
        "CREATE TABLE bl_items (id TEXT);\n",
    )
    .unwrap();
    migrations::migrate(&repo1, &d).await.unwrap();
    let _ = std::fs::remove_dir_all(&d);

    reset(&repo1).await;
}

/// What `rush db …` prints for `result`'s error.
fn cli_text(result: onrush_orm::Result<impl std::fmt::Debug>) -> String {
    migrations::cli_message(&result.expect_err("expected an error"))
}

/// The first deploy of a database that `sync_schema` made, with more migration files than the
/// baseline (R6-1): the baseline is older than the models, so a catch-up that plans from the
/// models would add what a later file adds again. Shared by the SQLite test and the PostgreSQL
/// lane.
pub async fn first_deploy_cases(url: &str) {
    let repo1 = v1(url).await;
    let repo2 = v2(url).await;
    let repo4 = Repo::builder()
        .register::<BlItemV4>()
        .register::<BlNote>()
        .connect(url)
        .await
        .expect("connect v4");
    // Only `bl_items`: the production database predates `bl_notes` too.
    let prod1 = Repo::builder()
        .register::<BlItem>()
        .connect(url)
        .await
        .expect("connect prod v1");

    // Development: the database was synced with v1, the app adopted migrations with
    // `baseline --catch-up` (v2), then added a column and wrote a second file (v4).
    reset(&repo1).await;
    repo1.sync_schema().await.unwrap();
    let d = dir("first-deploy");
    let baseline = migrations::baseline(&repo2, &d, "baseline", true)
        .await
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100)); // a later version stamp
    let plan = migrations::diff(&repo4).await.unwrap();
    migrations::write_migration(&d, "add_note", &plan).unwrap();
    migrations::migrate(&repo4, &d).await.unwrap();
    assert!(migrations::diff(&repo4).await.unwrap().is_empty());
    let files = migrations::status(&repo4, &d).await.unwrap();
    assert_eq!(files.len(), 2, "{files:?}");
    let later = files[1].version.clone();

    // A later file is not a baseline: refused with advice that works, nothing recorded.
    reset(&repo1).await;
    let msg = cli_text(migrations::mark_applied_catch_up(&repo4, &d, &later).await);
    assert!(
        msg.contains("is not a baseline")
            && msg.contains("rush db migrate")
            && msg.contains(&format!(
                "rush db mark-applied {} --catch-up",
                baseline.version
            )),
        "{msg}"
    );
    assert!(!msg.starts_with("internal error"), "{msg}");
    // Plain `mark-applied` of a later file does not send the user to `--catch-up` of that
    // file (which refuses and names `mark-applied` again).
    let msg = cli_text(migrations::mark_applied(&repo4, &d, &later).await);
    assert!(
        msg.contains("does not match")
            && !msg.contains(&format!("{later} --catch-up"))
            && msg.contains("rush db migrate"),
        "{msg}"
    );
    // For the baseline it does name `--catch-up`.
    let msg = cli_text(migrations::mark_applied(&repo4, &d, &baseline.version).await);
    assert!(
        msg.contains(&format!("{} --catch-up", baseline.version)),
        "{msg}"
    );

    // Production: made by `sync_schema` with the v1 models, one row.
    reset(&repo1).await;
    prod1.sync_schema().await.unwrap();
    let _: BlItem = prod1
        .create(&BTreeMap::from([("name".to_string(), "jug".to_string())]))
        .await
        .unwrap();
    // `migrate` refuses and names the way out. It is the catch-up of the baseline.
    let msg = cli_text(migrations::migrate(&repo4, &d).await);
    assert!(
        msg.contains(&format!(
            "rush db mark-applied {} --catch-up",
            baseline.version
        )),
        "{msg}"
    );
    assert!(!msg.starts_with("internal error"), "{msg}");
    // The catch-up refuses a difference that it cannot add, and changes nothing first.
    // (`name` is nullable in this table, but the file says NOT NULL.)
    run(&repo1, "DROP TABLE bl_items").await;
    run(
        &repo1,
        "CREATE TABLE bl_items (id TEXT PRIMARY KEY, name TEXT)",
    )
    .await;
    let msg = cli_text(migrations::mark_applied_catch_up(&repo4, &d, &baseline.version).await);
    assert!(
        msg.contains("`bl_items.name`")
            && msg.contains("NOT NULL")
            && msg.contains("mark-applied")
            && msg.contains("Nothing was changed"),
        "{msg}"
    );
    assert!(
        migrations::status(&repo4, &d)
            .await
            .unwrap()
            .iter()
            .all(|r| !r.applied),
        "nothing recorded"
    );
    run(&repo1, "DROP TABLE bl_items").await;
    prod1.sync_schema().await.unwrap();
    let _: BlItem = prod1
        .create(&BTreeMap::from([("name".to_string(), "jug".to_string())]))
        .await
        .unwrap();

    // A database that an older release synced has no table of an extension: `sync_schema`
    // creates those since 0.34.
    run(&repo1, "DROP TABLE onrush_idempotency_keys").await;
    // The catch-up adds what the *baseline file* creates and the database lacks: the column
    // `stock` and the table `bl_notes`. It does not add `note`: the later file adds it.
    let ran = migrations::mark_applied_catch_up(&repo4, &d, &baseline.version)
        .await
        .unwrap();
    assert!(
        ran.statements
            .iter()
            .any(|s| s.contains("ADD COLUMN \"stock\"")),
        "{ran:?}"
    );
    assert!(
        ran.statements
            .iter()
            .any(|s| s.starts_with("CREATE TABLE \"bl_notes\"")),
        "{ran:?}"
    );
    assert!(
        !ran.statements.iter().any(|s| s.contains("\"note\"")),
        "the later file adds `note`: {ran:?}"
    );
    assert!(
        ran.notes.iter().any(|n| n.contains("bl_items.stock")),
        "{ran:?}"
    );
    // The table of an extension (here the idempotency keys of onrush-web) is part of the file.
    assert!(
        ran.statements
            .iter()
            .any(|s| s.contains("onrush_idempotency_keys (")),
        "{ran:?}"
    );
    let rows = migrations::status(&repo4, &d).await.unwrap();
    assert!(rows[0].applied && !rows[1].applied, "{rows:?}");
    // The second step of the first deploy: `migrate` applies the later file. No hand SQL.
    let report = migrations::migrate(&repo4, &d).await.unwrap();
    assert_eq!(report.applied, vec![later.clone()], "{report:?}");
    assert!(migrations::diff(&repo4).await.unwrap().is_empty());
    repo4.check_schema().await.expect("the schema matches");
    let items = repo4.list::<BlItemV4>().await.unwrap();
    assert_eq!(items.len(), 1, "the row survived");
    assert_eq!(items[0].stock, 0, "the zero fill that the note names");
    // A second run has nothing to do, and the guard names the cause.
    let msg = cli_text(migrations::mark_applied_catch_up(&repo4, &d, &baseline.version).await);
    assert!(msg.contains("already records"), "{msg}");
    let _ = std::fs::remove_dir_all(&d);
}

/// A NOT NULL uuid column in the baseline (an owner), on a table that has rows.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_owned"]
pub struct BlOwned {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    pub name: String,
    pub owner_id: onrush_orm::uuid::Uuid,
}

/// The catch-up of a baseline with a NOT NULL uuid column that the database lacks: there is no
/// value for the rows that exist. The refusal gives a statement to run by hand and the same
/// command again (not `rush db diff`, which is the advice of the differ). Following it adopts
/// the database. Both kinds of file: a baseline of the current models (the gap comes from the
/// models) and an older one (the gap comes from the file).
pub async fn uuid_catch_up_cases(url: &str) {
    let repo = Repo::builder()
        .register::<BlOwned>()
        .connect(url)
        .await
        .expect("connect");
    for (tag, extra) in [
        ("uuid-models", ""),
        (
            "uuid-file",
            "CREATE TABLE IF NOT EXISTS bl_extra (id BIGINT PRIMARY KEY);\n",
        ),
    ] {
        for table in ["bl_owned", "bl_extra", "schema_migrations"] {
            run(&repo, &format!("DROP TABLE IF EXISTS {table}")).await;
        }
        // Production: the table predates `owner_id`, and has a row.
        let id = if url.starts_with("postgres") {
            "UUID"
        } else {
            "TEXT"
        };
        run(
            &repo,
            &format!("CREATE TABLE bl_owned (id {id} PRIMARY KEY, name TEXT NOT NULL)"),
        )
        .await;
        run(
            &repo,
            "INSERT INTO bl_owned (id, name) VALUES ('00000000-0000-0000-0000-000000000001', 'mug')",
        )
        .await;
        let d = dir(tag);
        let plan = migrations::baseline_plan(&repo).unwrap();
        let path = migrations::write_migration(&d, "baseline", &plan).unwrap();
        if !extra.is_empty() {
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, format!("{text}{extra}")).unwrap();
        }
        let version = path.file_stem().unwrap().to_str().unwrap().to_string();

        let msg = migrations::cli_message(
            &migrations::mark_applied_catch_up(&repo, &d, &version)
                .await
                .expect_err("a NOT NULL uuid column has no backfill"),
        );
        assert!(
            msg.contains("`bl_owned.owner_id`")
                && msg.contains(&format!("rush db mark-applied {version} --catch-up"))
                && !msg.contains("rush db diff")
                && !msg.starts_with("internal error"),
            "{tag}: {msg}"
        );
        // The statement of the advice, run by hand (the id column is TEXT in this test).
        let alter = msg
            .lines()
            .find(|l| l.trim_start().starts_with("ALTER TABLE"))
            .unwrap_or_else(|| panic!("{tag}: no statement in {msg}"))
            .trim()
            .trim_end_matches(';')
            .to_string();
        run(&repo, &alter).await;
        // The same command again goes through.
        migrations::mark_applied_catch_up(&repo, &d, &version)
            .await
            .unwrap_or_else(|e| panic!("{tag}: {}", migrations::cli_message(&e)));
        assert!(
            migrations::status(&repo, &d).await.unwrap()[0].applied,
            "{tag}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
    for table in ["bl_owned", "bl_extra", "schema_migrations"] {
        run(&repo, &format!("DROP TABLE IF EXISTS {table}")).await;
    }
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_parents"]
pub struct BlParent {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    pub name: String,
}

/// The kid before it had a parent.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_kids"]
pub struct BlKidV1 {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    pub name: String,
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "bl_kids"]
pub struct BlKid {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    pub name: String,
    #[index]
    pub parent_id: Option<onrush_orm::uuid::Uuid>,
    #[belongs_to(key = parent_id, references = id)]
    pub parent: onrush_orm::BelongsTo<Option<BlParent>>,
}

/// The catch-up from an older baseline file adds a nullable foreign-key column to a table that
/// exists, with its key: `REFERENCES` on SQLite, `ADD CONSTRAINT … NOT VALID` and `VALIDATE`
/// on PostgreSQL. Afterwards the database has the key, so a dangling parent is refused.
pub async fn fk_catch_up_cases(url: &str) {
    let old = Repo::builder()
        .register::<BlParent>()
        .register::<BlKidV1>()
        .connect(url)
        .await
        .expect("connect old");
    let new = Repo::builder()
        .register::<BlParent>()
        .register::<BlKid>()
        .connect(url)
        .await
        .expect("connect new");
    for table in ["bl_kids", "bl_parents", "bl_extra", "schema_migrations"] {
        run(&old, &format!("DROP TABLE IF EXISTS {table}")).await;
    }
    old.sync_schema().await.unwrap();
    let _: BlKidV1 = old
        .create(&BTreeMap::from([("name".to_string(), "ann".to_string())]))
        .await
        .unwrap();
    let d = dir("fk-catch-up");
    let path =
        migrations::write_migration(&d, "baseline", &migrations::baseline_plan(&new).unwrap())
            .unwrap();
    // An older file than the models: the catch-up reads the gap from the file.
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{text}CREATE TABLE IF NOT EXISTS bl_extra (id BIGINT PRIMARY KEY);\n"),
    )
    .unwrap();
    let version = path.file_stem().unwrap().to_str().unwrap().to_string();
    let ran = migrations::mark_applied_catch_up(&new, &d, &version)
        .await
        .unwrap_or_else(|e| panic!("{}", migrations::cli_message(&e)));
    let sql = ran.statements.join("\n");
    assert!(sql.contains("ADD COLUMN \"parent_id\""), "{sql}");
    if url.starts_with("postgres") {
        assert!(
            sql.contains("NOT VALID") && sql.contains("VALIDATE CONSTRAINT"),
            "{sql}"
        );
    } else {
        assert!(sql.contains("REFERENCES \"bl_parents\""), "{sql}");
    }
    assert!(migrations::status(&new, &d).await.unwrap()[0].applied);
    // The key is there: a kid with a parent that does not exist is refused.
    let dangling = if url.starts_with("postgres") {
        "INSERT INTO bl_kids (id, name, parent_id) VALUES \
         ('00000000-0000-0000-0000-000000000009', 'bob', '00000000-0000-0000-0000-000000000001')"
    } else {
        "INSERT INTO bl_kids (id, name, parent_id) VALUES \
         (x'00000000000000000000000000000009', 'bob', x'00000000000000000000000000000001')"
    };
    let mut conn = new.db().connection().await.unwrap();
    if !url.starts_with("postgres") {
        toasty::sql::statement("PRAGMA foreign_keys = ON".to_string())
            .exec(&mut conn)
            .await
            .unwrap();
    }
    let refused = toasty::sql::statement(dangling.to_string())
        .exec(&mut conn)
        .await;
    assert!(refused.is_err(), "the foreign key was not added");
    drop(conn);
    let _ = std::fs::remove_dir_all(&d);
    for table in ["bl_kids", "bl_parents", "bl_extra", "schema_migrations"] {
        run(&old, &format!("DROP TABLE IF EXISTS {table}")).await;
    }
}
