//! `FOREIGN KEY` constraints for every `belongs_to` (ADR 0021): the schema that `sync_schema`,
//! `baseline` and `diff` write, and the delete rules that go with it. Shared by the SQLite test
//! (`fk_constraints.rs`) and the PostgreSQL lane (`postgres.rs`), so both run the same cases.

#![allow(dead_code)]

use std::collections::BTreeSet;

use onrush_orm::migrations;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, toasty};

/// The parent of most cases. `books` is declared, so onrush cascades through it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_authors"]
pub struct FkAuthor {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[has_many(pair = author)]
    pub books: onrush_orm::HasMany<FkBook>,
}

/// A required key to `FkAuthor` (cascaded) and a nullable one (`editor`, one-sided: no
/// `has_many` on the parent, so only the database detaches it).
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_books"]
pub struct FkBook {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
    #[index]
    pub author_id: Uuid,
    #[index]
    pub editor_id: Option<Uuid>,
    #[belongs_to(key = author_id, references = id)]
    pub author: onrush_orm::BelongsTo<FkAuthor>,
    #[belongs_to(key = editor_id, references = id)]
    pub editor: onrush_orm::BelongsTo<Option<FkAuthor>>,
    #[has_many(pair = book)]
    pub notes: onrush_orm::HasMany<FkNote>,
}

/// A grandchild: author, book, note.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_notes"]
pub struct FkNote {
    #[key]
    #[auto]
    pub id: Uuid,
    pub body: String,
    #[index]
    pub book_id: Uuid,
    #[belongs_to(key = book_id, references = id)]
    pub book: onrush_orm::BelongsTo<FkBook>,
}

/// A one-sided required key: `FkAuthor` declares no `has_many` for it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_loose"]
pub struct FkLoose {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[index]
    pub author_id: Uuid,
    #[belongs_to(key = author_id, references = id)]
    pub author: onrush_orm::BelongsTo<FkAuthor>,
}

/// A tree: a self reference.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_nodes"]
pub struct FkNode {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[index]
    pub parent_id: Option<Uuid>,
    #[belongs_to(key = parent_id, references = id)]
    pub parent: onrush_orm::BelongsTo<Option<FkNode>>,
    #[has_many(pair = parent)]
    pub children: onrush_orm::HasMany<FkNode>,
}

/// Two tables that point at each other (a cycle).
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_lefts"]
pub struct FkLeft {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[index]
    pub right_id: Option<Uuid>,
    #[belongs_to(key = right_id, references = id)]
    pub right: onrush_orm::BelongsTo<Option<FkRight>>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_rights"]
pub struct FkRight {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[index]
    pub left_id: Option<Uuid>,
    #[belongs_to(key = left_id, references = id)]
    pub left: onrush_orm::BelongsTo<Option<FkLeft>>,
}

/// A required `has_one` pair: Toasty creates both in one call, so no constraint can hold it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_accounts"]
pub struct FkAccount {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[has_one(pair = account)]
    pub badge: onrush_orm::HasOne<FkBadge>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_badges"]
pub struct FkBadge {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[unique]
    pub account_id: Uuid,
    #[belongs_to(key = account_id, references = id)]
    pub account: onrush_orm::BelongsTo<FkAccount>,
}

/// An `i64` parent and child: Toasty's nested create inserts the parent first here, because
/// the child needs the key the database assigns.
#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_shelves"]
pub struct FkShelf {
    #[key]
    #[auto]
    pub id: i64,
    pub name: String,
    #[has_many(pair = shelf)]
    pub items: onrush_orm::HasMany<FkItem>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "fk_items"]
pub struct FkItem {
    #[key]
    #[auto]
    pub id: i64,
    pub name: String,
    #[index]
    pub shelf_id: i64,
    #[belongs_to(key = shelf_id, references = id)]
    pub shelf: onrush_orm::BelongsTo<FkShelf>,
}

pub const TABLES: [&str; 11] = [
    "fk_items",
    "fk_shelves",
    "fk_notes",
    "fk_books",
    "fk_loose",
    "fk_badges",
    "fk_accounts",
    "fk_nodes",
    "fk_lefts",
    "fk_rights",
    "fk_authors",
];

/// A builder with every model of this file.
pub fn register(builder: onrush_orm::RepoBuilder) -> onrush_orm::RepoBuilder {
    builder
        .register::<FkAuthor>()
        .register::<FkBook>()
        .register::<FkNote>()
        .register::<FkLoose>()
        .register::<FkNode>()
        .register::<FkLeft>()
        .register::<FkRight>()
        .register::<FkAccount>()
        .register::<FkBadge>()
        .register::<FkShelf>()
        .register::<FkItem>()
}

/// Run raw SQL on one connection.
pub async fn run(repo: &Repo, sql: &str) -> onrush_orm::Result<()> {
    let mut conn = repo
        .db()
        .connection()
        .await
        .map_err(onrush_orm::map_toasty_err)?;
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .map(|_| ())
        .map_err(onrush_orm::map_toasty_err)
}

/// Drop every table of the fixture, on either backend.
pub async fn reset(repo: &Repo) {
    for table in TABLES.iter().chain(["schema_migrations"].iter()) {
        // PostgreSQL needs `CASCADE` for the cycle; SQLite does not parse it.
        let cascade = if repo.sql_backend() == Ok(onrush_orm::SqlBackend::Postgres) {
            " CASCADE"
        } else {
            ""
        };
        run(repo, &format!("DROP TABLE IF EXISTS \"{table}\"{cascade}"))
            .await
            .unwrap();
    }
}

fn text<T: std::fmt::Debug>(r: onrush_orm::Result<T>) -> String {
    format!("{}", r.expect_err("expected an error"))
}

/// The live foreign keys of the fixture, as `table.column->parent`.
pub async fn live_keys(repo: &Repo) -> BTreeSet<String> {
    let pg = repo.sql_backend() == Ok(onrush_orm::SqlBackend::Postgres);
    let mut conn = repo.db().connection().await.unwrap();
    let mut keys = BTreeSet::new();
    for table in TABLES {
        let sql = if pg {
            format!(
                "SELECT a.attname::text, p.relname::text FROM pg_constraint c \
                 JOIN pg_class t ON t.oid = c.conrelid JOIN pg_class p ON p.oid = c.confrelid \
                 JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1] \
                 WHERE c.contype = 'f' AND t.relname = '{table}'"
            )
        } else {
            format!("SELECT \"from\", \"table\" FROM pragma_foreign_key_list('{table}')")
        };
        let rows = toasty::sql::query(sql)
            .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
            .exec(&mut conn)
            .await
            .unwrap();
        for row in rows {
            let text = format!("{row:?}");
            let strings: Vec<&str> = text.split('"').skip(1).step_by(2).collect();
            if let [column, parent] = strings[..] {
                keys.insert(format!("{table}.{column}->{parent}"));
            }
        }
    }
    keys
}

async fn author(repo: &Repo, name: &str) -> FkAuthor {
    repo.create_with(Changeset::<FkAuthor>::new().put(FkAuthor::NAME, name))
        .await
        .unwrap()
}

async fn book(repo: &Repo, author: Uuid, title: &str) -> FkBook {
    repo.create_with(
        Changeset::<FkBook>::new()
            .put(FkBook::TITLE, title)
            .put(FkBook::AUTHOR_ID, author),
    )
    .await
    .unwrap()
}

/// The keys `sync_schema` writes for the fixture (the required `has_one` pair has none).
pub fn expected_keys() -> BTreeSet<String> {
    [
        "fk_books.author_id->fk_authors",
        "fk_books.editor_id->fk_authors",
        "fk_notes.book_id->fk_books",
        "fk_loose.author_id->fk_authors",
        "fk_nodes.parent_id->fk_nodes",
        "fk_lefts.right_id->fk_rights",
        "fk_rights.left_id->fk_lefts",
        "fk_items.shelf_id->fk_shelves",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// A fresh database: `sync_schema` writes the keys, and the database enforces them.
pub async fn schema_and_enforcement(repo: &Repo) {
    reset(repo).await;
    repo.sync_schema().await.unwrap();
    assert_eq!(live_keys(repo).await, expected_keys());
    repo.check_schema().await.unwrap();

    // A raw delete of a parent that still has children is refused, and nothing is lost.
    let a = author(repo, "raw").await;
    let b = book(repo, a.id, "kept").await;
    let err = run(repo, "DELETE FROM \"fk_authors\" WHERE \"name\" = 'raw'")
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::BadRequest(_)),
        "a foreign key violation is a 400: {err:?}"
    );
    assert!(repo.fetch::<FkAuthor>(a.id).await.unwrap().is_some());
    assert!(repo.fetch::<FkBook>(b.id).await.unwrap().is_some());

    // A write that names no parent is refused.
    let dangling = repo
        .create_with(
            Changeset::<FkBook>::new()
                .put(FkBook::TITLE, "orphan")
                .put(FkBook::AUTHOR_ID, Uuid::new_v4()),
        )
        .await;
    assert!(
        matches!(dangling, Err(Error::BadRequest(_))),
        "{dangling:?}"
    );
    let moved = repo
        .update_with::<FkBook>(
            b.id,
            Changeset::new().put(FkBook::AUTHOR_ID, Uuid::new_v4()),
        )
        .await;
    assert!(moved.is_err(), "moving a child to no parent is refused");

    // A nullable key is detached by a raw delete: the database does what onrush does.
    let editor = author(repo, "editor").await;
    let edited = repo
        .create_with(
            Changeset::<FkBook>::new()
                .put(FkBook::TITLE, "edited")
                .put(FkBook::AUTHOR_ID, a.id)
                .put(FkBook::EDITOR_ID, Some(editor.id)),
        )
        .await
        .unwrap();
    run(repo, "DELETE FROM \"fk_authors\" WHERE \"name\" = 'editor'")
        .await
        .unwrap();
    let edited = repo.fetch::<FkBook>(edited.id).await.unwrap().unwrap();
    assert_eq!(edited.editor_id, None, "SET NULL detached the book");
}

/// onrush's own delete paths keep working with the constraints on.
pub async fn cascades(repo: &Repo) {
    reset(repo).await;
    repo.sync_schema().await.unwrap();

    // `destroy` follows the declared `has_many` chain: author, books, notes.
    let a = author(repo, "a1").await;
    let b = book(repo, a.id, "b1").await;
    repo.create_with(
        Changeset::<FkNote>::new()
            .put(FkNote::BODY, "n1")
            .put(FkNote::BOOK_ID, b.id),
    )
    .await
    .unwrap();
    assert!(repo.destroy::<FkAuthor>(a.id).await.unwrap());
    assert_eq!(repo.list::<FkBook>().await.unwrap().len(), 0);
    assert_eq!(repo.list::<FkNote>().await.unwrap().len(), 0);

    // The bulk delete takes the same path (a temporary table on PostgreSQL).
    for n in 0..3 {
        let a = author(repo, &format!("bulk{n}")).await;
        let b = book(repo, a.id, "t").await;
        repo.create_with(
            Changeset::<FkNote>::new()
                .put(FkNote::BODY, "n")
                .put(FkNote::BOOK_ID, b.id),
        )
        .await
        .unwrap();
    }
    let gone = repo
        .query::<FkAuthor>()
        .filter(FkAuthor::NAME.like("bulk%"))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(gone, 3);
    assert_eq!(repo.list::<FkBook>().await.unwrap().len(), 0);
    assert_eq!(repo.list::<FkNote>().await.unwrap().len(), 0);

    // A tree through a nullable self reference detaches: the children outlive their parent.
    let root = repo
        .create_with(Changeset::<FkNode>::new().put(FkNode::NAME, "root"))
        .await
        .unwrap();
    let mid = repo
        .create_with(
            Changeset::<FkNode>::new()
                .put(FkNode::NAME, "mid")
                .put(FkNode::PARENT_ID, Some(root.id)),
        )
        .await
        .unwrap();
    let leaf = repo
        .create_with(
            Changeset::<FkNode>::new()
                .put(FkNode::NAME, "leaf")
                .put(FkNode::PARENT_ID, Some(mid.id)),
        )
        .await
        .unwrap();
    assert!(repo.destroy::<FkNode>(root.id).await.unwrap());
    let mid = repo.fetch::<FkNode>(mid.id).await.unwrap().unwrap();
    assert_eq!(
        mid.parent_id, None,
        "the child of a destroyed node is detached"
    );
    assert_eq!(repo.list::<FkNode>().await.unwrap().len(), 2);
    // A bulk delete of a node and its child in one statement works (the check is at the end of
    // the statement, so the order of the rows does not matter).
    let gone = repo
        .query::<FkNode>()
        .filter(FkNode::ID.is_in([mid.id, leaf.id]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(gone, 2);
    assert_eq!(repo.list::<FkNode>().await.unwrap().len(), 0);

    // A cycle: both tables exist, and each key holds.
    let left = repo
        .create_with(Changeset::<FkLeft>::new().put(FkLeft::NAME, "l"))
        .await
        .unwrap();
    let right = repo
        .create_with(
            Changeset::<FkRight>::new()
                .put(FkRight::NAME, "r")
                .put(FkRight::LEFT_ID, Some(left.id)),
        )
        .await
        .unwrap();
    repo.update_with::<FkLeft>(
        left.id,
        Changeset::new().put(FkLeft::RIGHT_ID, Some(right.id)),
    )
    .await
    .unwrap();
    // Both keys are nullable, so a raw delete detaches the other side (SET NULL).
    run(repo, "DELETE FROM \"fk_lefts\" WHERE \"name\" = 'l'")
        .await
        .unwrap();
    let right = repo.fetch::<FkRight>(right.id).await.unwrap().unwrap();
    assert_eq!(right.left_id, None);
}

/// A one-sided required key: onrush does not know the child, so the delete fails, and
/// nothing is orphaned (it used to succeed and leave the child behind).
pub async fn one_sided(repo: &Repo) {
    reset(repo).await;
    repo.sync_schema().await.unwrap();
    let a = author(repo, "one-sided").await;
    repo.create_with(
        Changeset::<FkLoose>::new()
            .put(FkLoose::LABEL, "child")
            .put(FkLoose::AUTHOR_ID, a.id),
    )
    .await
    .unwrap();
    // A refusal is a 409 that names what blocks it (R3-B2), never the raw driver text.
    let single = repo.destroy::<FkAuthor>(a.id).await.unwrap_err();
    assert_eq!(single.status_code(), 409, "{single}");
    assert_eq!(
        single.public_detail().unwrap(),
        "FkAuthor is still used by 1 fk loose"
    );
    let purge = repo.purge::<FkAuthor>(a.id).await.unwrap_err();
    assert_eq!(purge.status_code(), 409, "{purge}");
    assert!(purge.to_string().contains("1 fk loose"), "{purge}");
    let bulk = repo.query::<FkAuthor>().destroy_all().await.unwrap_err();
    assert_eq!(bulk.status_code(), 409, "{bulk}");
    assert!(bulk.to_string().contains("1 fk loose"), "{bulk}");
    let purged = repo
        .query::<FkAuthor>()
        .filter(FkAuthor::ID.eq(a.id))
        .purge_all()
        .await
        .unwrap_err();
    assert_eq!(purged.status_code(), 409, "{purged}");
    // Inside a transaction the refusal is the same, and the transaction stays usable.
    let in_tx = repo
        .transaction(async |tx| {
            let refused = tx.destroy::<FkAuthor>(a.id).await.unwrap_err();
            assert_eq!(refused.status_code(), 409);
            tx.count::<FkAuthor>().await
        })
        .await;
    assert_eq!(in_tx.unwrap(), 1);
    // The count follows the rows: two children, and a second table.
    repo.create_with(
        Changeset::<FkLoose>::new()
            .put(FkLoose::LABEL, "two")
            .put(FkLoose::AUTHOR_ID, a.id),
    )
    .await
    .unwrap();
    let two = repo.destroy::<FkAuthor>(a.id).await.unwrap_err();
    assert_eq!(
        two.public_detail().unwrap(),
        "FkAuthor is still used by 2 fk looses"
    );
    assert!(repo.fetch::<FkAuthor>(a.id).await.unwrap().is_some());
    assert_eq!(repo.list::<FkLoose>().await.unwrap().len(), 2);
    // A dangling key on insert stays a 400.
    let dangling = repo
        .create_with(
            Changeset::<FkLoose>::new()
                .put(FkLoose::LABEL, "x")
                .put(FkLoose::AUTHOR_ID, Uuid::now_v7()),
        )
        .await
        .unwrap_err();
    assert_eq!(dangling.status_code(), 400, "{dangling}");
    // Removing the child first lets the parent go.
    repo.query::<FkLoose>().destroy_all().await.unwrap();
    assert!(repo.destroy::<FkAuthor>(a.id).await.unwrap());
}

/// A required `has_one` pair has no key, and Toasty's nested create still works.
pub async fn has_one_pair(repo: &Repo) {
    reset(repo).await;
    repo.sync_schema().await.unwrap();
    assert!(
        !live_keys(repo)
            .await
            .iter()
            .any(|k| k.starts_with("fk_badges")),
        "a required has_one pair gets no constraint"
    );
    let mut conn = repo.db().connection().await.unwrap();
    FkAccount::create()
        .name("acct")
        .badge(FkBadge::create().tag("tag"))
        .exec(&mut conn)
        .await
        .unwrap();
}

/// Which of Toasty's nested creates a constraint allows (ADR 0021, section 7). Toasty orders the
/// inserts of one builder call by data dependency, not by relation:
///
/// - a parent with an `#[auto] Uuid` key and its `has_many` (or optional `has_one`) children:
///   the key is known before the insert, so the children go first and the constraint refuses;
/// - a parent with an `#[auto] i64` key: the children need the key the database assigns, so
///   the parent goes first;
/// - a child that creates its parent through the `belongs_to` setter: the parent goes first.
///
/// If a Toasty upgrade fixes the order, the first assertion fails: update the docs then.
pub async fn nested_creates(repo: &Repo) {
    reset(repo).await;
    repo.sync_schema().await.unwrap();
    let mut conn = repo.db().connection().await.unwrap();

    let refused = FkAuthor::create()
        .name("nested")
        .books([FkBook::create().title("first")])
        .exec(&mut conn)
        .await
        .map_err(onrush_orm::map_toasty_err);
    assert!(
        matches!(refused, Err(Error::BadRequest(_))),
        "Toasty inserts the children of a uuid parent first: {:?}",
        refused.as_ref().err()
    );
    drop(conn);
    assert!(
        repo.list::<FkAuthor>().await.unwrap().is_empty(),
        "nothing was written"
    );
    assert!(
        repo.list::<FkBook>().await.unwrap().is_empty(),
        "nothing was written"
    );

    let mut conn = repo.db().connection().await.unwrap();
    let book = FkBook::create()
        .title("child first")
        .author(FkAuthor::create().name("created by the child"))
        .exec(&mut conn)
        .await
        .expect("a belongs_to create inserts the parent first");
    let shelf = FkShelf::create()
        .name("i64")
        .items([FkItem::create().name("a"), FkItem::create().name("b")])
        .exec(&mut conn)
        .await
        .expect("an i64 parent is inserted before its children");
    drop(conn);
    assert!(
        repo.fetch::<FkAuthor>(book.author_id)
            .await
            .unwrap()
            .is_some()
    );
    let items = repo
        .query::<FkItem>()
        .filter(FkItem::SHELF_ID.eq(shelf.id))
        .count()
        .await
        .unwrap();
    assert_eq!(items, 2);
}

/// `foreign_keys(false)` writes and checks nothing.
pub async fn switched_off(url: &str) {
    let repo = register(Repo::builder().foreign_keys(false))
        .connect(url)
        .await
        .unwrap();
    reset(&repo).await;
    repo.sync_schema().await.unwrap();
    assert!(live_keys(&repo).await.is_empty());
    let plan = migrations::baseline_plan(&repo).unwrap().to_sql();
    assert!(!plan.contains("FOREIGN KEY"), "{plan}");
}

/// `baseline_plan` and `diff` write what `sync_schema` writes, parents first, and a cycle
/// closes with an `ALTER TABLE` on PostgreSQL.
pub async fn baseline_sql(repo: &Repo, pg: bool) {
    reset(repo).await;
    let sql = migrations::baseline_plan(repo).unwrap().to_sql();
    let at = |needle: &str| {
        sql.find(needle)
            .unwrap_or_else(|| panic!("`{needle}` is missing from:\n{sql}"))
    };
    assert!(at("CREATE TABLE \"fk_authors\"") < at("CREATE TABLE \"fk_books\""));
    assert!(at("CREATE TABLE \"fk_books\"") < at("CREATE TABLE \"fk_notes\""));
    assert!(sql.contains(
        "CONSTRAINT \"fk_books_author_id_fkey\" FOREIGN KEY (\"author_id\") \
         REFERENCES \"fk_authors\" (\"id\") ON DELETE NO ACTION"
    ));
    assert!(sql.contains(
        "CONSTRAINT \"fk_books_editor_id_fkey\" FOREIGN KEY (\"editor_id\") \
         REFERENCES \"fk_authors\" (\"id\") ON DELETE SET NULL"
    ));
    assert!(sql.contains(
        "CONSTRAINT \"fk_nodes_parent_id_fkey\" FOREIGN KEY (\"parent_id\") \
         REFERENCES \"fk_nodes\" (\"id\") ON DELETE SET NULL"
    ));
    assert!(!sql.contains("fk_badges_account_id_fkey"), "{sql}");
    if pg {
        // The later table of the cycle carries the `ALTER TABLE`; the earlier one has its
        // key inline.
        assert_eq!(sql.matches("ADD CONSTRAINT").count(), 1, "{sql}");
        assert_eq!(sql.matches("FOREIGN KEY").count(), 8, "{sql}");
    } else {
        assert_eq!(sql.matches("ADD CONSTRAINT").count(), 0, "{sql}");
        assert_eq!(sql.matches("FOREIGN KEY").count(), 8, "{sql}");
    }
    // The down file drops a cycle key before the table it points at.
    let down = migrations::baseline_plan(repo).unwrap().to_down_sql();
    if pg {
        assert!(down.contains("DROP CONSTRAINT"), "{down}");
        let drop_key = down.find("DROP CONSTRAINT").unwrap();
        assert!(drop_key < down.find("DROP TABLE \"fk_lefts\"").unwrap().max(drop_key));
    }

    // The plan runs: a database built from the baseline has the same keys.
    let dir = onrush_test::unique_temp_dir("orm-fk-baseline");
    let report = migrations::baseline(repo, &dir, "baseline", false)
        .await
        .unwrap();
    migrations::migrate(repo, &dir).await.unwrap();
    assert_eq!(live_keys(repo).await, expected_keys(), "{:?}", report.path);
    assert!(migrations::diff(repo).await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A database that an older onrush created (Toasty's own `CREATE TABLE`, no keys): it boots
/// with a warning, `diff` plans the keys, and on PostgreSQL the migration adds them.
pub async fn old_database(repo: &Repo, pg: bool) {
    reset(repo).await;
    repo.db().push_schema().await.unwrap();
    assert!(live_keys(repo).await.is_empty());
    // The boot check tolerates the missing keys.
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.unwrap();

    let plan = migrations::diff(repo).await.unwrap();
    let sql = plan.to_sql();
    assert!(!plan.is_empty(), "the missing keys are a plan");
    if pg {
        assert!(
            sql.contains("ADD CONSTRAINT \"fk_books_author_id_fkey\""),
            "{sql}"
        );
        assert!(sql.contains("NOT VALID"), "{sql}");
        assert!(
            sql.contains("VALIDATE CONSTRAINT \"fk_books_author_id_fkey\""),
            "{sql}"
        );
        assert!(sql.contains("-- review:"), "{sql}");
        assert!(
            plan.summary().contains("foreign key add"),
            "{}",
            plan.summary()
        );
    } else {
        // SQLite cannot add a constraint to a table: the plan rebuilds each table, in one file
        // that runs outside the transaction of `migrate` and checks the keys before it commits.
        assert!(!sql.contains("ADD CONSTRAINT"), "{sql}");
        assert!(
            sql.starts_with("PRAGMA foreign_keys = OFF;\nBEGIN;"),
            "{sql}"
        );
        assert!(
            sql.ends_with("PRAGMA foreign_key_check;\nCOMMIT;\nPRAGMA foreign_keys = ON;\n"),
            "{sql}"
        );
        assert!(plan.runs_outside_transaction());
        assert!(sql.contains("CREATE TABLE \"fk_books__rush_new\""), "{sql}");
        assert!(
            sql.contains("ALTER TABLE \"fk_books__rush_new\" RENAME TO \"fk_books\""),
            "{sql}"
        );
        assert!(
            plan.summary().contains("table rebuild"),
            "{}",
            plan.summary()
        );
    }

    // An orphan blocks the validation, and the migration rolls back whole.
    let a = author(repo, "old").await;
    let b = book(repo, a.id, "old").await;
    run(repo, "DELETE FROM \"fk_authors\" WHERE \"name\" = 'old'")
        .await
        .unwrap();
    let dir = onrush_test::unique_temp_dir("orm-fk-old");
    let path = migrations::write_migration(&dir, "add_foreign_keys", &plan).unwrap();
    let down = std::fs::read_to_string(path.with_extension("down.sql")).unwrap();
    if pg {
        assert!(
            down.contains("DROP CONSTRAINT \"fk_books_author_id_fkey\""),
            "{down}"
        );
    } else {
        let up = std::fs::read_to_string(&path).unwrap();
        assert_eq!(up.lines().next(), Some(migrations::NO_TRANSACTION_MARKER));
        assert_eq!(down.lines().next(), Some(migrations::NO_TRANSACTION_MARKER));
    }
    assert!(!down.contains("irreversible"), "{down}");
    let failed = text(migrations::migrate(repo, &dir).await);
    assert!(
        failed.to_ascii_lowercase().contains("foreign key"),
        "{failed}"
    );
    assert!(
        live_keys(repo).await.is_empty(),
        "the failed migration changed nothing"
    );
    if !pg {
        // The file left the keys on, and no table behind.
        assert!(failed.contains("outside a transaction"), "{failed}");
        run(repo, "DELETE FROM \"fk_books\" WHERE 1 = 0")
            .await
            .unwrap();
        assert!(
            run(repo, "DELETE FROM \"fk_books__rush_new\" WHERE 1 = 0")
                .await
                .is_err(),
            "the rebuild's transaction rolled back"
        );
        let again = text(migrations::migrate(repo, &dir).await);
        assert!(again.contains("foreign key"), "{again}");
    }

    // Fix the data, apply, and the database refuses what it allowed.
    run(
        repo,
        &format!("DELETE FROM \"fk_books\" WHERE \"title\" = '{}'", "old"),
    )
    .await
    .unwrap();
    let _ = b;
    migrations::migrate(repo, &dir).await.unwrap();
    assert_eq!(live_keys(repo).await, expected_keys());
    assert!(migrations::diff(repo).await.unwrap().is_empty());
    let a = author(repo, "new").await;
    book(repo, a.id, "new").await;
    let err = run(repo, "DELETE FROM \"fk_authors\" WHERE \"name\" = 'new'")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::BadRequest(_)), "{err:?}");

    // Rolling back removes the keys again.
    migrations::rollback(repo, &dir, 1).await.unwrap();
    assert!(live_keys(repo).await.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

pub async fn sqlite_repo() -> Repo {
    register(Repo::builder())
        .connect("sqlite::memory:")
        .await
        .unwrap()
}
