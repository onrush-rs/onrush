//! SQLite foreign keys through migrations (R3-5, R3-B4) and the `mark-applied` shape check
//! (R3-6): a new nullable key column gets its key in `ADD COLUMN`; a table that lacks a key is
//! rebuilt by a file that runs outside the transaction of `migrate`; the runner honours
//! `-- rush:no-transaction`; `mark-applied` refuses a file that the database does not match.

use onrush_orm::migrations;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "nt_owners"]
struct Owner {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

/// The kid table before the key column existed.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nt_kids"]
struct KidV1 {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

/// The same table with a new nullable key.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nt_kids"]
struct Kid {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[index]
    owner_id: Option<Uuid>,
    #[belongs_to(key = owner_id, references = id)]
    owner: onrush_orm::BelongsTo<Option<Owner>>,
}

/// A table with a required key.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nt_things"]
struct Thing {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[index]
    owner_id: Uuid,
    #[belongs_to(key = owner_id, references = id)]
    owner: onrush_orm::BelongsTo<Owner>,
}

/// An integer key (`AUTOINCREMENT` on SQLite) and a required key to the owner.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nt_seqs"]
struct Seq {
    #[key]
    #[auto]
    id: i64,
    #[index]
    owner_id: Uuid,
    #[belongs_to(key = owner_id, references = id)]
    owner: onrush_orm::BelongsTo<Owner>,
}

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

async fn run(repo: &Repo, sql: &str) -> onrush_orm::Result<()> {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .map(|_| ())
        .map_err(onrush_orm::map_toasty_err)
}

/// The first column of every row, as the text of the value.
async fn strings(repo: &Repo, sql: &str) -> Vec<String> {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query(sql.to_string())
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            format!("{row:?}")
                .split('"')
                .nth(1)
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

async fn keys_of(repo: &Repo, table: &str) -> Vec<String> {
    strings(
        repo,
        &format!("SELECT \"from\" || '->' || \"table\" FROM pragma_foreign_key_list('{table}')"),
    )
    .await
}

async fn indexes_of(repo: &Repo, table: &str) -> Vec<String> {
    strings(
        repo,
        &format!("SELECT name FROM pragma_index_list('{table}') WHERE origin = 'c' ORDER BY name"),
    )
    .await
}

fn dir(tag: &str) -> std::path::PathBuf {
    let d = onrush_test::unique_temp_dir(tag);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// R3-5: a nullable key column that is new gets `REFERENCES … ON DELETE SET NULL` in its own
/// `ADD COLUMN`: no rebuild, a valid SQLite statement, and the key is up to date afterwards.
#[tokio::test]
async fn a_new_nullable_key_column_gets_its_key_without_a_rebuild() {
    let (url, path) = file_url("nt-add-column");
    let old = Repo::builder()
        .register::<Owner>()
        .register::<KidV1>()
        .connect(&url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    let kid = old
        .create_with(Changeset::<KidV1>::new().put(KidV1::NAME, "kept"))
        .await
        .unwrap();
    drop(old);

    let repo = Repo::builder()
        .register::<Owner>()
        .register::<Kid>()
        .connect(&url)
        .await
        .unwrap();
    // The boot check tolerates the missing column's key: the table has no column yet, so it
    // is a plain diff.
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(
        sql.contains(
            "ALTER TABLE \"nt_kids\" ADD COLUMN \"owner_id\" BLOB REFERENCES \"nt_owners\" (\"id\") ON DELETE SET NULL;"
        ),
        "{sql}"
    );
    assert!(!plan.runs_outside_transaction(), "{sql}");
    assert!(
        !sql.contains("-- review: `nt_kids.owner_id` has no FOREIGN KEY"),
        "{sql}"
    );

    let dir = dir("nt-add-column-dir");
    let written = migrations::write_migration(&dir, "add_owner", &plan).unwrap();
    assert!(
        !std::fs::read_to_string(&written)
            .unwrap()
            .starts_with(migrations::NO_TRANSACTION_MARKER)
    );
    migrations::migrate(&repo, &dir).await.unwrap();
    assert_eq!(keys_of(&repo, "nt_kids").await, ["owner_id->nt_owners"]);
    // Up to date for the next diff, and the old row is still there.
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    repo.check_schema().await.unwrap();
    assert!(repo.fetch::<Kid>(kid.id).await.unwrap().is_some());
    // The key works: SET NULL on delete of the owner, a dangling key refused.
    let owner = repo
        .create_with(Changeset::<Owner>::new().put(Owner::NAME, "o"))
        .await
        .unwrap();
    run(
        &repo,
        "UPDATE nt_kids SET owner_id = (SELECT id FROM nt_owners WHERE name = 'o') WHERE name = 'kept'",
    )
    .await
    .unwrap();
    assert!(repo.destroy::<Owner>(owner.id).await.unwrap());
    assert_eq!(
        repo.fetch::<Kid>(kid.id).await.unwrap().unwrap().owner_id,
        None
    );
    assert!(
        run(
            &repo,
            "UPDATE nt_kids SET owner_id = x'00000000000000000000000000000009'"
        )
        .await
        .is_err()
    );
    // Rolling back drops the column again.
    migrations::rollback(&repo, &dir, 1).await.unwrap();
    assert!(keys_of(&repo, "nt_kids").await.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// R3-B4: a table with a required key column but no key is rebuilt. The file runs outside the
/// transaction, keeps rows and indexes, passes `foreign_key_check`, and rolls back to the old
/// table.
#[tokio::test]
async fn a_table_without_its_key_is_rebuilt_and_rolls_back() {
    let (url, path) = file_url("nt-rebuild");
    // `foreign_keys(false)` writes no key, as an old onrush did.
    let old = Repo::builder()
        .foreign_keys(false)
        .register::<Owner>()
        .register::<Thing>()
        .connect(&url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    let owner = old
        .create_with(Changeset::<Owner>::new().put(Owner::NAME, "o"))
        .await
        .unwrap();
    for label in ["a", "b"] {
        old.create_with(
            Changeset::<Thing>::new()
                .put(Thing::LABEL, label)
                .put(Thing::OWNER_ID, owner.id),
        )
        .await
        .unwrap();
    }
    assert!(keys_of(&old, "nt_things").await.is_empty());
    let indexes_before = indexes_of(&old, "nt_things").await;
    assert!(!indexes_before.is_empty(), "the fixture has an index");
    drop(old);

    let repo = Repo::builder()
        .register::<Owner>()
        .register::<Thing>()
        .connect(&url)
        .await
        .unwrap();
    // Normal startup warns. An explicit doctor check must fail until we add the key.
    repo.check_schema().await.unwrap();
    let err = repo.check_schema_strict().await.unwrap_err();
    assert!(err.to_string().contains("nt_things.owner_id"), "{err}");
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(plan.runs_outside_transaction());
    let dir = dir("nt-rebuild-dir");
    let up_path = migrations::write_migration(&dir, "add_keys", &plan).unwrap();
    let up = std::fs::read_to_string(&up_path).unwrap();
    assert_eq!(up.lines().next(), Some("-- rush:no-transaction"));
    let down = std::fs::read_to_string(up_path.with_extension("down.sql")).unwrap();
    assert_eq!(down.lines().next(), Some("-- rush:no-transaction"));
    assert!(!down.contains("irreversible"), "{down}");

    migrations::migrate(&repo, &dir).await.unwrap();
    repo.check_schema_strict().await.unwrap();
    assert_eq!(keys_of(&repo, "nt_things").await, ["owner_id->nt_owners"]);
    assert_eq!(indexes_of(&repo, "nt_things").await, indexes_before);
    assert_eq!(repo.count::<Thing>().await.unwrap(), 2);
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    // The keys are on again for the connection that ran the file, and the ledger has the row.
    let status = migrations::status(&repo, &dir).await.unwrap();
    assert!(status.iter().all(|s| s.applied), "{status:?}");
    let refused = repo.destroy::<Owner>(owner.id).await.unwrap_err();
    assert_eq!(refused.status_code(), 409, "{refused}");

    migrations::rollback(&repo, &dir, 1).await.unwrap();
    assert!(keys_of(&repo, "nt_things").await.is_empty());
    assert_eq!(indexes_of(&repo, "nt_things").await, indexes_before);
    assert_eq!(repo.count::<Thing>().await.unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// A live column that no model declares would be lost by the copy: the plan keeps the table and
/// says so in a review note.
#[tokio::test]
async fn a_table_with_an_undeclared_column_is_not_rebuilt() {
    let (url, path) = file_url("nt-extra");
    let old = Repo::builder()
        .foreign_keys(false)
        .register::<Owner>()
        .register::<Thing>()
        .connect(&url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    run(&old, "ALTER TABLE nt_things ADD COLUMN legacy TEXT")
        .await
        .unwrap();
    drop(old);
    let repo = Repo::builder()
        .register::<Owner>()
        .register::<Thing>()
        .connect(&url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(!plan.runs_outside_transaction());
    let sql = plan.to_sql();
    assert!(sql.contains("no model declares (legacy)"), "{sql}");
    cleanup(&path);
}

async fn bare(tag: &str) -> (Repo, std::path::PathBuf, std::path::PathBuf) {
    let (url, path) = file_url(tag);
    let repo = Repo::builder().connect(&url).await.unwrap();
    (repo, path, dir(&format!("{tag}-dir")))
}

fn write(dir: &std::path::Path, version: &str, up: &str, down: Option<&str>) {
    std::fs::write(dir.join(format!("{version}.sql")), up).unwrap();
    if let Some(down) = down {
        std::fs::write(dir.join(format!("{version}.down.sql")), down).unwrap();
    }
}

async fn tables(repo: &Repo) -> Vec<String> {
    strings(
        repo,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'nr_%' ORDER BY name",
    )
    .await
}

async fn ledger(repo: &Repo) -> Vec<String> {
    strings(
        repo,
        "SELECT version FROM schema_migrations ORDER BY version",
    )
    .await
}

/// The marker on the first line runs the file with no transaction of its own.
#[tokio::test]
async fn a_marked_file_runs_outside_the_transaction_and_is_recorded_after() {
    let (repo, path, dir) = bare("nt-marker").await;
    write(
        &dir,
        "20260101000000_a",
        "-- rush:no-transaction\nCREATE TABLE nr_a (x INTEGER);\nINSERT INTO nr_a VALUES (1);\n",
        Some("-- rush:no-transaction\nDROP TABLE nr_a;\n"),
    );
    // Fails at its second statement.
    write(
        &dir,
        "20260101000001_b",
        "-- rush:no-transaction\nCREATE TABLE nr_b (x INTEGER);\nINSERT INTO nr_missing VALUES (1);\n",
        None,
    );
    let err = migrations::migrate(&repo, &dir)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("outside a transaction"), "{err}");
    assert!(err.contains("NOT undone"), "{err}");
    assert!(err.contains("nr_missing"), "{err}");
    // The first file is applied and recorded; the second ran its first statement and is not
    // recorded, and that statement was not undone.
    assert_eq!(ledger(&repo).await, ["20260101000000_a"]);
    assert_eq!(tables(&repo).await, ["nr_a", "nr_b"]);
    // Rollback runs the marked down file, then removes the row.
    run(&repo, "DROP TABLE nr_b").await.unwrap();
    migrations::rollback(&repo, &dir, 1).await.unwrap();
    assert!(tables(&repo).await.is_empty());
    assert!(ledger(&repo).await.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// Without the marker on the very first line, the file keeps its transaction: a failure undoes
/// the statements before it.
#[tokio::test]
async fn the_marker_must_be_the_first_line() {
    let (repo, path, dir) = bare("nt-marker-late").await;
    write(
        &dir,
        "20260101000000_c",
        "-- a note\n-- rush:no-transaction\nCREATE TABLE nr_c (x INTEGER);\nINSERT INTO nr_missing VALUES (1);\n",
        None,
    );
    let err = migrations::migrate(&repo, &dir)
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.contains("outside a transaction"), "{err}");
    assert!(tables(&repo).await.is_empty(), "rolled back");
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// `PRAGMA foreign_key_check` fails a file that leaves a violation, in the transaction or out.
#[tokio::test]
async fn foreign_key_check_fails_the_file_on_a_violation() {
    let (repo, path, dir) = bare("nt-fkcheck").await;
    write(
        &dir,
        "20260101000000_d",
        "-- rush:no-transaction\nPRAGMA foreign_keys = OFF;\nBEGIN;\n\
         CREATE TABLE nr_p (id INTEGER PRIMARY KEY);\n\
         CREATE TABLE nr_c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES nr_p (id));\n\
         INSERT INTO nr_c VALUES (1, 99);\n\
         PRAGMA foreign_key_check;\nCOMMIT;\nPRAGMA foreign_keys = ON;\n",
        None,
    );
    let err = migrations::migrate(&repo, &dir)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("foreign_key_check"), "{err}");
    assert!(err.contains("nr_c -> nr_p"), "{err}");
    // The open transaction was rolled back: no table, no ledger row.
    assert!(tables(&repo).await.is_empty());
    assert!(ledger(&repo).await.is_empty());
    // The file switched the keys off and failed before it switched them on: the runner did,
    // so the connection goes back to the pool with its keys on.
    assert_eq!(
        strings(
            &repo,
            "SELECT CAST(foreign_keys AS TEXT) FROM pragma_foreign_keys"
        )
        .await,
        ["1"]
    );
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// R3-6: `mark-applied` checks that the tables and columns of the file exist.
#[tokio::test]
async fn mark_applied_checks_the_shape_of_the_file() {
    let (repo, path, dir) = bare("nt-mark").await;
    write(
        &dir,
        "20260101000000_shape",
        "CREATE TABLE \"nr_users\" (\"id\" INTEGER PRIMARY KEY, \"email\" TEXT NOT NULL, \
         CONSTRAINT u UNIQUE (\"email\"));\n\
         CREATE INDEX nr_users_email ON nr_users (email);\n\
         ALTER TABLE \"nr_users\" ADD COLUMN \"name\" TEXT;\n\
         CREATE TABLE nr_tmp (a INTEGER);\nDROP TABLE nr_tmp;\n",
        None,
    );
    // Nothing exists: the error names the table, and nothing is recorded.
    let err = migrations::mark_applied(&repo, &dir, "20260101000000_shape")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("table `nr_users` is missing"), "{err}");
    assert!(err.contains("--force"), "{err}");
    assert!(
        !err.contains("nr_tmp"),
        "a dropped table is not expected: {err}"
    );
    assert!(ledger_exists(&repo).await.is_empty());

    // The table exists but lacks the added column: the error names the column.
    run(
        &repo,
        "CREATE TABLE nr_users (id INTEGER PRIMARY KEY, email TEXT NOT NULL)",
    )
    .await
    .unwrap();
    let err = migrations::mark_applied(&repo, &dir, "20260101000000_shape")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("column `nr_users.name` is missing"), "{err}");

    // `--force` records it anyway.
    migrations::mark_applied_unchecked(&repo, &dir, "20260101000000_shape")
        .await
        .unwrap();
    assert_eq!(ledger(&repo).await, ["20260101000000_shape"]);

    // A matching database passes.
    write(
        &dir,
        "20260101000001_ok",
        "ALTER TABLE nr_users ADD COLUMN \"name\" TEXT;\n",
        None,
    );
    run(&repo, "ALTER TABLE nr_users ADD COLUMN name TEXT")
        .await
        .unwrap();
    migrations::mark_applied(&repo, &dir, "20260101000001_ok")
        .await
        .unwrap();
    assert_eq!(
        ledger(&repo).await,
        ["20260101000000_shape", "20260101000001_ok"]
    );
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

async fn ledger_exists(repo: &Repo) -> Vec<String> {
    strings(
        repo,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
    )
    .await
}

/// The reader of the shape handles a rebuild file: a table that is created, dropped and renamed
/// counts under its last name, and a renamed column under its new name.
#[tokio::test]
async fn the_shape_reader_follows_renames_and_drops() {
    let (repo, path, dir) = bare("nt-mark-rebuild").await;
    write(
        &dir,
        "20260101000000_rebuild",
        "-- rush:no-transaction\nPRAGMA foreign_keys = OFF;\nBEGIN;\n\
         CREATE TABLE \"nr_t__rush_new\" (\"id\" INTEGER PRIMARY KEY, \"label\" TEXT);\n\
         INSERT INTO \"nr_t__rush_new\" (id, label) SELECT id, label FROM nr_t;\n\
         DROP TABLE \"nr_t\";\n\
         ALTER TABLE \"nr_t__rush_new\" RENAME TO \"nr_t\";\n\
         ALTER TABLE nr_t RENAME COLUMN label TO title;\n\
         PRAGMA foreign_key_check;\nCOMMIT;\nPRAGMA foreign_keys = ON;\n",
        None,
    );
    run(
        &repo,
        "CREATE TABLE nr_t (id INTEGER PRIMARY KEY, label TEXT)",
    )
    .await
    .unwrap();
    // `title` is not there yet: the file would create it.
    let err = migrations::mark_applied(&repo, &dir, "20260101000000_rebuild")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("column `nr_t.title` is missing"), "{err}");
    assert!(!err.contains("__rush_new"), "{err}");
    run(&repo, "ALTER TABLE nr_t RENAME COLUMN label TO title")
        .await
        .unwrap();
    migrations::mark_applied(&repo, &dir, "20260101000000_rebuild")
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// A rebuild keeps what the models do not describe: a view that reads the table (the rename
/// would fail without `legacy_alter_table`), an index made by hand, and the `AUTOINCREMENT`
/// counter (an id of a deleted row is not used again). A table with a trigger is not rebuilt,
/// because `DROP TABLE` would drop the trigger: a review note says so.
#[tokio::test]
async fn a_rebuild_keeps_views_hand_made_indexes_and_the_counter() {
    let (url, path) = file_url("nt-keeps");
    let old = Repo::builder()
        .foreign_keys(false)
        .register::<Owner>()
        .register::<Thing>()
        .register::<Seq>()
        .connect(&url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    let owner = old
        .create_with(Changeset::<Owner>::new().put(Owner::NAME, "o"))
        .await
        .unwrap();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let seq = old
            .create_with(Changeset::<Seq>::new().put(Seq::OWNER_ID, owner.id))
            .await
            .unwrap();
        ids.push(seq.id);
    }
    assert!(old.destroy::<Seq>(ids[2]).await.unwrap());
    run(&old, "CREATE VIEW nt_seq_view AS SELECT id FROM nt_seqs")
        .await
        .unwrap();
    run(&old, "CREATE INDEX nt_seqs_hand ON nt_seqs (owner_id, id)")
        .await
        .unwrap();
    run(
        &old,
        "CREATE TRIGGER nt_things_tr AFTER INSERT ON nt_things BEGIN SELECT 1; END",
    )
    .await
    .unwrap();
    drop(old);

    let repo = Repo::builder()
        .register::<Owner>()
        .register::<Thing>()
        .register::<Seq>()
        .connect(&url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(sql.contains("CREATE TABLE \"nt_seqs__rush_new\""), "{sql}");
    assert!(!sql.contains("nt_things__rush_new"), "{sql}");
    assert!(sql.contains("has triggers (nt_things_tr)"), "{sql}");
    let dir = dir("nt-keeps-dir");
    migrations::write_migration(&dir, "add_keys", &plan).unwrap();

    migrations::migrate(&repo, &dir).await.unwrap();
    assert_eq!(keys_of(&repo, "nt_seqs").await, ["owner_id->nt_owners"]);
    assert!(keys_of(&repo, "nt_things").await.is_empty());
    assert_eq!(
        strings(
            &repo,
            "SELECT name FROM sqlite_master WHERE name = 'nt_things_tr'"
        )
        .await
        .len(),
        1
    );
    assert_eq!(
        strings(&repo, "SELECT CAST(count(*) AS TEXT) FROM nt_seq_view").await,
        ["2"]
    );
    assert!(
        indexes_of(&repo, "nt_seqs")
            .await
            .contains(&"nt_seqs_hand".to_string())
    );
    let next = repo
        .create_with(Changeset::<Seq>::new().put(Seq::OWNER_ID, owner.id))
        .await
        .unwrap();
    assert!(
        next.id > ids[2],
        "the counter survived: {} > {}",
        next.id,
        ids[2]
    );

    migrations::rollback(&repo, &dir, 1).await.unwrap();
    assert!(keys_of(&repo, "nt_seqs").await.is_empty());
    assert_eq!(
        strings(&repo, "SELECT CAST(count(*) AS TEXT) FROM nt_seq_view").await,
        ["3"]
    );
    assert!(
        indexes_of(&repo, "nt_seqs")
            .await
            .contains(&"nt_seqs_hand".to_string())
    );
    let after = repo
        .create_with(Changeset::<Seq>::new().put(Seq::OWNER_ID, owner.id))
        .await
        .unwrap();
    assert!(
        after.id > next.id,
        "the counter survived the rollback: {} > {}",
        after.id,
        next.id
    );
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}

/// A marked file that switches the keys off and never on again: the runner switches them on
/// after the file, so no pooled connection keeps them off.
#[tokio::test]
async fn the_runner_switches_the_keys_on_after_a_marked_file() {
    let (repo, path, dir) = bare("nt-keys-on").await;
    write(
        &dir,
        "20260101000000_e",
        "-- rush:no-transaction\nPRAGMA foreign_keys = OFF;\nCREATE TABLE nr_e (x INTEGER);\n",
        None,
    );
    migrations::migrate(&repo, &dir).await.unwrap();
    assert_eq!(ledger(&repo).await, ["20260101000000_e"]);
    assert_eq!(
        strings(
            &repo,
            "SELECT CAST(foreign_keys AS TEXT) FROM pragma_foreign_keys"
        )
        .await,
        ["1"]
    );
    let _ = std::fs::remove_dir_all(&dir);
    cleanup(&path);
}
