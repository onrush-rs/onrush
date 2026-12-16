//! R7-6 and R7-7. A NOT NULL owner column with a key, added to a table that has rows: the plan
//! adds it nullable, and the next `rush db diff` makes it NOT NULL after the backfill. A column
//! that becomes NOT NULL takes the default that the model declares. Shared by
//! `migration_edges.rs` (SQLite) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::migrations;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "mo_users"]
pub struct MoUser {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
}

/// The note before it had an owner.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mo_notes"]
pub struct MoNoteV1 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
}

/// The note with a required owner: a NOT NULL uuid and a key to `mo_users`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mo_notes"]
pub struct MoNoteV2 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
    #[index]
    pub owner_id: Uuid,
    #[belongs_to(key = owner_id, references = id)]
    pub owner: onrush_orm::BelongsTo<MoUser>,
}

/// `qty` may be NULL.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mo_items"]
pub struct MoItemOpt {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    pub qty: Option<i64>,
}

/// `qty` is required and declares a default.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mo_items"]
pub struct MoItemReq {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[rush(default = 7)]
    pub qty: i64,
}

async fn run(repo: &Repo, sql: &str) -> onrush_orm::Result<()> {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .map(|_| ())
        .map_err(onrush_orm::map_toasty_err)
}

async fn reset(repo: &Repo) {
    for table in ["mo_notes", "mo_items", "mo_users", "schema_migrations"] {
        let _ = run(repo, &format!("DROP TABLE IF EXISTS \"{table}\" CASCADE")).await;
        let _ = run(repo, &format!("DROP TABLE IF EXISTS \"{table}\"")).await;
    }
}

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

fn dir(tag: &str) -> std::path::PathBuf {
    let d = onrush_test::unique_temp_dir(tag);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// R7-6. The plan never carries SQL that fails on a table with rows. The two steps that follow
/// (backfill, then the next diff) end with a NOT NULL column and a key that the database guards.
pub async fn owner_column(url: &str, postgres: bool) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin).await;
    drop(admin);

    // The old schema: no owner, and rows.
    let old = Repo::builder()
        .register::<MoNoteV1>()
        .connect(url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    for title in ["a", "b"] {
        old.create_with(Changeset::<MoNoteV1>::new().put(MoNoteV1::TITLE, title))
            .await
            .unwrap();
    }
    drop(old);

    // The new models: the owner is required, and `mo_users` is a new table.
    let repo = Repo::builder()
        .register::<MoUser>()
        .register::<MoNoteV2>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    let ty = if postgres { "UUID" } else { "BLOB" };
    assert!(
        sql.contains(&format!(
            "ALTER TABLE \"mo_notes\" ADD COLUMN \"owner_id\" {ty}"
        )),
        "{sql}"
    );
    let add = sql
        .lines()
        .find(|l| l.starts_with("ALTER TABLE \"mo_notes\" ADD COLUMN \"owner_id\""))
        .unwrap();
    assert!(
        !add.contains("NOT NULL") && !add.contains("DEFAULT") && !add.contains("0000-0000"),
        "a nullable add, with no nil uuid: {add}"
    );
    assert!(
        sql.contains("-- UPDATE \"mo_notes\" SET \"owner_id\" = "),
        "{sql}"
    );
    assert!(sql.contains("a row of `mo_users`"), "{sql}");
    assert!(sql.contains("run `rush db diff` again"), "{sql}");
    assert!(
        !sql.contains("00000000-0000-0000-0000-000000000000"),
        "{sql}"
    );
    assert!(
        migrations::backfill_notes(&plan)
            .iter()
            .any(|n| n.contains("mo_notes.owner_id")),
        "the catch-up prints the backfill note"
    );
    // The file runs on a table that has rows. Nothing in it fails.
    let dir = dir("mo-owner");
    migrations::write_migration(&dir, "a_add_owner", &plan).unwrap();
    migrations::migrate(&repo, &dir)
        .await
        .unwrap_or_else(|e| panic!("{}\n{sql}", migrations::cli_message(&e)));

    // The key is in the database, and the column is still nullable.
    let bogus = format!("'{}'", Uuid::new_v4());
    let bogus = if postgres {
        bogus
    } else {
        format!("x'{}'", Uuid::new_v4().simple())
    };
    run(
        &repo,
        &format!("UPDATE mo_notes SET owner_id = {bogus} WHERE title = 'a'"),
    )
    .await
    .expect_err("the key refuses an owner that does not exist");

    // The second diff: NOT NULL. The key is not planned again.
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    if postgres {
        assert!(
            sql.contains("ALTER COLUMN \"owner_id\" SET NOT NULL;"),
            "{sql}"
        );
        assert!(!sql.contains("FOREIGN KEY"), "{sql}");
    } else {
        assert!(sql.contains("\"owner_id\" BLOB NOT NULL"), "{sql}");
    }
    // The rows still hold NULL: the file fails and changes nothing.
    migrations::write_migration(&dir, "b_owner_not_null", &plan).unwrap();
    migrations::migrate(&repo, &dir).await.unwrap_err();
    assert_eq!(strings(&repo, "SELECT title FROM mo_notes").await.len(), 2);
    // The person writes the owner (a row that exists), and the file runs.
    let owner = repo
        .create_with(Changeset::<MoUser>::new().put(MoUser::NAME, "owner"))
        .await
        .unwrap();
    let literal = if postgres {
        format!("'{}'", owner.id)
    } else {
        format!("x'{}'", owner.id.simple())
    };
    run(
        &repo,
        &format!("UPDATE mo_notes SET owner_id = {literal} WHERE owner_id IS NULL"),
    )
    .await
    .unwrap();
    migrations::migrate(&repo, &dir).await.unwrap();
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    repo.check_schema().await.unwrap();
    assert_eq!(repo.count::<MoNoteV2>().await.unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
    reset(&repo).await;
}

/// R7-7. A column that becomes NOT NULL takes the default of the model for the rows that hold
/// NULL. The migration runs on them and fills them with it.
pub async fn tighten_with_default(url: &str, postgres: bool) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin).await;
    drop(admin);

    let old = Repo::builder()
        .register::<MoItemOpt>()
        .connect(url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    for (name, qty) in [("kept", Some(3)), ("hole", None)] {
        let mut cs = Changeset::<MoItemOpt>::new().put(MoItemOpt::NAME, name);
        if let Some(qty) = qty {
            cs = cs.put(MoItemOpt::QTY, qty);
        }
        old.create_with(cs).await.unwrap();
    }
    drop(old);

    let repo = Repo::builder()
        .register::<MoItemReq>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(
        sql.contains("UPDATE \"mo_items\" SET \"qty\" = 7 WHERE \"qty\" IS NULL;"),
        "the declared default fills the rows: {sql}"
    );
    assert!(
        !sql.contains("<value>"),
        "no placeholder when the model declares a default: {sql}"
    );
    assert!(
        !sql.contains("-- UPDATE"),
        "the statement is not a comment: {sql}"
    );
    if postgres {
        assert!(
            sql.find("UPDATE \"mo_items\"").unwrap() < sql.find("SET NOT NULL").unwrap(),
            "the backfill comes first: {sql}"
        );
    }
    let dir = dir("mo-tighten");
    let up = migrations::write_migration(&dir, "a_tighten_qty", &plan).unwrap();
    let down = std::fs::read_to_string(up.with_extension("down.sql")).unwrap();
    assert!(!down.contains("irreversible"), "{down}");
    migrations::migrate(&repo, &dir)
        .await
        .unwrap_or_else(|e| panic!("{}\n{sql}", migrations::cli_message(&e)));
    assert_eq!(
        strings(&repo, "SELECT CAST(qty AS TEXT) FROM mo_items ORDER BY qty").await,
        ["3", "7"]
    );
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    reset(&repo).await;
}

/// R7-10. The boot refusal for a column that the database lacks prints as advice, not as
/// `Internal(..)`: `{:?}` is what `fn main() -> Result<()>` prints.
pub async fn boot_refusal_is_plain(url: &str) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin).await;
    drop(admin);
    let old = Repo::builder()
        .register::<MoNoteV1>()
        .connect(url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    drop(old);
    // The model gained a column. The database lacks it.
    let repo = Repo::builder()
        .register::<MoUser>()
        .register::<MoNoteV2>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap_err();
    let err = repo.check_schema().await.unwrap_err();
    assert!(err.is_refusal(), "{err}");
    let shown = format!("{err:?}");
    assert!(
        shown.starts_with("table `mo_notes` lacks column `owner_id`"),
        "{shown}"
    );
    assert!(!shown.contains("Internal("), "{shown}");
    assert!(shown.contains("rush db diff"), "{shown}");
    assert!(shown.contains("sync_schema"), "{shown}");
    // R10-s1: with a migrations ledger the refusal opens with the migration commands,
    // not with `sync_schema` (the tool that the app does not use).
    run(
        &repo,
        "CREATE TABLE schema_migrations \
         (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL, checksum TEXT)",
    )
    .await
    .unwrap();
    let shown = format!("{:?}", repo.check_schema().await.unwrap_err());
    assert!(
        shown.starts_with("table `mo_notes` lacks column `owner_id`"),
        "{shown}"
    );
    assert!(
        shown.contains("managed by migrations") && shown.contains("rush db diff add_owner_id"),
        "{shown}"
    );
    assert!(!shown.contains("sync_schema"), "{shown}");
    reset(&repo).await;
}
