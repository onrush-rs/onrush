//! Model-derived migrations, end to end against drifted on-disk SQLite databases:
//! diff planning (ADD COLUMN types + defaults, CREATE TABLE, CREATE UNIQUE INDEX
//! for `#[unique]` added to an existing table, commented drops), write + apply +
//! record, idempotency, status, mid-file failure handling, the NOT NULL backfill
//! on tables with existing rows, and the loop closing with `check_schema()` after
//! `migrate()`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[path = "common/migration_uuid_cases.rs"]
mod migration_uuid_cases;

#[path = "common/migration_decimal_cases.rs"]
mod migration_decimal_cases;

#[path = "common/migration_default_cases.rs"]
mod migration_default_cases;

#[path = "common/migrate_lock_cases.rs"]
mod migrate_lock_cases;

#[path = "common/checksum_cases.rs"]
mod checksum_cases;

#[path = "common/i64_subject_cases.rs"]
mod i64_subject_cases;

use onrush_orm::migrations::{self, MigrationPlan, MigrationStatus};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Shorthand for an expected [`MigrationStatus`] row.
fn st(version: &str, applied: bool, has_down: bool) -> MigrationStatus {
    MigrationStatus {
        version: version.to_string(),
        applied,
        has_down,
        modified: false,
    }
}

/// Whether `table` exists, probed through the live SQLite catalog.
async fn table_exists(repo: &Repo, table: &str) -> bool {
    let mut conn = repo.db().connection().await.unwrap();
    let rows = toasty::sql::query(format!(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '{table}'"
    ))
    .column_types([toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .unwrap();
    !rows.is_empty()
}

/// A scratch on-disk SQLite database + migrations directory, removed on drop.
struct Scratch {
    db: PathBuf,
    dir: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let base = onrush_test::unique_temp_dir(&format!("orm-migrations-{tag}"));
        std::fs::create_dir_all(&base).unwrap();
        Scratch {
            db: base.join("app.sqlite"),
            dir: base.join("migrations"),
        }
    }

    fn url(&self) -> String {
        format!("sqlite:{}", self.db.display())
    }

    fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.db.parent().unwrap());
    }
}

/// The same logical model in two versions — exactly what happens when an app's
/// model evolves between runs against a persistent database. v2 gained one column
/// of every scalar kind (plus a nullable one).
mod v1 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Gadget {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
    }
}

mod v2 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Gadget {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        #[rush(required)]
        pub subtitle: String,
        pub hits: i64,
        pub rating: f64,
        pub enabled: bool,
        pub note: Option<String>,
    }
}

/// The same logical model in two versions: v2 gained `#[unique]` on an existing
/// column, so the differ must plan a CREATE UNIQUE INDEX for the existing table.
mod loose {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Sensor {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub serial: String,
    }
}

mod uniq {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Sensor {
        #[key]
        #[auto]
        pub id: Uuid,
        #[unique]
        #[rush(required)]
        pub serial: String,
    }
}

/// A second model that exists only in code — its table is never synced, so the
/// differ must plan a CREATE TABLE (with the `#[unique]` index).
#[derive(Clone, toasty::Model, Resource)]
struct MigWidget {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    slug: String,
    #[rush(required)]
    name: String,
}

async fn boot_v1(url: &str) -> Repo {
    let repo = Repo::builder()
        .register::<v1::Gadget>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn connect_v2(url: &str) -> Repo {
    // Deliberately no sync_schema: the table already exists in v1 shape.
    Repo::builder()
        .register::<v2::Gadget>()
        .connect(url)
        .await
        .unwrap()
}

fn all_statements(plan: &MigrationPlan) -> Vec<&str> {
    plan.tables
        .iter()
        .flat_map(|t| t.statements.iter().map(String::as_str))
        .collect()
}

// --- diff planning -----------------------------------------------------------------

#[tokio::test]
async fn diff_plans_add_columns_with_types_and_defaults() {
    let scratch = Scratch::new("diff-adds");
    boot_v1(&scratch.url()).await;

    let repo = connect_v2(&scratch.url()).await;
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(!plan.is_empty());
    assert_eq!(plan.tables.len(), 1);
    assert_eq!(plan.tables[0].table, "gadgets");
    // No drops, but each NOT NULL column that got a zero fill says so (`note` is nullable).
    assert!(
        plan.tables[0]
            .review
            .iter()
            .all(|l| l.starts_with("-- review: backfill:")),
        "no drops expected: {:?}",
        plan.tables[0].review
    );
    let notes = migrations::backfill_notes(&plan);
    assert_eq!(notes.len(), 4, "{notes:?}");
    assert!(
        notes
            .iter()
            .any(|n| n.contains("gadgets.enabled") && n.contains("`0`"))
    );

    let stmts = all_statements(&plan);
    // One ADD COLUMN per missing column, with the right SQLite type and a
    // type-appropriate NOT NULL DEFAULT backfill; the Option<String> column is
    // added nullable, with no default.
    assert!(
        stmts.contains(&"ALTER TABLE \"gadgets\" ADD COLUMN \"subtitle\" TEXT NOT NULL DEFAULT ''")
    );
    assert!(
        stmts.contains(&"ALTER TABLE \"gadgets\" ADD COLUMN \"hits\" INTEGER NOT NULL DEFAULT 0")
    );
    assert!(
        stmts.contains(&"ALTER TABLE \"gadgets\" ADD COLUMN \"rating\" REAL NOT NULL DEFAULT 0.0")
    );
    assert!(
        stmts
            .contains(&"ALTER TABLE \"gadgets\" ADD COLUMN \"enabled\" BOOLEAN NOT NULL DEFAULT 0")
    );
    assert!(stmts.contains(&"ALTER TABLE \"gadgets\" ADD COLUMN \"note\" TEXT"));
    assert_eq!(stmts.len(), 5);

    // The unchanged column is not re-added.
    assert!(!plan.to_sql().contains("\"title\""));
}

#[tokio::test]
async fn diff_plans_create_table_for_missing_table() {
    // The key-type-independent assertions (table, NOT NULL scalars, the `#[unique]` index)
    // run over a uuid key, which SQLite accepts.
    let scratch = Scratch::new("diff-create");
    i64_subject_cases::diff_plans_create_table_for_missing_table_uuid(
        &scratch.url(),
        false,
        "\"id\" BLOB NOT NULL",
    )
    .await;
}

#[tokio::test]
async fn diff_create_table_for_an_auto_i64_key_on_sqlite() {
    let scratch = Scratch::new("diff-create-i64");
    i64_subject_cases::diff_plans_create_table_for_missing_table(
        &scratch.url(),
        false,
        "\"id\" INTEGER NOT NULL",
    )
    .await;
}

#[tokio::test]
async fn unique_added_to_an_existing_table_diffs_migrates_and_enforces() {
    let scratch = Scratch::new("index-drift");
    // Boot the loose model: the table exists without the index, with rows that
    // the CREATE UNIQUE INDEX must survive (distinct serials).
    {
        let repo = Repo::builder()
            .register::<loose::Sensor>()
            .connect(&scratch.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        for serial in ["alpha", "beta"] {
            repo.create::<loose::Sensor>(&params(&[("serial", serial)]))
                .await
                .unwrap();
        }
    }

    // The model gained `#[unique] serial`. Deliberately no sync_schema: the
    // drift must be loud on its own.
    let repo = Repo::builder()
        .register::<uniq::Sensor>()
        .connect(&scratch.url())
        .await
        .unwrap();
    let drift = repo.check_schema().await.unwrap_err();
    assert!(
        drift.to_string().contains("index_sensors_by_serial"),
        "{drift}"
    );

    // The differ plans exactly the missing index — no column churn.
    let plan = migrations::diff(&repo).await.unwrap();
    assert_eq!(plan.tables.len(), 1);
    assert_eq!(plan.tables[0].table, "sensors");
    assert!(plan.tables[0].review.is_empty(), "no drops expected");
    assert_eq!(
        all_statements(&plan),
        vec!["CREATE UNIQUE INDEX \"index_sensors_by_serial\" ON \"sensors\" (\"serial\")"]
    );
    assert!(plan.summary().contains("1 index add"), "{}", plan.summary());

    // The down file reverses it cleanly with a DROP INDEX.
    let path = migrations::write_migration(scratch.dir(), "unique_serial", &plan).unwrap();
    let down = std::fs::read_to_string(path.with_extension("down.sql")).unwrap();
    assert!(
        down.contains("DROP INDEX \"index_sensors_by_serial\";"),
        "{down}"
    );
    assert!(!down.contains("-- irreversible:"), "{down}");

    // Apply: the loop closes — the check passes, the differ is quiet, and the
    // uniqueness is really enforced now (this used to insert silently).
    migrations::migrate(&repo, scratch.dir()).await.unwrap();
    repo.check_schema().await.unwrap();
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    let err = repo
        .create::<uniq::Sensor>(&params(&[("serial", "alpha")]))
        .await
        .unwrap_err();
    // Enforced — and surfaced as the field-keyed validation error (Sensor's one
    // single-column identity makes the duplicate unambiguous).
    assert!(
        matches!(&err, onrush_orm::Error::Validation(e) if e.get("serial").is_some()),
        "{err}"
    );

    // Roll back: the index drops, the data stays, and the drift is loud again.
    let report = migrations::rollback(&repo, scratch.dir(), 1).await.unwrap();
    assert_eq!(report.rolled_back.len(), 1);
    assert!(repo.check_schema().await.is_err());
    assert_eq!(repo.count::<uniq::Sensor>().await.unwrap(), 2);
}

#[tokio::test]
async fn column_only_in_db_yields_commented_drop_only() {
    let scratch = Scratch::new("diff-drop");
    // Boot the *wide* model first, then diff against the narrow one: the database
    // now has columns no model declares.
    {
        let repo = Repo::builder()
            .register::<v2::Gadget>()
            .connect(&scratch.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
    }

    let repo = Repo::builder()
        .register::<v1::Gadget>()
        .connect(&scratch.url())
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(
        !plan.is_empty(),
        "review findings still surface in the plan"
    );
    assert_eq!(plan.tables.len(), 1);
    let changes = &plan.tables[0];
    assert!(
        changes.statements.is_empty(),
        "destructive changes must never be executable: {:?}",
        changes.statements
    );

    let review = changes.review.join("\n");
    // Commented-out DROPs with the review note, naming the rename caveat.
    assert!(
        review.contains("-- ALTER TABLE \"gadgets\" DROP COLUMN \"subtitle\";"),
        "{review}"
    );
    assert!(review.contains("-- review:"), "{review}");
    assert!(review.contains("rename"), "{review}");
    // Every line is a comment — applying the file as-is must be a no-op.
    assert!(review.lines().all(|l| l.starts_with("--")), "{review}");

    // And indeed: write + migrate executes nothing and records the version.
    let path = migrations::write_migration(scratch.dir(), "review_drops", &plan).unwrap();
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(report.applied.len(), 1);
    let version = path.file_stem().unwrap().to_str().unwrap().to_string();
    assert_eq!(report.applied[0], version);
    // The flagged column is still there (nothing was dropped).
    let plan_after = migrations::diff(&repo).await.unwrap();
    assert!(plan_after.to_sql().contains("DROP COLUMN \"subtitle\""));
}

#[tokio::test]
async fn diff_is_empty_when_schema_matches() {
    let scratch = Scratch::new("diff-clean");
    let repo = boot_v1(&scratch.url()).await;
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(plan.is_empty());
    // …and write_migration refuses to write it.
    let err = migrations::write_migration(scratch.dir(), "noop", &plan).unwrap_err();
    assert!(err.to_string().contains("up to date"), "{err}");
}

// --- write + migrate + status --------------------------------------------------------

#[tokio::test]
async fn write_migration_then_migrate_applies_records_and_closes_the_loop() {
    let scratch = Scratch::new("apply");
    // Seed a row through the v1 model so the NOT NULL adds must backfill.
    let seeded = {
        let repo = boot_v1(&scratch.url()).await;
        repo.create::<v1::Gadget>(&params(&[("title", "hello")]))
            .await
            .unwrap()
            .id
    };

    let repo = connect_v2(&scratch.url()).await;
    // Drift is loud before the migration…
    let drift = repo.check_schema().await.unwrap_err();
    assert!(drift.to_string().contains("subtitle"), "{drift}");

    let plan = migrations::diff(&repo).await.unwrap();
    let path = migrations::write_migration(scratch.dir(), "widen_gadgets", &plan).unwrap();
    let version = path.file_stem().unwrap().to_str().unwrap().to_string();
    assert!(version.ends_with("_widen_gadgets"));
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("generated by onrush"), "{written}");
    assert!(written.contains("ADD COLUMN \"subtitle\""), "{written}");

    // status before: pending, with its generated down file in place.
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st(&version, false, true)]);

    // Apply.
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(report.applied, vec![version.clone()]);
    assert_eq!(report.previously_applied, 0);

    // …the version is recorded, status flips…
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st(&version, true, true)]);

    // …re-running is a no-op…
    let again = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert!(again.applied.is_empty());
    assert_eq!(again.previously_applied, 1);

    // …the loop closes: the boot pre-flight passes now…
    repo.check_schema().await.unwrap();
    let plan_after = migrations::diff(&repo).await.unwrap();
    assert!(plan_after.is_empty());

    // …and the EXISTING row was backfilled with the type-appropriate defaults.
    let gadget: v2::Gadget = repo.fetch_or_404::<v2::Gadget>(seeded).await.unwrap();
    assert_eq!(gadget.title, "hello");
    assert_eq!(gadget.subtitle, "");
    assert_eq!(gadget.hits, 0);
    assert_eq!(gadget.rating, 0.0);
    assert!(!gadget.enabled);
    assert_eq!(gadget.note, None);

    // New writes through the widened model work too.
    let created: v2::Gadget = repo
        .create::<v2::Gadget>(&params(&[
            ("title", "t2"),
            ("subtitle", "s2"),
            ("hits", "7"),
            ("rating", "2.5"),
            ("enabled", "true"),
        ]))
        .await
        .unwrap();
    assert_eq!(created.subtitle, "s2");
}

#[tokio::test]
async fn migrate_failure_mid_file_names_file_and_statement_and_records_nothing() {
    let scratch = Scratch::new("fail");
    let repo = boot_v1(&scratch.url()).await;

    std::fs::create_dir_all(scratch.dir()).unwrap();
    let file = scratch.dir().join("20990101000000_broken.sql");
    std::fs::write(
        &file,
        "CREATE TABLE mf_one (x TEXT);\nCREATE TABEL broken (x TEXT);\n",
    )
    .unwrap();

    let err = migrations::migrate(&repo, scratch.dir()).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("20990101000000_broken.sql"), "{msg}");
    assert!(msg.contains("CREATE TABEL broken"), "{msg}");
    assert!(msg.contains("not recorded"), "{msg}");

    // The version was not recorded…
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st("20990101000000_broken", false, false)]);

    // …and the file's earlier statement was rolled back with the transaction.
    let mut conn = repo.db().connection().await.unwrap();
    let rows = toasty::sql::query(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'mf_one'",
    )
    .column_types([toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .unwrap();
    assert!(rows.is_empty(), "the partial file must not persist");
    drop(conn);

    // Fixing the file lets the same version apply cleanly.
    std::fs::write(&file, "CREATE TABLE mf_one (x TEXT);\n").unwrap();
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(report.applied, vec!["20990101000000_broken".to_string()]);
}

#[tokio::test]
async fn migrate_and_status_tolerate_zero_registered_models() {
    // The standalone `rush db migrate|status` path: a model-less repo.
    let scratch = Scratch::new("modelless");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();

    // No migrations directory at all → empty status, no-op migrate.
    assert!(
        migrations::status(&repo, scratch.dir())
            .await
            .unwrap()
            .is_empty()
    );
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert!(report.applied.is_empty());

    // A hand-written migration still applies and records.
    std::fs::create_dir_all(scratch.dir()).unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_hand.sql"),
        "CREATE TABLE hand_made (x TEXT NOT NULL DEFAULT '');\n",
    )
    .unwrap();
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(report.applied, vec!["20990101000001_hand".to_string()]);
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st("20990101000001_hand", true, false)]);
}

#[tokio::test]
async fn migrations_apply_in_lexicographic_order() {
    let scratch = Scratch::new("order");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    std::fs::create_dir_all(scratch.dir()).unwrap();
    // The second file depends on the first — order matters.
    std::fs::write(
        scratch.dir().join("20990101000002_add_col.sql"),
        "ALTER TABLE ordered ADD COLUMN y TEXT;\n",
    )
    .unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_create.sql"),
        "CREATE TABLE ordered (x TEXT);\n",
    )
    .unwrap();
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(
        report.applied,
        vec![
            "20990101000001_create".to_string(),
            "20990101000002_add_col".to_string()
        ]
    );
}

// --- paired down files ------------------------------------------------------------

#[tokio::test]
async fn write_migration_pairs_add_columns_with_reversed_drops() {
    let scratch = Scratch::new("down-adds");
    boot_v1(&scratch.url()).await;

    let repo = connect_v2(&scratch.url()).await;
    let plan = migrations::diff(&repo).await.unwrap();
    let path = migrations::write_migration(scratch.dir(), "widen", &plan).unwrap();

    let down_path = path.with_extension("down.sql");
    let down = std::fs::read_to_string(&down_path).unwrap();
    // The rollback payload: one DROP COLUMN per generated ADD COLUMN, in reverse
    // order (`note` was added last, so it drops first), and nothing irreversible.
    let pos = |needle: &str| {
        down.find(needle)
            .unwrap_or_else(|| panic!("{needle}\n{down}"))
    };
    assert!(
        pos("ALTER TABLE \"gadgets\" DROP COLUMN \"note\";")
            < pos("ALTER TABLE \"gadgets\" DROP COLUMN \"subtitle\";"),
        "{down}"
    );
    for column in ["subtitle", "hits", "rating", "enabled", "note"] {
        assert!(
            down.contains(&format!(
                "ALTER TABLE \"gadgets\" DROP COLUMN \"{column}\";"
            )),
            "{down}"
        );
    }
    assert!(!down.contains("-- irreversible:"), "{down}");
    // The header explains what the file is for and warns about data loss.
    assert!(down.contains("rush db rollback"), "{down}");
    assert!(down.contains("lost"), "{down}");
}

#[tokio::test]
async fn write_migration_pairs_create_table_with_drop_table() {
    let scratch = Scratch::new("down-create");
    boot_v1(&scratch.url()).await;

    let repo = Repo::builder()
        .register::<v1::Gadget>()
        .register::<MigWidget>()
        .connect(&scratch.url())
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let path = migrations::write_migration(scratch.dir(), "create_widgets", &plan).unwrap();

    let down = std::fs::read_to_string(path.with_extension("down.sql")).unwrap();
    // One DROP TABLE reverses the CREATE TABLE and its #[unique] index.
    assert!(down.contains("DROP TABLE \"mig_widgets\";"), "{down}");
    assert!(!down.contains("DROP INDEX"), "{down}");
    assert!(!down.contains("-- irreversible:"), "{down}");
}

// --- rollback ----------------------------------------------------------------------

#[tokio::test]
async fn rollback_undoes_the_newest_version_and_remigrate_works() {
    let scratch = Scratch::new("rollback-happy");
    {
        let repo = boot_v1(&scratch.url()).await;
        repo.create::<v1::Gadget>(&params(&[("title", "keepme")]))
            .await
            .unwrap();
    }

    let repo = connect_v2(&scratch.url()).await;
    let plan = migrations::diff(&repo).await.unwrap();
    let path = migrations::write_migration(scratch.dir(), "widen", &plan).unwrap();
    let version = path.file_stem().unwrap().to_str().unwrap().to_string();
    migrations::migrate(&repo, scratch.dir()).await.unwrap();
    repo.check_schema().await.unwrap();

    // Roll back: the down file's DROP COLUMNs run (SQLite ≥ 3.35 supports
    // DROP COLUMN; the bundled rusqlite ships far newer) and the ledger row goes.
    let report = migrations::rollback(&repo, scratch.dir(), 1).await.unwrap();
    assert_eq!(report.rolled_back, vec![version.clone()]);

    // The ledger row is gone — the version is pending again…
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st(&version, false, true)]);
    // …the schema really lost the columns (the v2 self-check fails again, naming
    // one of them, and the differ re-plans the adds)…
    let drift = repo.check_schema().await.unwrap_err();
    assert!(drift.to_string().contains("subtitle"), "{drift}");
    assert!(!migrations::diff(&repo).await.unwrap().is_empty());
    // …and the data the up migration didn't touch survived the round trip.
    let mut conn = repo.db().connection().await.unwrap();
    let rows = toasty::sql::query("SELECT title FROM gadgets")
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    drop(conn);

    // Re-migrate: the same file applies cleanly again and the loop closes.
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(report.applied, vec![version]);
    repo.check_schema().await.unwrap();
}

#[tokio::test]
async fn rollback_two_walks_the_ledger_newest_first() {
    let scratch = Scratch::new("rollback-two");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    std::fs::create_dir_all(scratch.dir()).unwrap();
    let write = |name: &str, text: &str| {
        std::fs::write(scratch.dir().join(name), text).unwrap();
    };
    write(
        "20990101000001_create.sql",
        "CREATE TABLE rb_two (x TEXT);\n",
    );
    write("20990101000001_create.down.sql", "DROP TABLE rb_two;\n");
    write(
        "20990101000002_add.sql",
        "ALTER TABLE rb_two ADD COLUMN y TEXT;\n",
    );
    write(
        "20990101000002_add.down.sql",
        "ALTER TABLE rb_two DROP COLUMN y;\n",
    );
    migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert!(table_exists(&repo, "rb_two").await);

    // n=2 undoes both, newest first — the column drop must precede the table drop.
    let report = migrations::rollback(&repo, scratch.dir(), 2).await.unwrap();
    assert_eq!(
        report.rolled_back,
        vec![
            "20990101000002_add".to_string(),
            "20990101000001_create".to_string()
        ]
    );
    assert!(!table_exists(&repo, "rb_two").await);
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(
        status,
        vec![
            st("20990101000001_create", false, true),
            st("20990101000002_add", false, true),
        ]
    );

    // The files are intact, so migrating forward again just works.
    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(report.applied.len(), 2);
    assert!(table_exists(&repo, "rb_two").await);
}

#[tokio::test]
async fn rollback_refuses_a_missing_down_file_before_touching_anything() {
    let scratch = Scratch::new("rollback-missing");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    std::fs::create_dir_all(scratch.dir()).unwrap();
    // The older version has no down file; the newer one does.
    std::fs::write(
        scratch.dir().join("20990101000001_old.sql"),
        "CREATE TABLE rb_old (x TEXT);\n",
    )
    .unwrap();
    std::fs::write(
        scratch.dir().join("20990101000002_new.sql"),
        "CREATE TABLE rb_new (x TEXT);\n",
    )
    .unwrap();
    std::fs::write(
        scratch.dir().join("20990101000002_new.down.sql"),
        "DROP TABLE rb_new;\n",
    )
    .unwrap();
    migrations::migrate(&repo, scratch.dir()).await.unwrap();

    // The batch is validated up front: version 2 has a payload, but version 1
    // doesn't, so a 2-step rollback refuses with NOTHING undone — not even the
    // newest version.
    let err = migrations::rollback(&repo, scratch.dir(), 2)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("20990101000001_old"), "{err}");
    assert!(err.contains("no down file"), "{err}");
    assert!(err.contains("nothing was rolled back"), "{err}");
    assert!(table_exists(&repo, "rb_new").await);
    assert!(table_exists(&repo, "rb_old").await);
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(
        status,
        vec![
            st("20990101000001_old", true, false),
            st("20990101000002_new", true, true),
        ]
    );

    // A 1-step rollback only targets the newest version, which is reversible.
    let report = migrations::rollback(&repo, scratch.dir(), 1).await.unwrap();
    assert_eq!(report.rolled_back, vec!["20990101000002_new".to_string()]);
    assert!(!table_exists(&repo, "rb_new").await);
}

#[tokio::test]
async fn rollback_refuses_an_irreversible_marked_down_file() {
    let scratch = Scratch::new("rollback-irreversible");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    std::fs::create_dir_all(scratch.dir()).unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_lossy.sql"),
        "CREATE TABLE rb_lossy (x TEXT);\n",
    )
    .unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_lossy.down.sql"),
        "-- irreversible: the up migration dropped data\nDROP TABLE rb_lossy;\n",
    )
    .unwrap();
    migrations::migrate(&repo, scratch.dir()).await.unwrap();

    let err = migrations::rollback(&repo, scratch.dir(), 1)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("20990101000001_lossy"), "{err}");
    assert!(err.contains("-- irreversible:"), "{err}");
    assert!(err.contains("nothing was rolled back"), "{err}");
    // Nothing ran — not even the statements after the marker.
    assert!(table_exists(&repo, "rb_lossy").await);
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st("20990101000001_lossy", true, true)]);
}

#[tokio::test]
async fn rollback_failure_mid_down_file_keeps_the_ledger_row() {
    let scratch = Scratch::new("rollback-fail");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    std::fs::create_dir_all(scratch.dir()).unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_t.sql"),
        "CREATE TABLE rf_t (x TEXT);\n",
    )
    .unwrap();
    // The down file's first statement succeeds, the second is garbage — the whole
    // file must roll back and the version must stay recorded.
    std::fs::write(
        scratch.dir().join("20990101000001_t.down.sql"),
        "CREATE TABLE rf_marker (x TEXT);\nDROP TABEL rf_t;\n",
    )
    .unwrap();
    migrations::migrate(&repo, scratch.dir()).await.unwrap();

    let err = migrations::rollback(&repo, scratch.dir(), 1)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("20990101000001_t.down.sql"), "{err}");
    assert!(err.contains("DROP TABEL rf_t"), "{err}");
    assert!(err.contains("still recorded"), "{err}");

    // The down file's earlier statement was rolled back with the transaction…
    assert!(!table_exists(&repo, "rf_marker").await);
    // …the migrated schema is untouched, and the ledger row survives.
    assert!(table_exists(&repo, "rf_t").await);
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(status, vec![st("20990101000001_t", true, true)]);
}

#[tokio::test]
async fn rollback_with_nothing_applied_is_an_empty_report() {
    let scratch = Scratch::new("rollback-empty");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    // No ledger at all (rollback must not create it) and steps beyond the ledger
    // are clamped to what's actually applied.
    let report = migrations::rollback(&repo, scratch.dir(), 1).await.unwrap();
    assert!(report.rolled_back.is_empty());
    assert!(!table_exists(&repo, "schema_migrations").await);

    std::fs::create_dir_all(scratch.dir()).unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_only.sql"),
        "CREATE TABLE rb_only (x TEXT);\n",
    )
    .unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_only.down.sql"),
        "DROP TABLE rb_only;\n",
    )
    .unwrap();
    migrations::migrate(&repo, scratch.dir()).await.unwrap();
    let report = migrations::rollback(&repo, scratch.dir(), 5).await.unwrap();
    assert_eq!(report.rolled_back, vec!["20990101000001_only".to_string()]);
}

#[tokio::test]
async fn migrate_and_status_never_treat_down_files_as_migrations() {
    let scratch = Scratch::new("down-ignored");
    let repo = Repo::builder().connect(&scratch.url()).await.unwrap();
    std::fs::create_dir_all(scratch.dir()).unwrap();
    std::fs::write(
        scratch.dir().join("20990101000001_a.sql"),
        "CREATE TABLE di_a (x TEXT);\n",
    )
    .unwrap();
    // Deliberately invalid SQL: if migrate ever executed a down file, this run
    // would fail loudly.
    std::fs::write(
        scratch.dir().join("20990101000001_a.down.sql"),
        "THIS IS NOT SQL;\n",
    )
    .unwrap();
    std::fs::write(
        scratch.dir().join("20990101000002_b.sql"),
        "CREATE TABLE di_b (x TEXT);\n",
    )
    .unwrap();

    let report = migrations::migrate(&repo, scratch.dir()).await.unwrap();
    assert_eq!(
        report.applied,
        vec![
            "20990101000001_a".to_string(),
            "20990101000002_b".to_string()
        ]
    );

    // status: two entries (no `.down` row of its own), with the marker data.
    let status = migrations::status(&repo, scratch.dir()).await.unwrap();
    assert_eq!(
        status,
        vec![
            st("20990101000001_a", true, true),
            st("20990101000002_b", true, false),
        ]
    );
}

// --- the main() hook -----------------------------------------------------------------

#[tokio::test]
async fn maybe_run_cli_returns_none_without_db_args() {
    // The test binary's arguments never start with ["db", …], so the hook must
    // decline without touching the database (a connect would be observable as a
    // created file in cwd for a default sqlite URL — but for_test() is in-memory
    // anyway; the key assertion is `None`).
    let config = onrush_core::Config::for_test();
    let result = migrations::maybe_run_cli(&config).await.unwrap();
    assert!(result.is_none());
}

// --- uuid columns (K4) --------------------------------------------------------------

#[tokio::test]
async fn diff_adds_a_nullable_uuid_column_and_refuses_a_not_null_one() {
    let scratch = Scratch::new("diff-uuid");
    migration_uuid_cases::cases(&scratch.url(), "", "BLOB").await;
}

/// R7-1: several processes that migrate one SQLite file at once. The loser waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_migrate_applies_each_file_once() {
    let scratch = Scratch::new("lock-concurrent");
    migrate_lock_cases::concurrent_migrate(&scratch.url(), scratch.dir()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn migrate_lock_is_released_on_every_path() {
    let scratch = Scratch::new("lock-released");
    migrate_lock_cases::lock_is_released(&scratch.url(), scratch.dir()).await;
}

/// A run cancelled in the middle of a slow file frees the lock file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn migrate_lock_is_released_when_cancelled_mid_run() {
    let scratch = Scratch::new("lock-cancelled");
    migrate_lock_cases::lock_is_released_when_cancelled_mid_run(
        &scratch.url(),
        scratch.dir(),
        "CREATE TABLE ml_slow AS WITH RECURSIVE c(x) AS \
         (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5000000) SELECT count(*) AS n FROM c;",
    )
    .await;
}

/// `sqlite://<absolute path>` and `sqlite:<path>` name one database, so they share one
/// lock file, next to the database file.
#[tokio::test]
async fn the_lock_file_sits_next_to_the_database_for_both_url_forms() {
    let scratch = Scratch::new("lock-file");
    std::fs::create_dir_all(scratch.dir()).unwrap();
    let lock = PathBuf::from(format!("{}-rush-migrate.lock", scratch.db.display()));
    let slashes = format!("sqlite://{}", scratch.db.display());
    for url in [scratch.url(), slashes] {
        let repo = Repo::builder().connect(&url).await.unwrap();
        migrations::migrate(&repo, scratch.dir()).await.unwrap();
        assert!(lock.exists(), "{url}: {}", lock.display());
        std::fs::remove_file(&lock).unwrap();
    }
}

#[tokio::test]
async fn diff_adds_columns_with_their_declared_defaults() {
    let scratch = Scratch::new("diff-defaults");
    migration_default_cases::cases(&scratch.url(), "", "1", "'1.50'").await;
}

#[tokio::test]
async fn diff_adds_decimal_columns_with_a_zero_default() {
    let scratch = Scratch::new("diff-decimal");
    migration_decimal_cases::cases(&scratch.url(), "", "TEXT", "'0'").await;
}

/// R9-1: an applied file that changes is flagged by `status` and refused by `migrate`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_applied_file_is_flagged_and_refused() {
    let scratch = Scratch::new("checksum-edit");
    checksum_cases::edited_applied_file(&scratch.url(), scratch.dir()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mark_applied_records_the_checksum() {
    let scratch = Scratch::new("checksum-mark");
    checksum_cases::mark_applied_records_checksum(&scratch.url(), scratch.dir()).await;
}

/// R9-1: a ledger of 0.36 (no `checksum` column) is upgraded in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_036_ledger_is_upgraded_in_place() {
    let scratch = Scratch::new("checksum-upgrade");
    checksum_cases::upgrades_a_036_ledger(&scratch.url(), scratch.dir()).await;
}

/// R9-11: a missing table in a database with a migrations ledger names the CLI commands.
/// Without a ledger it keeps the `sync_schema` advice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_table_names_the_cli_when_a_ledger_exists() {
    let scratch = Scratch::new("missing-table-ledger");
    let repo = Repo::builder()
        .register::<MigWidget>()
        .connect(&scratch.url())
        .await
        .unwrap();
    let plain = repo.check_schema().await.unwrap_err().to_string();
    assert!(plain.contains("sync_schema"), "{plain}");
    assert!(!plain.contains("rush db diff add_"), "{plain}");

    std::fs::create_dir_all(scratch.dir()).unwrap();
    std::fs::write(
        scratch.dir().join("20270301000000_other.sql"),
        "CREATE TABLE other_things (id INTEGER NOT NULL);\n",
    )
    .unwrap();
    migrations::migrate(&repo, scratch.dir()).await.unwrap();
    let managed = repo.check_schema().await.unwrap_err().to_string();
    assert!(
        managed.contains("rush db diff add_mig_widgets") && managed.contains("rush db migrate"),
        "{managed}"
    );
}
