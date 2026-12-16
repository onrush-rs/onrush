//! D6: nullability drift. A field relaxed from `T` to `Option<T>` (or tightened back) after
//! the table was created is detected by the boot schema check as a **warning** (the hard
//! error is B4), and the differ plans the `ALTER COLUMN` on PostgreSQL / a review note on
//! SQLite. Shared by the SQLite test (`nullability_drift.rs`) and the PostgreSQL lane
//! (`postgres.rs`).

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use onrush_orm::{Repo, migrations, toasty};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// `subtitle` is required (NOT NULL).
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "nd_posts"]
pub struct NdReq {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(required)]
    pub subtitle: String,
}

/// The same table with `subtitle` relaxed to `Option<String>`.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "nd_posts"]
pub struct NdOpt {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub title: String,
    pub subtitle: Option<String>,
}

/// The warnings' messages, and the structured `table`/`column` fields of each.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<(String, String)>>>);

#[derive(Default)]
struct Message {
    message: String,
    table: String,
    column: String,
}

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}");
        match field.name() {
            "message" => self.message = value,
            "table" => self.table = value,
            "column" => self.column = value,
            _ => {}
        }
    }
}

impl Subscriber for Warnings {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() <= Level::WARN {
            let mut message = Message::default();
            event.record(&mut message);
            self.0.lock().unwrap().push(message.message);
            self.1.lock().unwrap().push((message.table, message.column));
        }
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Run `check_schema` and return the warnings it logged.
async fn warnings_of(repo: &Repo) -> Vec<String> {
    let w = Warnings::default();
    let _guard = tracing::subscriber::set_default(w.clone());
    repo.check_schema()
        .await
        .expect("nullability drift is a warning under strict_nullability(false)");
    w.0.lock().unwrap().clone()
}

/// Run `sync_schema` then `check_schema` on one repo (the boot sequence) and return the
/// warnings and their structured fields.
async fn boot_warnings(repo: &Repo) -> (Vec<String>, Vec<(String, String)>) {
    let w = Warnings::default();
    let _guard = tracing::subscriber::set_default(w.clone());
    repo.sync_schema().await.expect("sync");
    repo.check_schema().await.expect("check");
    (w.0.lock().unwrap().clone(), w.1.lock().unwrap().clone())
}

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.expect("connection");
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The warn-only repos: the drift cases below read the warning text.
async fn connect_req(url: &str) -> Repo {
    Repo::builder()
        .register::<NdReq>()
        .strict_nullability(false)
        .connect(url)
        .await
        .expect("connect")
}

async fn connect_opt(url: &str) -> Repo {
    Repo::builder()
        .register::<NdOpt>()
        .strict_nullability(false)
        .connect(url)
        .await
        .expect("connect")
}

async fn strict_req(url: &str) -> Repo {
    Repo::builder()
        .register::<NdReq>()
        .connect(url)
        .await
        .expect("connect")
}

async fn strict_opt(url: &str) -> Repo {
    Repo::builder()
        .register::<NdOpt>()
        .connect(url)
        .await
        .expect("connect")
}

fn nullability(seen: &[String]) -> Vec<&String> {
    seen.iter().filter(|m| m.contains("nd_posts.")).collect()
}

/// `url` names a database the cases may create and drop `nd_posts` in. `pg` selects the
/// PostgreSQL expectations (a generated `ALTER COLUMN`) over SQLite's review note.
pub async fn cases(url: &str, pg: bool) {
    let req = connect_req(url).await;
    let opt = connect_opt(url).await;
    let reset = || async { run(&req, "DROP TABLE IF EXISTS nd_posts").await };

    // 1. Fresh databases are clean in both directions: no warning, empty diff.
    for fresh_with_req in [true, false] {
        reset().await;
        let repo = if fresh_with_req { &req } else { &opt };
        repo.sync_schema().await.expect("sync");
        let seen = warnings_of(repo).await;
        assert!(nullability(&seen).is_empty(), "false positive: {seen:?}");
        assert!(migrations::diff(repo).await.unwrap().is_empty());
    }

    // 1b. A database built by `db diff` + `db migrate` is clean too.
    for repo in [&req, &opt] {
        reset().await;
        let dir = onrush_test::unique_temp_dir("orm-nullability-migrations");
        let plan = migrations::diff(repo).await.unwrap();
        migrations::write_migration(&dir, "create_nd_posts", &plan).unwrap();
        migrations::migrate(repo, &dir).await.unwrap();
        let seen = warnings_of(repo).await;
        assert!(nullability(&seen).is_empty(), "false positive: {seen:?}");
        assert!(migrations::diff(repo).await.unwrap().is_empty());
        run(repo, "DROP TABLE IF EXISTS schema_migrations").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. T -> Option<T>: the table says NOT NULL, the model now allows NULL.
    reset().await;
    req.sync_schema().await.expect("sync");
    let seen = warnings_of(&opt).await;
    let hits = nullability(&seen);
    assert_eq!(hits.len(), 1, "one warning for subtitle: {seen:?}");
    assert!(
        hits[0]
            .contains("nd_posts.subtitle is NOT NULL in the database but Option<_> in the model"),
        "{}",
        hits[0]
    );
    assert_eq!(
        hits[0].contains("`rush db diff` plans it"),
        pg,
        "PostgreSQL hint plans it, SQLite's says rebuild: {}",
        hits[0]
    );
    assert_eq!(
        hits[0].contains("needs rebuilding"),
        !pg,
        "SQLite hint says rebuild: {}",
        hits[0]
    );
    let plan = migrations::diff(&opt).await.unwrap();
    assert_eq!(plan.tables.len(), 1);
    let sql = plan.to_sql();
    let notes: Vec<&str> = sql
        .lines()
        .filter(|l| l.starts_with("-- review:"))
        .collect();
    if pg {
        assert!(notes.is_empty(), "DROP NOT NULL needs no note: {sql}");
        assert_eq!(
            plan.summary(),
            "  nd_posts: 1 nullability change",
            "{}",
            plan.summary()
        );
    } else {
        assert_eq!(
            notes,
            [
                "-- review: `nd_posts.subtitle` is NOT NULL in the database but nullable in the model.",
                "-- review: SQLite cannot alter a column's NULL-ability, so the plan rebuilds the table (see the rebuild above).",
            ],
            "{sql}"
        );
    }
    if pg {
        assert!(
            sql.contains("ALTER TABLE \"nd_posts\" ALTER COLUMN \"subtitle\" DROP NOT NULL;"),
            "{sql}"
        );
        // Applying it closes the loop, and the down file restores the constraint.
        let down = plan.to_down_sql();
        assert!(
            down.contains("ALTER TABLE \"nd_posts\" ALTER COLUMN \"subtitle\" SET NOT NULL;"),
            "{down}"
        );
        assert!(
            down.contains("-- review: restoring NOT NULL on `nd_posts.subtitle` fails"),
            "the down's SET NOT NULL warns: {down}"
        );
        for stmt in &plan.tables[0].statements {
            run(&opt, stmt).await;
        }
        assert!(migrations::diff(&opt).await.unwrap().is_empty());
        assert!(nullability(&warnings_of(&opt).await).is_empty());
    } else {
        assert!(plan.tables[0].statements.is_empty(), "{sql}");
        assert!(sql.contains("-- review:"), "{sql}");
        assert!(sql.contains("nd_posts.subtitle"), "{sql}");
        // R4-2: a real rebuild, not notes only. A column that allows NULL needs no backfill.
        assert!(plan.runs_outside_transaction(), "{sql}");
        assert!(sql.contains("CREATE TABLE \"nd_posts__rush_new\""), "{sql}");
        assert!(!sql.contains("-- UPDATE"), "{sql}");
    }

    // 3. Option<T> -> T: the table allows NULL, the model now requires a value.
    reset().await;
    opt.sync_schema().await.expect("sync");
    let seen = warnings_of(&req).await;
    let hits = nullability(&seen);
    assert_eq!(hits.len(), 1, "one warning for subtitle: {seen:?}");
    assert!(
        hits[0].contains(
            "nd_posts.subtitle is nullable in the database but not Option<_> in the model"
        ),
        "{}",
        hits[0]
    );
    let plan = migrations::diff(&req).await.unwrap();
    assert_eq!(plan.tables.len(), 1);
    let sql = plan.to_sql();
    let notes: Vec<&str> = sql
        .lines()
        .filter(|l| l.starts_with("-- review:"))
        .collect();
    if pg {
        assert_eq!(
            notes,
            [
                "-- review: `nd_posts.subtitle` becomes NOT NULL, which fails while any row holds NULL there.",
                "-- review: Backfill those rows first, e.g. UPDATE the NULLs to a default value.",
            ],
            "{sql}"
        );
        assert!(
            sql.contains("ALTER TABLE \"nd_posts\" ALTER COLUMN \"subtitle\" SET NOT NULL;"),
            "{sql}"
        );
        assert_eq!(
            plan.summary(),
            "  nd_posts: 1 nullability change (+ review notes)"
        );
        let down = plan.to_down_sql();
        assert!(
            down.contains("ALTER TABLE \"nd_posts\" ALTER COLUMN \"subtitle\" DROP NOT NULL;"),
            "{down}"
        );

        // A NULL row makes the planned SET NOT NULL fail, as the review note warns.
        run(
            &req,
            "INSERT INTO nd_posts (id, title, subtitle) VALUES (gen_random_uuid(), 't', NULL)",
        )
        .await;
        let mut conn = req.db().connection().await.expect("connection");
        let err = toasty::sql::statement(plan.tables[0].statements[0].clone())
            .exec(&mut conn)
            .await
            .expect_err("SET NOT NULL must fail while a row holds NULL");
        assert!(
            err.to_string().contains("null values"),
            "the error the note warns about: {err}"
        );
        drop(conn);
        assert!(
            !migrations::diff(&req).await.unwrap().is_empty(),
            "still drifted"
        );

        // Backfilled, the planned statement applies and the drift disappears.
        run(
            &req,
            "UPDATE nd_posts SET subtitle = '' WHERE subtitle IS NULL",
        )
        .await;
        for stmt in &plan.tables[0].statements {
            run(&req, stmt).await;
        }
        assert!(migrations::diff(&req).await.unwrap().is_empty());
        let fresh = connect_req(url).await;
        assert!(nullability(&warnings_of(&fresh).await).is_empty());
    } else {
        assert_eq!(
            notes,
            [
                "-- review: `nd_posts.subtitle` becomes NOT NULL. The copy below fails while a row holds NULL there. Backfill first: uncomment this and replace <value>.",
                "-- review: `nd_posts.subtitle` is nullable in the database but NOT NULL in the model.",
                "-- review: SQLite cannot alter a column's NULL-ability, so the plan rebuilds the table (see the rebuild above).",
                "-- review: Rows that hold NULL there must be backfilled first: see the UPDATE at the start of the rebuild.",
            ],
            "{sql}"
        );
        assert!(plan.tables[0].statements.is_empty(), "{sql}");
        assert!(plan.runs_outside_transaction(), "{sql}");
        assert!(
            sql.contains(
                "-- UPDATE \"nd_posts\" SET \"subtitle\" = <value> WHERE \"subtitle\" IS NULL;"
            ),
            "{sql}"
        );
        assert_eq!(
            plan.summary(),
            "  nd_posts: table rebuild (keys, NULL-ability) (+ review notes)"
        );
    }

    // 3b. Strict (the default): the same drift is a boot error from both `sync_schema` and
    // `check_schema`, naming the column and the escape hatch; `strict_nullability(false)` boots.
    for db_is_req in [true, false] {
        reset().await;
        let (db_repo, strict) = if db_is_req {
            (&req, strict_opt(url).await)
        } else {
            (&opt, strict_req(url).await)
        };
        db_repo.sync_schema().await.expect("sync");
        for err in [
            strict
                .sync_schema()
                .await
                .expect_err("sync_schema must fail"),
            strict
                .check_schema()
                .await
                .expect_err("check_schema must fail"),
        ] {
            let text = err.to_string();
            assert!(text.contains("nd_posts.subtitle"), "{text}");
            assert!(text.contains("1 column"), "{text}");
            assert!(text.contains("strict_nullability(false)"), "{text}");
        }
        // The escape hatch boots the very same database.
        let lenient = if db_is_req {
            connect_opt(url).await
        } else {
            connect_req(url).await
        };
        lenient.check_schema().await.expect("lenient boots");
    }
    // A clean database passes strictly.
    reset().await;
    let strict = strict_req(url).await;
    strict.sync_schema().await.expect("clean sync");
    strict.check_schema().await.expect("clean check");

    // 4. The boot sequence (`sync_schema` then `check_schema` on one repo) warns once per
    // column, with structured table/column fields; a fresh repo (the next boot) warns again.
    reset().await;
    opt.sync_schema().await.expect("sync");
    let boot = connect_req(url).await;
    let (seen, fields) = boot_warnings(&boot).await;
    assert_eq!(
        nullability(&seen).len(),
        1,
        "warned once per boot: {seen:?}"
    );
    assert_eq!(
        fields,
        [("nd_posts".to_string(), "subtitle".to_string())],
        "structured fields"
    );
    let next_boot = connect_req(url).await;
    assert_eq!(nullability(&boot_warnings(&next_boot).await.0).len(), 1);
    reset().await;
}

/// A SQLite `PRIMARY KEY` column declared without NOT NULL reports `notnull = 0` in
/// `pragma_table_info` (an `INTEGER PRIMARY KEY` cannot hold NULL, other types can), and the
/// model's key is never `Option<_>`, so key columns are never nullability drift.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "nd_ipk"]
pub struct NdIpk {
    #[key]
    pub id: i64,
    #[rush(required)]
    pub name: String,
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "nd_bpk"]
pub struct NdBpk {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub name: String,
}

pub async fn sqlite_key_cases(url: &str) {
    let repo = Repo::builder()
        .register::<NdIpk>()
        .register::<NdBpk>()
        .strict_nullability(false)
        .connect(url)
        .await
        .expect("connect");
    for t in ["nd_ipk", "nd_bpk"] {
        run(&repo, &format!("DROP TABLE IF EXISTS {t}")).await;
    }
    run(
        &repo,
        "CREATE TABLE nd_ipk (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    )
    .await;
    run(
        &repo,
        "CREATE TABLE nd_bpk (id BLOB PRIMARY KEY, name TEXT NOT NULL)",
    )
    .await;
    let seen = warnings_of(&repo).await;
    let hits: Vec<_> = seen
        .iter()
        .filter(|m| m.contains("nd_ipk.") || m.contains("nd_bpk."))
        .collect();
    assert!(hits.is_empty(), "key column false positive: {hits:?}");
    let plan = migrations::diff(&repo).await.unwrap();
    // The tables were made by hand, with no `sync_schema`: the plan may create the tables of
    // the extensions that this binary links, and nothing else.
    let extensions: Vec<&str> = onrush_orm::framework_tables()
        .iter()
        .map(|t| t.name)
        .collect();
    assert!(
        plan.tables
            .iter()
            .all(|t| extensions.contains(&t.table.as_str())),
        "{}",
        plan.to_sql()
    );
}
