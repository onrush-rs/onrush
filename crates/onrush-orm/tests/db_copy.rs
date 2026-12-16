//! `copy_database` (ADR 0037): SQLite to SQLite always, and SQLite to PostgreSQL and back when
//! `TEST_DATABASE_URL` names a PostgreSQL database and the crate has `--features postgres`.

use std::collections::BTreeMap;

use onrush_orm::copy::{CopyOptions, copy_database};
use onrush_orm::uuid::Uuid;
use onrush_orm::{BelongsTo, Decimal, HasMany, Repo, Resource, SortDir, toasty};

/// A shop: uuid key, an exact decimal, a date-time, a bool and a nullable column.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cp_shops"]
pub struct CpShop {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[rush(scale = 2)]
    pub balance: Decimal,
    #[rush(datetime)]
    pub opened_at: i64,
    pub active: bool,
    pub motto: Option<String>,
    #[has_many]
    pub orders: HasMany<CpOrder>,
}

/// An order: numbered for each shop, audited, soft-deleted, a child of a shop.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cp_orders"]
#[rush(audited)]
#[unique(shop_id, number)]
pub struct CpOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(readonly)]
    #[index]
    pub shop_id: Uuid,
    #[rush(sequence(scope = shop_id))]
    pub number: i64,
    pub note: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[belongs_to(key = shop_id, references = id)]
    pub cp_shop: BelongsTo<CpShop>,
}

/// A tag: an `i64` key and a float.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cp_tags"]
pub struct CpTag {
    #[key]
    #[auto]
    pub id: i64,
    #[unique]
    pub label: String,
    pub weight: f64,
}

/// A model that the second repo of the mismatch test lacks.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cp_lonely"]
pub struct CpLonely {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
}

/// The awkward values: 28-digit decimals, the ends of `i64`, extreme floats, unicode and a
/// large text, and `NULL`s of each kind.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cp_edges"]
pub struct CpEdge {
    #[key]
    #[auto]
    pub id: i64,
    pub exact: Decimal,
    pub maybe_exact: Option<Decimal>,
    pub big: i64,
    pub ratio: f64,
    pub words: String,
    pub maybe_ref: Option<Uuid>,
    pub flag: bool,
}

/// A table that references itself: a node and its parent.
#[derive(Clone, toasty::Model, Resource)]
#[table = "cp_nodes"]
pub struct CpNode {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[index]
    pub parent_id: Option<Uuid>,
    #[belongs_to(key = parent_id, references = id)]
    pub parent: BelongsTo<Option<CpNode>>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn builder() -> onrush_orm::RepoBuilder {
    Repo::builder()
        .register::<CpShop>()
        .register::<CpOrder>()
        .register::<CpTag>()
        .audit_trail()
}

fn sqlite_url(name: &str) -> (String, std::path::PathBuf) {
    let path = onrush_test::unique_temp_dir(name).with_extension("sqlite");
    (format!("sqlite:{}", path.display()), path)
}

async fn sqlite_repo(url: &str) -> Repo {
    let repo = builder().connect(url).await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn order(repo: &Repo, shop: Uuid, note: &str) -> CpOrder {
    repo.create_with::<CpOrder>(
        CpOrder::changeset(&params(&[("note", note)])).put(CpOrder::SHOP_ID, shop),
    )
    .await
    .unwrap()
}

/// Rows for every kind of value, with the awkward ones: a trailing-zero decimal, a negative
/// timestamp, a `NULL`, a soft-deleted row, a scoped sequence in use.
async fn fill(repo: &Repo) {
    let mut shops = Vec::new();
    for (name, balance, opened, motto) in [
        ("north", "19.90", "1700000000", Some("open late")),
        ("south", "-0.05", "-86400", None),
    ] {
        let mut p = params(&[("name", name), ("balance", balance), ("opened_at", opened)]);
        if let Some(m) = motto {
            p.insert("motto".into(), m.into());
        }
        let shop = repo
            .create_with::<CpShop>(CpShop::changeset(&p).put(CpShop::ACTIVE, name == "north"))
            .await
            .unwrap();
        shops.push(shop);
    }
    let (north, south) = (shops[0].id, shops[1].id);
    order(repo, north, "a").await;
    let doomed = order(repo, north, "b").await;
    order(repo, north, "c").await;
    order(repo, south, "d").await;
    assert!(repo.destroy::<CpOrder>(doomed.id).await.unwrap());
    for (label, weight) in [("red", "1.5"), ("blue", "0.25"), ("green", "-3")] {
        repo.create::<CpTag>(&params(&[("label", label), ("weight", weight)]))
            .await
            .unwrap();
    }
}

/// Every row of every table, as JSON, in key order.
async fn dump(repo: &Repo) -> serde_json::Value {
    let shops = repo
        .query::<CpShop>()
        .order_by(CpShop::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    let orders = repo
        .query::<CpOrder>()
        .with_trashed()
        .order_by(CpOrder::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    let tags = repo
        .query::<CpTag>()
        .order_by(CpTag::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    let audit = repo.audit_entries().all().await.unwrap();
    serde_json::json!({
        "shops": shops, "orders": orders, "tags": tags, "audit": audit,
    })
}

/// A create takes the next sequence number and the next key, and an audited write succeeds.
async fn writes_continue(repo: &Repo) {
    let shop = repo
        .query::<CpShop>()
        .filter(CpShop::NAME.eq("north".to_string()))
        .first()
        .await
        .unwrap()
        .unwrap();
    // North used 1, 2 (soft-deleted) and 3: the next number is 4, not 1.
    let next = order(repo, shop.id, "after the copy").await;
    assert_eq!(next.number, 4, "the sequence counter was copied");
    let log = repo.audit_log::<CpOrder>(next.id).await.unwrap();
    assert_eq!(log.len(), 1, "an audited write succeeds after the copy");
    let tag = repo
        .create::<CpTag>(&params(&[("label", "new"), ("weight", "1")]))
        .await
        .unwrap();
    assert_eq!(
        tag.id, 4,
        "the integer key goes on after the largest copied one"
    );
}

fn remove(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = path.to_path_buf().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn sqlite_to_sqlite_keeps_every_value_and_the_counters() {
    let (src_url, src_path) = sqlite_url("db-copy-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-dst");
    let source = sqlite_repo(&src_url).await;
    let target = sqlite_repo(&dst_url).await;
    fill(&source).await;

    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = lines.clone();
    let report = copy_database(
        &source,
        &target,
        CopyOptions::new()
            .batch_rows(2)
            .on_progress(move |t| seen.lock().unwrap().push((t.table.clone(), t.rows))),
    )
    .await
    .unwrap();

    assert_eq!(dump(&source).await, dump(&target).await);
    let by_table: BTreeMap<_, _> = report
        .tables
        .iter()
        .map(|t| (t.table.as_str(), t.rows))
        .collect();
    assert_eq!(by_table["cp_shops"], 2);
    assert_eq!(by_table["cp_orders"], 4, "the soft-deleted row is copied");
    assert_eq!(by_table["cp_tags"], 3);
    assert_eq!(
        by_table["onrush_audit"],
        4 + 1,
        "four creates and one destroy"
    );
    assert_eq!(by_table["rush_sequences"], 2);
    assert_eq!(
        lines.lock().unwrap().len(),
        report.tables.len(),
        "one line for each table"
    );
    assert!(
        report.tables.iter().position(|t| t.table == "cp_shops")
            < report.tables.iter().position(|t| t.table == "cp_orders"),
        "a parent is copied before its children"
    );

    writes_continue(&target).await;

    // A target with rows is refused, and a refusal changes nothing.
    let before = dump(&target).await;
    let again = copy_database(&source, &target, CopyOptions::new()).await;
    let message = again.unwrap_err().to_string();
    assert!(message.contains("already has rows"), "{message}");
    assert_eq!(dump(&target).await, before);

    // `--truncate` replaces the rows.
    copy_database(&source, &target, CopyOptions::new().truncate(true))
        .await
        .unwrap();
    assert_eq!(dump(&source).await, dump(&target).await);

    remove(&src_path);
    remove(&dst_path);
}

#[tokio::test]
async fn a_failed_copy_leaves_the_target_as_it_was() {
    let (src_url, src_path) = sqlite_url("db-copy-fail-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-fail-dst");
    let source = sqlite_repo(&src_url).await;
    let target = sqlite_repo(&dst_url).await;
    fill(&source).await;

    // An order whose shop does not exist: the source database was written with the keys off.
    let mut conn = source.db().connection().await.unwrap();
    toasty::sql::statement("PRAGMA foreign_keys = OFF")
        .exec(&mut conn)
        .await
        .unwrap();
    toasty::sql::statement(
        "INSERT INTO cp_orders (id, shop_id, number, note, deleted_at) \
         VALUES (x'00000000000000000000000000000001', x'00000000000000000000000000000002', 1, 'orphan', NULL)",
    )
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);

    // The copy fills the tables, finds the orphan at the end and rolls everything back.
    let message = copy_database(&source, &target, CopyOptions::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("foreign key"), "{message}");
    assert_eq!(
        target.count::<CpShop>().await.unwrap(),
        0,
        "nothing was committed"
    );
    assert_eq!(target.count::<CpTag>().await.unwrap(), 0);
    // The target is usable at once: the keys of its connection are on again.
    let mut conn = target.db().connection().await.unwrap();
    let rows = toasty::sql::query("SELECT foreign_keys FROM pragma_foreign_keys")
        .column_types([toasty::stmt::Type::I64])
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    drop(conn);

    remove(&src_path);
    remove(&dst_path);
}

#[tokio::test]
async fn repos_with_different_models_are_refused() {
    let (a_url, a_path) = sqlite_url("db-copy-model-a");
    let (b_url, b_path) = sqlite_url("db-copy-model-b");
    let a = sqlite_repo(&a_url).await;
    let b = builder()
        .register::<CpLonely>()
        .connect(&b_url)
        .await
        .unwrap();
    b.sync_schema().await.unwrap();
    let message = copy_database(&a, &b, CopyOptions::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("different models"), "{message}");
    assert!(message.contains("cp_lonely"), "{message}");
    remove(&a_path);
    remove(&b_path);
}

#[tokio::test]
async fn the_same_database_is_refused() {
    let (url, path) = sqlite_url("db-copy-same");
    let a = sqlite_repo(&url).await;
    let b = builder().connect(&url).await.unwrap();
    let message = copy_database(&a, &b, CopyOptions::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("same database"), "{message}");
    remove(&path);
}

/// Jobs are copied when both sides have the table; the rest of the source is listed.
#[tokio::test]
async fn the_jobs_table_and_the_left_out_tables() {
    let (src_url, src_path) = sqlite_url("db-copy-jobs-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-jobs-dst");
    let source = sqlite_repo(&src_url).await;
    let target = sqlite_repo(&dst_url).await;
    let ddl = "CREATE TABLE onrush_jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, \
               attempt BIGINT NOT NULL DEFAULT 0, error TEXT)";
    for repo in [&source, &target] {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(ddl).exec(&mut conn).await.unwrap();
    }
    let mut conn = source.db().connection().await.unwrap();
    toasty::sql::statement(
        "INSERT INTO onrush_jobs (id, name, attempt, error) VALUES (7, 'send', 2, NULL), (9, 'sweep', 0, 'boom')",
    )
    .exec(&mut conn)
    .await
    .unwrap();
    toasty::sql::statement(
        "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
    )
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);

    let report = copy_database(&source, &target, CopyOptions::new())
        .await
        .unwrap();
    assert!(
        report
            .tables
            .iter()
            .any(|t| t.table == "onrush_jobs" && t.rows == 2)
    );
    // `sync_schema` made the idempotency table (onrush-web registers it in this binary).
    assert_eq!(
        report.not_copied,
        vec![
            "onrush_idempotency_keys".to_string(),
            "schema_migrations".to_string()
        ]
    );

    let mut conn = target.db().connection().await.unwrap();
    let rows = toasty::sql::query("SELECT id, name, attempt, error FROM onrush_jobs ORDER BY id")
        .column_types([
            toasty::stmt::Type::I64,
            toasty::stmt::Type::String,
            toasty::stmt::Type::I64,
            toasty::stmt::Type::String,
        ])
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    drop(conn);

    // `skip_table` leaves it out.
    let skipped = copy_database(
        &source,
        &target,
        CopyOptions::new().truncate(true).skip_table("onrush_jobs"),
    )
    .await
    .unwrap();
    assert!(skipped.tables.iter().all(|t| t.table != "onrush_jobs"));
    assert!(skipped.not_copied.contains(&"onrush_jobs".to_string()));
    remove(&src_path);
    remove(&dst_path);
}

// --- Safety: the same database, a swapped direction, a write during the copy ------------------

/// `sqlite:a.db` and `sqlite:./a.db` (or a symbolic link) are one file: refused before any write.
#[tokio::test]
async fn the_same_sqlite_file_under_another_name_is_refused() {
    let (url, path) = sqlite_url("db-copy-alias");
    let a = sqlite_repo(&url).await;
    fill(&a).await;
    let dir = path.parent().unwrap();
    let file = path.file_name().unwrap().to_str().unwrap();
    let dotted = format!("sqlite:{}/./{file}", dir.display());
    let link = dir.join(format!("{file}.link"));
    std::os::unix::fs::symlink(&path, &link).unwrap();
    for other in [dotted, format!("sqlite:{}", link.display())] {
        let b = builder().connect(&other).await.unwrap();
        let message = copy_database(&a, &b, CopyOptions::new().truncate(true))
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("same database"), "{other}: {message}");
        assert!(
            !message.contains(file),
            "the message prints no URL: {message}"
        );
    }
    assert_eq!(a.count::<CpShop>().await.unwrap(), 2, "nothing was emptied");
    let _ = std::fs::remove_file(&link);
    remove(&path);
}

/// `--from` and `--to` swapped: an empty source with `--truncate` would wipe the target.
#[tokio::test]
async fn an_empty_source_never_empties_the_target() {
    let (src_url, src_path) = sqlite_url("db-copy-swap-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-swap-dst");
    let empty = sqlite_repo(&src_url).await;
    let full = sqlite_repo(&dst_url).await;
    fill(&full).await;
    let before = dump(&full).await;
    let message = copy_database(&empty, &full, CopyOptions::new().truncate(true))
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("source database has no rows"), "{message}");
    assert!(message.contains("cp_shops (2 rows)"), "{message}");
    assert_eq!(dump(&full).await, before, "nothing was emptied");

    // A real refill reports what it emptied.
    let report = copy_database(&full, &empty, CopyOptions::new())
        .await
        .unwrap();
    assert!(report.emptied.is_empty());
    let again = copy_database(&full, &empty, CopyOptions::new().truncate(true))
        .await
        .unwrap();
    assert!(
        again
            .emptied
            .iter()
            .any(|t| t.table == "cp_shops" && t.rows == 2),
        "{:?}",
        again.emptied
    );
    assert!(again.to_string().contains("emptied cp_shops: 2 rows"));
    remove(&src_path);
    remove(&dst_path);
}

/// Copy from `source` while another connection adds a tag after the first table: the copy holds
/// one snapshot, so the tag is not in the target and the counts agree.
async fn a_write_during_the_copy_is_left_out(source_url: &str, source: &Repo, target: &Repo) {
    let url = source_url.to_string();
    let wrote = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = wrote.clone();
    let report = copy_database(
        source,
        target,
        CopyOptions::new().on_progress(move |_| {
            if flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            let url = url.clone();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let other = builder().connect(&url).await.unwrap();
                    other
                        .create::<CpTag>(&params(&[("label", "late"), ("weight", "9")]))
                        .await
                        .unwrap();
                });
            })
            .join()
            .unwrap();
        }),
    )
    .await
    .unwrap();
    assert!(wrote.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        source.count::<CpTag>().await.unwrap(),
        4,
        "the write landed"
    );
    assert_eq!(target.count::<CpTag>().await.unwrap(), 3, "not in the copy");
    assert!(
        report
            .tables
            .iter()
            .any(|t| t.table == "cp_tags" && t.rows == 3)
    );
}

#[tokio::test]
async fn a_sqlite_source_is_read_as_one_snapshot() {
    let (src_url, src_path) = sqlite_url("db-copy-snap-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-snap-dst");
    let source = sqlite_repo(&src_url).await;
    let target = sqlite_repo(&dst_url).await;
    fill(&source).await;
    a_write_during_the_copy_is_left_out(&src_url, &source, &target).await;
    remove(&src_path);
    remove(&dst_path);
}

// --- Exactness ------------------------------------------------------------------------------

fn edge_builder() -> onrush_orm::RepoBuilder {
    Repo::builder().register::<CpEdge>()
}

async fn fill_edges(repo: &Repo) {
    let large: String = "zażółć gęślą jaźń 🦀 \u{202e} ' \" \\ ; -- ".repeat(8_000);
    let rows: [[&str; 6]; 3] = [
        [
            "1234567890123456789.012345678",
            "-0.0000000000000000000000000001",
            "9223372036854775807",
            "0.1",
            "",
            "true",
        ],
        [
            "-9999999999999999999999999999",
            "",
            "-9223372036854775808",
            "1.7976931348623157e308",
            "plain",
            "false",
        ],
        ["0.00", "19.90", "0", "-2.5e-300", "LARGE", "false"],
    ];
    for [exact, maybe, big, ratio, words, flag] in rows {
        let words = if words == "LARGE" {
            large.as_str()
        } else {
            words
        };
        let mut p = params(&[
            ("exact", exact),
            ("big", big),
            ("ratio", ratio),
            ("words", words),
            ("flag", flag),
        ]);
        if !maybe.is_empty() {
            p.insert("maybe_exact".into(), maybe.into());
            p.insert(
                "maybe_ref".into(),
                Uuid::from_u128(u128::MAX - 7).to_string(),
            );
        }
        repo.create::<CpEdge>(&p).await.unwrap();
    }
}

async fn dump_edges(repo: &Repo) -> serde_json::Value {
    let rows = repo
        .query::<CpEdge>()
        .order_by(CpEdge::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    serde_json::to_value(rows).unwrap()
}

/// The stored text of each decimal, read past the model: the copy keeps `19.90`, not `19.9`.
async fn stored_decimals(repo: &Repo) -> Vec<Option<String>> {
    let cast = match repo.sql_backend().unwrap() {
        onrush_orm::SqlBackend::Postgres => "::text",
        _ => "",
    };
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query(format!(
        "SELECT exact{cast}, maybe_exact{cast} FROM cp_edges ORDER BY id"
    ))
    .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
    .exec(&mut conn)
    .await
    .unwrap()
    .into_iter()
    .flat_map(|row| match row {
        toasty::stmt::Value::Record(r) => r
            .into_iter()
            .map(|v| match v {
                toasty::stmt::Value::String(s) => Some(s),
                _ => None,
            })
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    })
    .collect()
}

#[tokio::test]
async fn extreme_values_survive_a_sqlite_copy() {
    let (src_url, src_path) = sqlite_url("db-copy-edge-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-edge-dst");
    let source = edge_builder().connect(&src_url).await.unwrap();
    source.sync_schema().await.unwrap();
    let target = edge_builder().connect(&dst_url).await.unwrap();
    target.sync_schema().await.unwrap();
    fill_edges(&source).await;
    copy_database(&source, &target, CopyOptions::new().batch_rows(1))
        .await
        .unwrap();
    assert_eq!(dump_edges(&source).await, dump_edges(&target).await);
    assert_eq!(
        stored_decimals(&source).await,
        stored_decimals(&target).await
    );
    remove(&src_path);
    remove(&dst_path);
}

// --- Order: a self-reference, a table without a single key ----------------------------------

fn node_builder() -> onrush_orm::RepoBuilder {
    Repo::builder().register::<CpNode>()
}

/// Two nodes that reference each other: the older row points at the newer one, so no order of
/// inserts keeps the key. A SQLite target takes it (the keys are checked at the end).
async fn fill_nodes(repo: &Repo) {
    let a = repo
        .create::<CpNode>(&params(&[("name", "a")]))
        .await
        .unwrap();
    let b = repo
        .create_with::<CpNode>(
            CpNode::changeset(&params(&[("name", "b")])).put(CpNode::PARENT_ID, Some(a.id)),
        )
        .await
        .unwrap();
    repo.update_with::<CpNode>(
        a.id,
        CpNode::changeset(&params(&[("name", "a2")])).put(CpNode::PARENT_ID, Some(b.id)),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_self_reference_copies_into_sqlite() {
    let (src_url, src_path) = sqlite_url("db-copy-node-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-node-dst");
    let source = node_builder().connect(&src_url).await.unwrap();
    source.sync_schema().await.unwrap();
    let target = node_builder().connect(&dst_url).await.unwrap();
    target.sync_schema().await.unwrap();
    fill_nodes(&source).await;
    let report = copy_database(&source, &target, CopyOptions::new().batch_rows(1))
        .await
        .unwrap();
    assert_eq!(report.tables[0].rows, 2);
    assert_eq!(target.count::<CpNode>().await.unwrap(), 2);
    remove(&src_path);
    remove(&dst_path);
}

async fn exec(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql).exec(&mut conn).await.unwrap();
}

/// `--table` with no primary key, and with a column named `id` that is not unique: the copy reads
/// by `OFFSET` over all columns, so no row is skipped.
async fn named_tables_without_a_key(source: &Repo, target: &Repo) {
    for repo in [source, target] {
        exec(repo, "CREATE TABLE cp_pairs (a TEXT NOT NULL, b BIGINT)").await;
        exec(repo, "CREATE TABLE cp_dupe_ids (id BIGINT, v TEXT)").await;
    }
    exec(
        source,
        "INSERT INTO cp_pairs (a, b) VALUES ('x', 1), ('x', 1), ('y', 2), ('a', NULL), ('z', 0)",
    )
    .await;
    exec(
        source,
        "INSERT INTO cp_dupe_ids (id, v) VALUES (1, 'a'), (1, 'b'), (2, 'c'), (2, 'd')",
    )
    .await;
    let report = copy_database(
        source,
        target,
        CopyOptions::new()
            .batch_rows(1)
            .table("cp_pairs")
            .table("cp_dupe_ids"),
    )
    .await
    .unwrap();
    let rows = |name: &str| {
        report
            .tables
            .iter()
            .find(|t| t.table == name)
            .map(|t| t.rows)
    };
    assert_eq!(rows("cp_pairs"), Some(5));
    assert_eq!(rows("cp_dupe_ids"), Some(4));
}

#[tokio::test]
async fn sqlite_tables_without_a_single_key_copy_every_row() {
    let (src_url, src_path) = sqlite_url("db-copy-nokey-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-nokey-dst");
    let source = node_builder().connect(&src_url).await.unwrap();
    source.sync_schema().await.unwrap();
    let target = node_builder().connect(&dst_url).await.unwrap();
    target.sync_schema().await.unwrap();
    named_tables_without_a_key(&source, &target).await;
    remove(&src_path);
    remove(&dst_path);
}

// --- PostgreSQL ------------------------------------------------------------------------------
//
// Every PostgreSQL test makes its own databases (`TestDatabase`, dropped at the end), so it
// never touches the tables of other tests in the same lane.

/// A fresh PostgreSQL database for each call, or `None` when the test cannot run.
async fn postgres_db() -> Option<onrush_test::TestDatabase> {
    let Ok(base) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping the PostgreSQL copy test: TEST_DATABASE_URL is not set");
        return None;
    };
    if !base.starts_with("postgres") {
        return None;
    }
    match Repo::builder().connect(&base).await {
        Ok(_) => Some(onrush_test::TestDatabase::create(&base).await),
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping the PostgreSQL copy test: build with `--features postgres`");
            None
        }
        Err(e) => panic!("cannot connect to TEST_DATABASE_URL: {e}"),
    }
}

async fn synced(b: onrush_orm::RepoBuilder, url: &str) -> Repo {
    let repo = b.connect(url).await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn sqlite_to_postgres_and_back() {
    let Some(db) = postgres_db().await else {
        return;
    };
    let pg = synced(builder(), db.url()).await;

    let (src_url, src_path) = sqlite_url("db-copy-pg-src");
    let (back_url, back_path) = sqlite_url("db-copy-pg-back");
    let source = sqlite_repo(&src_url).await;
    fill(&source).await;

    let report = copy_database(&source, &pg, CopyOptions::new().batch_rows(3))
        .await
        .unwrap();
    // The identity of `onrush_audit.id` and of the `i64` key moved past the copied rows.
    let fixed: Vec<_> = report
        .counters
        .iter()
        .map(|c| (c.table.as_str(), c.column.as_str(), c.value))
        .collect();
    assert!(fixed.contains(&("onrush_audit", "id", 5)), "{fixed:?}");
    assert!(fixed.contains(&("cp_tags", "id", 3)), "{fixed:?}");
    assert_eq!(dump(&source).await, dump(&pg).await);
    writes_continue(&pg).await;

    // And back: PostgreSQL into a fresh SQLite file. Take the same rows as the source first.
    let back = sqlite_repo(&back_url).await;
    clean_extra(&pg).await;
    copy_database(&pg, &back, CopyOptions::new()).await.unwrap();
    assert_eq!(dump(&pg).await, dump(&back).await);
    writes_continue_after(&back).await;

    // A target with rows is refused; `truncate` replaces them.
    let again = copy_database(&source, &pg, CopyOptions::new()).await;
    assert!(again.unwrap_err().to_string().contains("already has rows"));
    copy_database(&source, &pg, CopyOptions::new().truncate(true))
        .await
        .unwrap();
    assert_eq!(dump(&source).await, dump(&pg).await);

    remove(&src_path);
    remove(&back_path);
}

/// SQLite to PostgreSQL, PostgreSQL to another PostgreSQL database, and back to SQLite: every
/// value and the stored decimal text stay the same on each hop.
#[tokio::test]
async fn extreme_values_survive_every_backend() {
    let (Some(db1), Some(db2)) = (postgres_db().await, postgres_db().await) else {
        return;
    };
    let (src_url, src_path) = sqlite_url("db-copy-edge-pg-src");
    let (back_url, back_path) = sqlite_url("db-copy-edge-pg-back");
    let source = synced(edge_builder(), &src_url).await;
    let pg1 = synced(edge_builder(), db1.url()).await;
    let pg2 = synced(edge_builder(), db2.url()).await;
    let back = synced(edge_builder(), &back_url).await;
    fill_edges(&source).await;
    let expected = dump_edges(&source).await;
    let decimals = stored_decimals(&source).await;
    for (from, to) in [(&source, &pg1), (&pg1, &pg2), (&pg2, &back)] {
        let report = copy_database(from, to, CopyOptions::new().batch_rows(2))
            .await
            .unwrap();
        assert_eq!(report.total_rows(), 3);
        assert_eq!(dump_edges(to).await, expected);
        assert_eq!(stored_decimals(to).await, decimals);
    }
    // The key goes on after the copied rows on the PostgreSQL target.
    let next = pg2
        .create::<CpEdge>(&params(&[
            ("exact", "1"),
            ("big", "1"),
            ("ratio", "1"),
            ("words", "w"),
            ("flag", "true"),
        ]))
        .await
        .unwrap();
    assert_eq!(next.id, 4);
    remove(&src_path);
    remove(&back_path);
}

#[tokio::test]
async fn postgres_named_tables_without_a_single_key_copy_every_row() {
    let (Some(db1), Some(db2)) = (postgres_db().await, postgres_db().await) else {
        return;
    };
    let source = synced(node_builder(), db1.url()).await;
    let target = synced(node_builder(), db2.url()).await;
    // A primary key of one column is still read by key.
    for repo in [&source, &target] {
        exec(
            repo,
            "CREATE TABLE cp_keyed (code TEXT PRIMARY KEY, n BIGINT)",
        )
        .await;
    }
    exec(
        &source,
        "INSERT INTO cp_keyed VALUES ('b', 2), ('a', 1), ('c', 3)",
    )
    .await;
    named_tables_without_a_key(&source, &target).await;
    let report = copy_database(
        &source,
        &target,
        CopyOptions::new()
            .truncate(true)
            .batch_rows(1)
            .table("cp_keyed"),
    )
    .await
    .unwrap();
    assert!(
        report
            .tables
            .iter()
            .any(|t| t.table == "cp_keyed" && t.rows == 3)
    );
}

/// On PostgreSQL a self-reference goes in key order: a tree (parents first) copies, and a row
/// that references a row of a later window rolls the copy back with a hint.
#[tokio::test]
async fn a_self_reference_on_postgres_copies_in_key_order_or_rolls_back() {
    let Some(db) = postgres_db().await else {
        return;
    };
    let (src_url, src_path) = sqlite_url("db-copy-node-pg-src");
    let source = synced(node_builder(), &src_url).await;
    let target = synced(node_builder(), db.url()).await;
    let root = source
        .create::<CpNode>(&params(&[("name", "root")]))
        .await
        .unwrap();
    source
        .create_with::<CpNode>(
            CpNode::changeset(&params(&[("name", "leaf")])).put(CpNode::PARENT_ID, Some(root.id)),
        )
        .await
        .unwrap();
    copy_database(&source, &target, CopyOptions::new().batch_rows(1))
        .await
        .unwrap();
    assert_eq!(target.count::<CpNode>().await.unwrap(), 2);

    // A row that references a row of a later window breaks the key at once.
    fill_nodes(&source).await;
    let message = copy_database(
        &source,
        &target,
        CopyOptions::new().truncate(true).batch_rows(1),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(message.contains("references itself"), "{message}");
    assert!(message.contains("cp_nodes"), "{message}");
    assert_eq!(target.count::<CpNode>().await.unwrap(), 2, "rolled back");
    // In one window, one `INSERT` holds both rows: PostgreSQL checks the key at its end.
    copy_database(&source, &target, CopyOptions::new().truncate(true))
        .await
        .unwrap();
    assert_eq!(target.count::<CpNode>().await.unwrap(), 4);
    remove(&src_path);
}

/// One PostgreSQL database under two URLs (`127.0.0.1` and `localhost`) is refused, and the
/// message prints neither URL nor password.
#[tokio::test]
async fn the_same_postgres_database_under_another_host_is_refused() {
    let Some(db) = postgres_db().await else {
        return;
    };
    let a = synced(builder(), db.url()).await;
    fill(&a).await;
    let other = if db.url().contains("127.0.0.1") {
        db.url().replace("127.0.0.1", "localhost")
    } else {
        db.url().replace("localhost", "127.0.0.1")
    };
    assert_ne!(other, db.url());
    let b = builder().connect(&other).await.unwrap();
    let message = copy_database(&a, &b, CopyOptions::new().truncate(true))
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("same database"), "{message}");
    assert!(!message.contains("postgres://"), "{message}");
    assert!(!message.contains(db.name()), "{message}");
    assert_eq!(a.count::<CpShop>().await.unwrap(), 2);
    // Two databases on one server are not the same: the advisory lock is per database.
    let Some(db2) = postgres_db().await else {
        return;
    };
    let c = synced(builder(), db2.url()).await;
    copy_database(&a, &c, CopyOptions::new()).await.unwrap();
}

#[tokio::test]
async fn a_postgres_source_is_read_as_one_snapshot() {
    let Some(db) = postgres_db().await else {
        return;
    };
    let source = synced(builder(), db.url()).await;
    fill(&source).await;
    let (dst_url, dst_path) = sqlite_url("db-copy-pg-snap-dst");
    let target = sqlite_repo(&dst_url).await;
    a_write_during_the_copy_is_left_out(db.url(), &source, &target).await;
    remove(&dst_path);
}

/// `writes_continue` ran on the PostgreSQL side and added rows: remove them so the copy back
/// can be compared with the state after the copy in. (Soft delete keeps them as rows, so a
/// purge is used.)
async fn clean_extra(pg: &Repo) {
    let extra = pg
        .query::<CpOrder>()
        .filter(CpOrder::NOTE.eq("after the copy".to_string()))
        .all()
        .await
        .unwrap();
    for row in extra {
        pg.purge::<CpOrder>(row.id).await.unwrap();
    }
    let tag = pg
        .find_by(CpTag::LABEL, "new".to_string())
        .await
        .unwrap()
        .unwrap();
    pg.purge::<CpTag>(tag.id).await.unwrap();
}

/// The same checks as [`writes_continue`] on the SQLite side after the second hop. The keys and
/// the sequence numbers continue from the largest copied value, as on the first hop. The
/// audit row of the removed write is still there, so only the order of the numbers is checked.
async fn writes_continue_after(repo: &Repo) {
    let shop = repo
        .query::<CpShop>()
        .filter(CpShop::NAME.eq("north".to_string()))
        .first()
        .await
        .unwrap()
        .unwrap();
    let next = order(repo, shop.id, "second hop").await;
    assert!(next.number >= 4, "{}", next.number);
    let tag = repo
        .create::<CpTag>(&params(&[("label", "second"), ("weight", "2")]))
        .await
        .unwrap();
    assert!(tag.id >= 4, "{}", tag.id);
}

/// R9-8: a side that lacks a table is one line of advice. The text has no `internal error:`
/// label inside it.
#[tokio::test]
async fn a_source_without_tables_is_plain_advice() {
    let (src_url, src_path) = sqlite_url("db-copy-notables-src");
    let (dst_url, dst_path) = sqlite_url("db-copy-notables-dst");
    // No `sync_schema`: the models have no tables here.
    let bare = builder().connect(&src_url).await.unwrap();
    let target = sqlite_repo(&dst_url).await;
    let message = copy_database(&bare, &target, CopyOptions::new())
        .await
        .unwrap_err()
        .cli_line();
    assert!(
        message.starts_with("the source database does not match the models: table `"),
        "{message}"
    );
    assert!(!message.contains("internal error"), "{message}");
    remove(&src_path);
    remove(&dst_path);
}
