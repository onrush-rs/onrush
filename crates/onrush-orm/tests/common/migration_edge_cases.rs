//! Migration edges (R4-2, R4-3, R4-4): a column that changes NULL-ability, a foreign key whose
//! `ON DELETE` action changed, and the shape check of `mark-applied` for both. Shared by the
//! SQLite test (`migration_edges.rs`) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::migrations;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "me_owners"]
pub struct MeOwner {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
}

/// `note` may be NULL.
#[derive(Clone, toasty::Model, Resource)]
#[table = "me_notes"]
pub struct MeNoteOpt {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    pub note: Option<String>,
}

/// The same table, `note` required.
#[derive(Clone, toasty::Model, Resource)]
#[table = "me_notes"]
pub struct MeNoteReq {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    pub note: String,
}

/// A nullable key: `ON DELETE SET NULL`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "me_kids"]
pub struct MeKidOpt {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[index]
    pub owner_id: Option<Uuid>,
    #[belongs_to(key = owner_id, references = id)]
    pub owner: onrush_orm::BelongsTo<Option<MeOwner>>,
}

/// The same table, the key required: `ON DELETE NO ACTION`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "me_kids"]
pub struct MeKidReq {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[index]
    pub owner_id: Uuid,
    #[belongs_to(key = owner_id, references = id)]
    pub owner: onrush_orm::BelongsTo<MeOwner>,
}

pub async fn run(repo: &Repo, sql: &str) -> onrush_orm::Result<()> {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .map(|_| ())
        .map_err(onrush_orm::map_toasty_err)
}

/// The first column of every row, as text.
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

/// `ON DELETE` of the key of `table` (`NO ACTION`, `SET NULL`, `CASCADE`), by the catalog.
async fn delete_rule(repo: &Repo, table: &str, postgres: bool) -> Vec<String> {
    if postgres {
        strings(
            repo,
            &format!(
                "SELECT CASE c.confdeltype WHEN 'a' THEN 'NO ACTION' WHEN 'n' THEN 'SET NULL' \
                 WHEN 'c' THEN 'CASCADE' ELSE c.confdeltype::text END \
                 FROM pg_constraint c JOIN pg_class t ON t.oid = c.conrelid \
                 WHERE c.contype = 'f' AND t.relname = '{table}' ORDER BY c.conname"
            ),
        )
        .await
    } else {
        strings(
            repo,
            &format!("SELECT on_delete FROM pragma_foreign_key_list('{table}')"),
        )
        .await
    }
}

/// `true` for each column of `table` that allows NULL, by name.
async fn nullable_columns(repo: &Repo, table: &str, postgres: bool) -> Vec<String> {
    if postgres {
        strings(
            repo,
            &format!(
                "SELECT column_name::text FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = '{table}' \
                 AND is_nullable = 'YES' ORDER BY column_name"
            ),
        )
        .await
    } else {
        strings(
            repo,
            &format!(
                "SELECT name FROM pragma_table_info('{table}') WHERE \"notnull\" = 0 ORDER BY name"
            ),
        )
        .await
    }
}

async fn reset(repo: &Repo, tables: &[&str]) {
    for table in tables {
        run(repo, &format!("DROP TABLE IF EXISTS \"{table}\" CASCADE"))
            .await
            .ok();
        // SQLite has no CASCADE.
        run(repo, &format!("DROP TABLE IF EXISTS \"{table}\""))
            .await
            .ok();
    }
    run(repo, "DROP TABLE IF EXISTS \"schema_migrations\"")
        .await
        .unwrap();
}

fn dir(tag: &str) -> std::path::PathBuf {
    let d = onrush_test::unique_temp_dir(tag);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// R4-2: a column that becomes NOT NULL is planned. PostgreSQL gets `SET NOT NULL`; SQLite gets a
/// rebuild (it has no `ALTER COLUMN`) that starts with the backfill recipe. The migration fails
/// while a row holds NULL, and runs after the backfill. The reverse (NULL allowed) keeps the rows.
pub async fn tighten_and_relax(url: &str, postgres: bool) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin, &["me_notes", "me_kids", "me_owners"]).await;
    drop(admin);

    let old = Repo::builder()
        .register::<MeNoteOpt>()
        .connect(url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    for (label, note) in [("kept", Some("x")), ("hole", None)] {
        let mut cs = Changeset::<MeNoteOpt>::new().put(MeNoteOpt::LABEL, label);
        if let Some(note) = note {
            cs = cs.put(MeNoteOpt::NOTE, note);
        }
        old.create_with(cs).await.unwrap();
    }
    drop(old);

    let repo = Repo::builder()
        .register::<MeNoteReq>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    if postgres {
        assert!(!plan.runs_outside_transaction(), "{sql}");
        assert!(
            sql.contains("ALTER TABLE \"me_notes\" ALTER COLUMN \"note\" SET NOT NULL;"),
            "{sql}"
        );
    } else {
        // SQLite: a real rebuild, not review notes only.
        assert!(plan.runs_outside_transaction(), "{sql}");
        assert!(sql.contains("CREATE TABLE \"me_notes__rush_new\""), "{sql}");
        assert!(sql.contains("\"note\" TEXT NOT NULL"), "{sql}");
        assert!(
            sql.contains("-- UPDATE \"me_notes\" SET \"note\" = <value> WHERE \"note\" IS NULL;"),
            "{sql}"
        );
        assert!(
            plan.summary().contains("table rebuild"),
            "{}",
            plan.summary()
        );
    }

    let dir = dir("me-tighten");
    let up_path = migrations::write_migration(&dir, "a_tighten_note", &plan).unwrap();
    let down = std::fs::read_to_string(up_path.with_extension("down.sql")).unwrap();
    assert!(!down.contains("irreversible"), "{down}");
    // A NULL row: the file fails, and nothing is recorded or half done.
    migrations::migrate(&repo, &dir).await.unwrap_err();
    assert_eq!(
        nullable_columns(&repo, "me_notes", postgres).await,
        ["note"]
    );
    assert_eq!(repo.count::<MeNoteReq>().await.unwrap(), 2);
    // The person backfills, and the file runs.
    run(
        &repo,
        "UPDATE me_notes SET note = 'filled' WHERE note IS NULL",
    )
    .await
    .unwrap();
    migrations::migrate(&repo, &dir).await.unwrap();
    assert!(
        nullable_columns(&repo, "me_notes", postgres)
            .await
            .is_empty()
    );
    assert_eq!(repo.count::<MeNoteReq>().await.unwrap(), 2);
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    repo.check_schema().await.unwrap();

    // The reverse: the model allows NULL again. The rows stay.
    let relaxed = Repo::builder()
        .register::<MeNoteOpt>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&relaxed).await.unwrap();
    let sql = plan.to_sql();
    if postgres {
        assert!(sql.contains("DROP NOT NULL;"), "{sql}");
    } else {
        assert!(plan.runs_outside_transaction(), "{sql}");
        assert!(!sql.contains("-- UPDATE"), "no backfill to relax: {sql}");
    }
    // The same directory: the newest version is the one that rolls back first.
    migrations::write_migration(&dir, "b_relax_note", &plan).unwrap();
    migrations::migrate(&relaxed, &dir).await.unwrap();
    assert_eq!(
        nullable_columns(&relaxed, "me_notes", postgres).await,
        ["note"]
    );
    assert_eq!(relaxed.count::<MeNoteOpt>().await.unwrap(), 2);
    assert!(migrations::diff(&relaxed).await.unwrap().is_empty());
    // Back down: the old table, rows kept.
    migrations::rollback(&relaxed, &dir, 1).await.unwrap();
    assert!(
        nullable_columns(&relaxed, "me_notes", postgres)
            .await
            .is_empty()
    );
    assert_eq!(relaxed.count::<MeNoteOpt>().await.unwrap(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// R4-4: a key whose column went from nullable to required has another `ON DELETE` action. The
/// differ sees it (it only saw the nullability before). PostgreSQL drops and adds the constraint;
/// SQLite rebuilds the table. The rollback puts the old action back.
pub async fn key_action_drift(url: &str, postgres: bool) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin, &["me_notes", "me_kids", "me_owners"]).await;
    drop(admin);

    let old = Repo::builder()
        .register::<MeOwner>()
        .register::<MeKidOpt>()
        .connect(url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    assert_eq!(delete_rule(&old, "me_kids", postgres).await, ["SET NULL"]);
    let owner = old
        .create_with(Changeset::<MeOwner>::new().put(MeOwner::NAME, "o"))
        .await
        .unwrap();
    old.create_with(
        Changeset::<MeKidOpt>::new()
            .put(MeKidOpt::NAME, "k")
            .put(MeKidOpt::OWNER_ID, owner.id),
    )
    .await
    .unwrap();
    drop(old);

    let repo = Repo::builder()
        .register::<MeOwner>()
        .register::<MeKidReq>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(
        sql.contains("has ON DELETE SET NULL in the database but ON DELETE NO ACTION in the model"),
        "{sql}"
    );
    if postgres {
        assert!(
            sql.contains("ALTER TABLE \"me_kids\" DROP CONSTRAINT \"me_kids_owner_id_fkey\";"),
            "{sql}"
        );
        assert!(sql.contains("ON DELETE NO ACTION NOT VALID;"), "{sql}");
        assert!(
            sql.contains("VALIDATE CONSTRAINT \"me_kids_owner_id_fkey\";"),
            "{sql}"
        );
        assert!(
            plan.summary().contains("foreign key change"),
            "{}",
            plan.summary()
        );
    } else {
        assert!(plan.runs_outside_transaction(), "{sql}");
    }
    let dir = dir("me-key-action");
    let up = migrations::write_migration(&dir, "require_owner", &plan).unwrap();
    let down = std::fs::read_to_string(up.with_extension("down.sql")).unwrap();
    assert!(!down.contains("irreversible"), "{down}");
    migrations::migrate(&repo, &dir).await.unwrap();
    assert_eq!(delete_rule(&repo, "me_kids", postgres).await, ["NO ACTION"]);
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    repo.check_schema().await.unwrap();
    // The new rule holds: the owner cannot be deleted under its kid.
    assert!(
        run(&repo, "DELETE FROM me_owners").await.is_err(),
        "NO ACTION refuses the delete"
    );
    migrations::rollback(&repo, &dir, 1).await.unwrap();
    assert_eq!(delete_rule(&repo, "me_kids", postgres).await, ["SET NULL"]);
    assert!(
        nullable_columns(&repo, "me_kids", postgres)
            .await
            .contains(&"owner_id".to_string())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// R4-4: the action alone differs (the column stays NOT NULL): `CASCADE` in the database,
/// `NO ACTION` in the model. Made by hand, because no model produces it.
pub async fn key_action_only(url: &str, postgres: bool) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin, &["me_notes", "me_kids", "me_owners"]).await;
    drop(admin);
    let setup = Repo::builder()
        .register::<MeOwner>()
        .register::<MeKidReq>()
        .connect(url)
        .await
        .unwrap();
    setup.sync_schema().await.unwrap();
    if postgres {
        run(
            &setup,
            "ALTER TABLE me_kids DROP CONSTRAINT me_kids_owner_id_fkey",
        )
        .await
        .unwrap();
        run(
            &setup,
            "ALTER TABLE me_kids ADD CONSTRAINT me_kids_owner_id_fkey FOREIGN KEY (owner_id) \
             REFERENCES me_owners (id) ON DELETE CASCADE",
        )
        .await
        .unwrap();
    } else {
        run(&setup, "DROP TABLE me_kids").await.unwrap();
        run(
            &setup,
            "CREATE TABLE \"me_kids\" (\"id\" BLOB NOT NULL PRIMARY KEY, \"name\" TEXT NOT NULL, \
             \"owner_id\" BLOB NOT NULL, CONSTRAINT \"me_kids_owner_id_fkey\" FOREIGN KEY \
             (\"owner_id\") REFERENCES \"me_owners\" (\"id\") ON DELETE CASCADE)",
        )
        .await
        .unwrap();
        run(
            &setup,
            "CREATE INDEX me_kids_owner_id ON me_kids (owner_id)",
        )
        .await
        .unwrap();
    }
    assert_eq!(delete_rule(&setup, "me_kids", postgres).await, ["CASCADE"]);
    drop(setup);

    let repo = Repo::builder()
        .register::<MeOwner>()
        .register::<MeKidReq>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(!plan.is_empty(), "the action drift is a change");
    assert!(
        sql.contains("has ON DELETE CASCADE in the database but ON DELETE NO ACTION in the model"),
        "{sql}"
    );
    let dir = dir("me-action-only");
    migrations::write_migration(&dir, "fix_action", &plan).unwrap();
    migrations::migrate(&repo, &dir).await.unwrap();
    assert_eq!(delete_rule(&repo, "me_kids", postgres).await, ["NO ACTION"]);
    assert!(migrations::diff(&repo).await.unwrap().is_empty());
    migrations::rollback(&repo, &dir, 1).await.unwrap();
    assert_eq!(delete_rule(&repo, "me_kids", postgres).await, ["CASCADE"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// R4-3: `mark-applied` checks NULL-ability and keys, not only names. A file that makes a column
/// NOT NULL with a `NO ACTION` key is refused while the database has NULL and `SET NULL`.
pub async fn mark_applied_checks_constraints(url: &str, postgres: bool) {
    let repo = Repo::builder().connect(url).await.unwrap();
    reset(&repo, &["me_mk_kids", "me_mk_bare", "me_mk_owners"]).await;
    run(&repo, "CREATE TABLE me_mk_owners (id INTEGER PRIMARY KEY)")
        .await
        .unwrap();
    run(
        &repo,
        "CREATE TABLE me_mk_kids (id INTEGER PRIMARY KEY, owner_id INTEGER \
         REFERENCES me_mk_owners (id) ON DELETE SET NULL)",
    )
    .await
    .unwrap();
    let dir = dir("me-mark");
    let write = |version: &str, text: &str| {
        std::fs::write(dir.join(format!("{version}.sql")), text).unwrap();
    };
    // What a tightening file says.
    write(
        "20260101000000_kids",
        "CREATE TABLE \"me_mk_kids\" (\"id\" INTEGER PRIMARY KEY, \"owner_id\" INTEGER NOT NULL, \
         CONSTRAINT \"me_mk_kids_owner_id_fkey\" FOREIGN KEY (\"owner_id\") REFERENCES \
         \"me_mk_owners\" (\"id\") ON DELETE NO ACTION);\n",
    );
    let err = migrations::mark_applied(&repo, &dir, "20260101000000_kids")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(
            "column `me_mk_kids.owner_id` is NOT NULL in the file but allows NULL in the database"
        ),
        "{err}"
    );
    assert!(
        err.contains("has ON DELETE SET NULL in the database but ON DELETE NO ACTION in the file"),
        "{err}"
    );
    assert!(err.contains("--force"), "{err}");
    // A key the database lacks.
    run(
        &repo,
        "CREATE TABLE me_mk_bare (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL)",
    )
    .await
    .unwrap();
    write(
        "20260101000001_bare",
        "ALTER TABLE me_mk_bare ADD CONSTRAINT me_mk_bare_fk FOREIGN KEY (owner_id) \
         REFERENCES me_mk_owners (id);\n\
         -- A column that the file adds nullable, while the database has it NOT NULL.\n\
         ALTER TABLE me_mk_bare ADD COLUMN \"extra\" TEXT;\n",
    );
    run(
        &repo,
        "ALTER TABLE me_mk_bare ADD COLUMN extra TEXT NOT NULL DEFAULT ''",
    )
    .await
    .unwrap();
    let err = migrations::mark_applied(&repo, &dir, "20260101000001_bare")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("foreign key `me_mk_bare.owner_id` to `me_mk_owners` is missing"),
        "{err}"
    );
    assert!(
        err.contains(
            "column `me_mk_bare.extra` allows NULL in the file but is NOT NULL in the database"
        ),
        "{err}"
    );
    // `--force` records both.
    migrations::mark_applied_unchecked(&repo, &dir, "20260101000000_kids")
        .await
        .unwrap();
    migrations::mark_applied_unchecked(&repo, &dir, "20260101000001_bare")
        .await
        .unwrap();

    // A database that matches passes: bring the kids table to the state of the first file.
    run(&repo, "DROP TABLE me_mk_kids").await.unwrap();
    run(
        &repo,
        "CREATE TABLE me_mk_kids (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL, \
         CONSTRAINT me_mk_kids_owner_id_fkey FOREIGN KEY (owner_id) REFERENCES me_mk_owners (id) \
         ON DELETE NO ACTION)",
    )
    .await
    .unwrap();
    run(&repo, "DELETE FROM schema_migrations").await.unwrap();
    migrations::mark_applied(&repo, &dir, "20260101000000_kids")
        .await
        .unwrap();
    // A file of `ALTER`s only (the `db diff` of a NULL-ability change on PostgreSQL) is checked
    // too, though no `CREATE TABLE` or `ADD COLUMN` of the file names the table.
    write(
        "20260101000002_relax",
        "ALTER TABLE \"me_mk_kids\" ALTER COLUMN \"owner_id\" DROP NOT NULL;\n\
         ALTER TABLE \"me_mk_kids\" ALTER COLUMN \"gone\" SET NOT NULL;\n",
    );
    let err = migrations::mark_applied(&repo, &dir, "20260101000002_relax")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(
            "column `me_mk_kids.owner_id` allows NULL in the file but is NOT NULL in the database"
        ),
        "{err}"
    );
    assert!(err.contains("column `me_mk_kids.gone` is missing"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = postgres;
}

/// R4-3, no false alarm: the baseline of the models, checked against a database that
/// `sync_schema` made from the same models, passes. Both write the NOT NULL columns, the
/// nullable ones and the keys (`SET NULL` and `NO ACTION`) the same way on each backend.
pub async fn mark_applied_accepts_a_sync_schema_database(url: &str) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin, &["me_notes", "me_kids", "me_owners"]).await;
    drop(admin);
    let repo = Repo::builder()
        .register::<MeOwner>()
        .register::<MeKidOpt>()
        .register::<MeNoteReq>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let dir = dir("me-mark-sync");
    let path =
        migrations::write_migration(&dir, "baseline", &migrations::baseline_plan(&repo).unwrap())
            .unwrap();
    let version = path.file_stem().unwrap().to_str().unwrap().to_string();
    migrations::mark_applied(&repo, &dir, &version)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// SQLite: a table that the plan cannot rebuild (a column that no model declares) gets notes
/// that say so, and no note that points at a rebuild or a backfill `UPDATE` that the file lacks.
pub async fn sqlite_blocked_rebuild_says_so(url: &str) {
    let admin = Repo::builder().connect(url).await.unwrap();
    reset(&admin, &["me_notes", "me_kids", "me_owners"]).await;
    drop(admin);
    let old = Repo::builder()
        .register::<MeNoteOpt>()
        .connect(url)
        .await
        .unwrap();
    old.sync_schema().await.unwrap();
    run(&old, "ALTER TABLE me_notes ADD COLUMN legacy TEXT")
        .await
        .unwrap();
    drop(old);
    let repo = Repo::builder()
        .register::<MeNoteReq>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(!plan.runs_outside_transaction(), "{sql}");
    assert!(sql.contains("so the plan does not rebuild it"), "{sql}");
    assert!(
        sql.contains("`me_notes.note` is nullable in the database"),
        "{sql}"
    );
    assert!(!sql.contains("plan rebuilds the table"), "{sql}");
    assert!(!sql.contains("start of the rebuild"), "{sql}");
}
