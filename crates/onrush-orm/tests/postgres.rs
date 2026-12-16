//! The ORM against **real PostgreSQL** — the lane that executes the
//! backend-specific code paths every other test only exercises on SQLite:
//! the `map_toasty_err` classification (Postgres phrases a unique violation
//! "duplicate key value violates unique constraint …"), the `$N`-placeholder
//! SQL the aggregates and bulk writes render, and the `information_schema`
//! catalog probe behind `check_schema`.
//!
//! Opt-in by environment: set `TEST_DATABASE_URL` to a Postgres URL (CI's
//! postgres-service job does; see .github/workflows/ci.yml) and build with
//! `--features postgres`. Without it the test skips loudly — never a silent
//! green that ran nothing.
//!
//! `postgres_end_to_end` is one test function on purpose: those assertions
//! share one live database, and a single serial flow needs no cross-test
//! isolation scheme. `postgres_delete_unless_last_race` and
//! `postgres_delete_unless_last_insert_race` are separate functions — they
//! genuinely need concurrency (`flavor = "multi_thread"`, several real
//! connections racing each other), which a serial flow can't exercise, and
//! each owns its own table (as does `postgres_text_matching`, on `pg_text_articles`) so none of them can collide with another.
//!
//! Every test here connects through [`connect_or_skip`] rather than
//! `.expect("connects to Postgres")` directly, but only for one specific,
//! narrow reason: `TEST_DATABASE_URL` set while this crate is built
//! *without* `--features postgres` is a connection-time `Err` (Toasty has no
//! PostgreSQL driver registered for the `postgres://` scheme), not a panic —
//! and an unchecked `.expect` here used to turn that into one anyway.
//! [`connect_or_skip`] recognizes *only* that case, by matching the
//! `` `postgresql` feature not enabled `` text Toasty's `Connect::new`
//! returns for it (see `toasty::db::connect::Connect::new`), and skips
//! loudly. Any other connection failure — wrong password, wrong database,
//! unreachable host, anything a real misconfiguration would produce — is
//! **not** recognized and is left to panic and fail the run. A silently
//! swallowed bad `TEST_DATABASE_URL` is a fail-open hole in exactly the lane
//! this suite exists to prove runs at all — both halves of the opt-in ("env
//! var set" and "feature on") now skip loudly the same way, and everything
//! else fails loudly the same way too.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, SiblingGuard, migrations, toasty};

// K2: the uuid-column cases, shared verbatim with the SQLite test (`uuid_columns.rs`).
#[path = "common/uuid_cases.rs"]
mod uuid_cases;

// Exact `Decimal` columns, shared verbatim with `decimal.rs`.
#[path = "common/agg_decimal_cases.rs"]
mod agg_decimal_cases;
#[path = "common/decimal_cases.rs"]
mod decimal_cases;
#[path = "common/decimal_scale_cases.rs"]
mod decimal_scale_cases;
#[path = "common/default_cases.rs"]
mod default_cases;
// Grouping by the local day of a date-time column, shared verbatim with `local_day.rs`.
#[path = "common/local_day_cases.rs"]
mod local_day_cases;
#[path = "common/migrate_lock_cases.rs"]
mod migrate_lock_cases;
#[path = "common/migration_default_cases.rs"]
mod migration_default_cases;
// `#[rush(sequence)]`, shared verbatim with `sequence.rs`.
#[path = "common/sequence_cases.rs"]
mod sequence_cases;

// The keyset windows of a streamed export, shared verbatim with `export.rs`.
#[path = "common/export_cases.rs"]
mod export_cases;

// `Decimal` as an action input, shared verbatim with `decimal_action.rs`.
#[path = "common/decimal_action_cases.rs"]
mod decimal_action_cases;

// K3: the toasty uuid-key guard cases, shared verbatim with `toasty_auto_uuid_key.rs`.
#[path = "common/toasty_uuid_key_cases.rs"]
mod uuid_key_cases;

// K3: the uuid-keyed resource cases, shared verbatim with `uuid_keys.rs`.
#[path = "common/uuid_key_cases.rs"]
mod repo_cases;

// K4: the boot schema check compares column types, shared with `schema_type_check.rs`.
#[path = "common/schema_type_cases.rs"]
mod schema_type_cases;

// D6: nullability drift warns and diffs, shared with `nullability_drift.rs`.
#[path = "common/nullability_cases.rs"]
mod nullability_cases;

// Adopting managed migrations (baseline, mark_applied, guards), shared with `baseline.rs`.
#[path = "common/baseline_cases.rs"]
mod baseline_cases;

#[path = "common/checksum_cases.rs"]
mod checksum_cases;
#[path = "common/fk_blocked_cases.rs"]
mod fk_blocked_cases;
#[path = "common/fk_cases.rs"]
mod fk_cases;
// R4-2/3/4: NULL-ability and `ON DELETE` changes through migrations, shared with `migration_edges.rs`.
#[path = "common/migration_edge_cases.rs"]
mod migration_edge_cases;
#[path = "common/migration_owner_cases.rs"]
mod migration_owner_cases;

// K4: `sql::id_value` in an app's own raw SQL, shared with `sql_id_value.rs`.
#[path = "common/id_value_cases.rs"]
mod id_value_cases;

// U3: `migrate_ids::legacy_id` over a hand-made `onrush_id_map`, shared with `legacy_ids.rs`.
#[path = "common/legacy_id_cases.rs"]
mod legacy_id_cases;

// `diff` over exact decimal columns, shared with `migrations.rs`.
#[path = "common/migration_decimal_cases.rs"]
mod migration_decimal_cases;

// K4: `diff` over uuid columns, shared with `migrations.rs`.
#[path = "common/migration_uuid_cases.rs"]
mod migration_uuid_cases;

// K6: uuid owner-column cases, shared verbatim with `uuid_owner.rs`.
#[path = "common/uuid_owner_cases.rs"]
mod owner_cases;

// The runtime writability guards (ADR 0006, P0), shared verbatim with `writability_guards.rs`.
#[path = "common/writability_cases.rs"]
mod writability_cases;

// The update hook's merged view of the key and managed columns (ADR 0006, P3), shared verbatim
// with `hook_merged_managed.rs`.
#[path = "common/choices_cases.rs"]
mod choices_cases;
#[path = "common/hook_merged_cases.rs"]
mod hook_merged_cases;
#[path = "common/hook_put_cases.rs"]
mod hook_put_cases;
#[path = "common/reference_cases.rs"]
mod reference_cases;
#[path = "common/unchanged_cases.rs"]
mod unchanged_cases;

// ADR 0009: role rules in `#[policy]`, shared verbatim with `roles.rs`.
#[path = "common/role_cases.rs"]
mod role_cases;

// B5: `#[rush(parent)]` stamping and the parent-scope load, shared verbatim with `parent.rs`.
#[path = "common/parent_cases.rs"]
mod parent_cases;

// The query builder inside a transaction, shared verbatim with `tx_query.rs`.
#[path = "common/tx_query_cases.rs"]
mod tx_query_cases;

// A write of a soft-deleted row, shared verbatim with `trashed_writes.rs`.
#[path = "common/trashed_cases.rs"]
mod trashed_cases;

// Collection actions: the create-through-the-engine cases, shared verbatim with `collection.rs`.
#[path = "common/collection_cases.rs"]
mod collection_cases;
// Struct-form action arguments (`#[derive(ActionInput)]`), shared verbatim with `action_input.rs`.
#[path = "common/action_input_cases.rs"]
mod action_input_cases;
#[path = "common/engine_cases.rs"]
mod engine_cases;
#[path = "common/run_many_cases.rs"]
mod run_many_cases;

#[path = "common/after_commit_cases.rs"]
mod after_commit_cases;

// After-commit change notices (the design's matrix, items 1-9), shared verbatim with
// `change_notices.rs`.
#[path = "common/change_cases.rs"]
mod change_cases;

// The audit trail, shared with `audit.rs`.
#[path = "common/audit_cases.rs"]
mod audit_cases;

// A bulk delete against single deletes, shared with `bulk_cascade.rs`.
#[path = "common/bulk_cascade_cases.rs"]
mod bulk_cascade_cases;

// K4: raw-SQL uuid cases (aggregates, bulk writes, delete_unless_last), shared verbatim
// with `uuid_raw_sql.rs`.
#[path = "common/uuid_raw_cases.rs"]
mod raw_cases;

// U1b: the tests whose subject is an `i64` key, shared with `i64_subject.rs` (and, for the
// `diff` case, `migrations.rs`).
#[path = "common/i64_subject_cases.rs"]
mod i64_subject_cases;

// U1a: the toasty key guard matrix (bare uuid and i64 keys, the i64 reproducer), shared
// verbatim with `toasty_keys.rs`.
#[macro_use]
#[path = "common/toasty_key_matrix.rs"]
mod key_matrix;

#[derive(Clone, toasty::Model, Resource)]
struct PgArticle {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    slug: String,
    #[rush(required)]
    title: String,
    views: i64,
    published: bool,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn postgres_end_to_end() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_end_to_end: TEST_DATABASE_URL is not set \
             (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };

    let Some(repo) = connect_or_skip::<PgArticle>("postgres_end_to_end", &url).await else {
        return;
    };

    // A clean slate every run: the table may exist from a previous run with rows
    // in it (CI containers are fresh, local databases aren't).
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS pg_articles")
        .exec(&mut conn)
        .await;
    drop(conn);

    // Table creation + the information_schema catalog probe.
    repo.sync_schema().await.expect("sync_schema on Postgres");
    repo.check_schema().await.expect("catalog probe passes");

    // CRUD round trip.
    let a: PgArticle = repo
        .create(&params(&[
            ("slug", "hello"),
            ("title", "Hello"),
            ("views", "3"),
            ("published", "true"),
        ]))
        .await
        .expect("creates");
    assert_eq!(repo.fetch_or_404::<PgArticle>(a.id).await.unwrap().views, 3);

    // The Postgres unique-violation phrasing must classify as the field-keyed
    // validation error — this is the string-matched, backend-specific branch of
    // `map_toasty_err` that SQLite runs can never prove.
    let err = repo
        .create::<PgArticle>(&params(&[("slug", "hello"), ("title", "Again")]))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Validation(e) if e.get("slug").is_some()),
        "expected the duplicate to surface as a slug validation error, got: {err}"
    );

    // Aggregates and bulk writes render $N-placeholder SQL on this backend.
    repo.create::<PgArticle>(&params(&[
        ("slug", "second"),
        ("title", "Second"),
        ("views", "7"),
    ]))
    .await
    .expect("creates the second row");
    let total = repo
        .query::<PgArticle>()
        .filter(PgArticle::VIEWS.gt(0_i64))
        .sum(PgArticle::VIEWS)
        .await
        .expect("postgres-rendered SUM runs");
    assert_eq!(total, Some(10));

    let touched = repo
        .query::<PgArticle>()
        .filter(PgArticle::PUBLISHED.eq(false))
        .update_all(Changeset::new().put(PgArticle::VIEWS, 0_i64))
        .await
        .expect("postgres-rendered bulk UPDATE runs");
    assert_eq!(touched, 1);

    let removed = repo
        .query::<PgArticle>()
        .destroy_all()
        .await
        .expect("postgres-rendered bulk DELETE runs");
    assert_eq!(removed, 2);
    assert_eq!(repo.count::<PgArticle>().await.unwrap(), 0);
}

/// B1: `ilike` / `icontains` fold case on PostgreSQL (non-ASCII too), and the escaped
/// forms match `%`, `_` and `\` literally.
/// Own model and table (`pg_text_articles`) so `postgres_text_matching` can
/// run in parallel with `postgres_end_to_end` without sharing rows.
#[derive(Clone, toasty::Model, Resource)]
struct PgTextArticle {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    slug: String,
    #[rush(required)]
    title: String,
    views: i64,
    published: bool,
}

#[tokio::test]
async fn postgres_text_matching() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_text_matching: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) = connect_or_skip::<PgTextArticle>("postgres_text_matching", &url).await else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS pg_text_articles")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");

    for (i, title) in [
        "Hello World",
        "HELLO",
        "50% off",
        "500 off",
        "a_b",
        "axb",
        "back\\slash",
        "ŻÓŁW",
    ]
    .iter()
    .enumerate()
    {
        repo.create::<PgTextArticle>(&params(&[
            ("slug", &format!("s{i}")),
            ("title", title),
            ("views", "1"),
            ("published", "true"),
        ]))
        .await
        .expect("creates");
    }
    let titles = |f: onrush_orm::Filter<PgTextArticle>| {
        let repo = repo.clone();
        async move {
            let mut t: Vec<String> = repo
                .query::<PgTextArticle>()
                .filter(f)
                .all()
                .await
                .unwrap()
                .into_iter()
                .map(|a| a.title)
                .collect();
            t.sort();
            t
        }
    };
    // LIKE stays case-sensitive; ILIKE does not.
    assert_eq!(titles(PgTextArticle::TITLE.like("hello%")).await.len(), 0);
    assert_eq!(
        titles(PgTextArticle::TITLE.ilike("hello%")).await,
        ["HELLO", "Hello World"]
    );
    assert_eq!(
        titles(PgTextArticle::TITLE.icontains("hello")).await,
        ["HELLO", "Hello World"]
    );
    assert_eq!(
        titles(PgTextArticle::TITLE.icontains("żółw")).await,
        ["ŻÓŁW"]
    );
    // Escaping holds.
    assert_eq!(
        titles(PgTextArticle::TITLE.contains("50%")).await,
        ["50% off"]
    );
    // And through the raw aggregate SQL (`ESCAPE E'\\'`), where every row has views = 1.
    for (f, rows) in [
        (PgTextArticle::TITLE.contains("50%"), 1),
        (PgTextArticle::TITLE.starts_with("a_b"), 1),
        (PgTextArticle::TITLE.contains("k\\s"), 1),
        (PgTextArticle::TITLE.icontains("hello"), 2),
    ] {
        let sum = repo
            .query::<PgTextArticle>()
            .filter(f)
            .sum(PgTextArticle::VIEWS)
            .await
            .unwrap();
        assert_eq!(sum, Some(rows), "sum through the raw SQL path");
    }
    assert_eq!(
        titles(PgTextArticle::TITLE.starts_with("a_b")).await,
        ["a_b"]
    );
    assert_eq!(
        titles(PgTextArticle::TITLE.contains("k\\s")).await,
        ["back\\slash"]
    );
    assert_eq!(titles(PgTextArticle::TITLE.icontains("A_B")).await, ["a_b"]);
    // Aggregate SQL path (raw `ILIKE … ESCAPE`).
    let n = repo
        .query::<PgTextArticle>()
        .filter(PgTextArticle::TITLE.icontains("HELLO"))
        .sum(PgTextArticle::VIEWS)
        .await
        .unwrap();
    assert_eq!(n, Some(2));
}

/// K2: `Uuid` as an ordinary column and a nullable reference column on real PostgreSQL
/// (native `uuid`), running the same cases as `uuid_columns.rs` does on SQLite.
#[tokio::test]
async fn postgres_uuid_columns() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_uuid_columns: TEST_DATABASE_URL is not set \
             (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };
    let Some(repo) = connect_or_skip::<uuid_cases::UuidThing>("postgres_uuid_columns", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS uuid_things")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    repo.check_schema().await.expect("catalog probe passes");
    uuid_cases::exercise(&repo).await;
}

/// Exact `Decimal` columns on real PostgreSQL: a native `numeric`, so the writes of
/// `decimal.rs` plus every comparison, order and aggregate that SQLite refuses.
#[tokio::test]
async fn postgres_decimal_columns() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_decimal_columns: TEST_DATABASE_URL is not set \
             (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };
    let Some(repo) =
        connect_or_skip::<decimal_cases::DecItem>("postgres_decimal_columns", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS dec_items")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    repo.check_schema().await.expect("catalog probe passes");
    decimal_cases::schema_cases();
    decimal_cases::exercise_writes(&repo).await;
    decimal_cases::exercise_plain_reads(&repo).await;
    // Start the query block from an empty table.
    repo.query::<decimal_cases::DecItem>()
        .destroy_all()
        .await
        .unwrap();
    decimal_cases::exercise_queries(&repo).await;
    repo.query::<decimal_cases::DecItem>()
        .purge_all()
        .await
        .unwrap();
    decimal_cases::exercise_query_edges(&repo).await;
    repo.query::<decimal_cases::DecItem>()
        .purge_all()
        .await
        .unwrap();
    decimal_cases::exercise_pg_edges(&repo).await;
}

/// `Decimal` action inputs on PostgreSQL (a native `numeric` column).
#[tokio::test]
async fn postgres_decimal_action_inputs() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_decimal_action_inputs: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) =
        connect_or_skip::<decimal_action_cases::DecOrder>("postgres_decimal_action_inputs", &url)
            .await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS dec_orders")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    decimal_action_cases::exercise(&repo).await;
}

/// `#[rush(scale = N)]` on a native `numeric`: the same cases as SQLite.
#[tokio::test]
async fn postgres_decimal_scale() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_decimal_scale: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) =
        connect_or_skip::<decimal_scale_cases::ScaledItem>("postgres_decimal_scale", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS scaled_items")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    decimal_scale_cases::exercise(&repo).await;
    decimal_scale_cases::exercise_legacy_rows(&repo).await;
}

/// Decimal and grouped aggregates on a native `numeric`: the same text as SQLite (ADR 0025).
#[tokio::test]
async fn postgres_grouped_aggregates() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_grouped_aggregates: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) =
        connect_or_skip::<agg_decimal_cases::Sale>("postgres_grouped_aggregates", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS agg_sales")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    agg_decimal_cases::exercise(&repo).await;
}

/// `group_*` by `local_day` (`AT TIME ZONE`, PostgreSQL's own tz database): the same buckets as
/// the SQLite offset table, including the 23 and 25 hour days.
#[tokio::test]
async fn postgres_group_by_local_day() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_group_by_local_day: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) =
        connect_or_skip::<local_day_cases::Till>("postgres_group_by_local_day", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS tz_tills")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    local_day_cases::exercise(&repo).await;
    local_day_cases::exercise_transitions(&repo).await;
}

/// `#[rush(default = ..)]` on a native `numeric`, `boolean` and `bigint`: the same cases as SQLite.
#[tokio::test]
async fn postgres_column_defaults() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_column_defaults: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) =
        connect_or_skip::<default_cases::DefItem>("postgres_column_defaults", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS def_items")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    default_cases::schema_cases();
    default_cases::exercise(&repo).await;
}

/// `rush db diff` adds a column with its declared default on PostgreSQL.
#[tokio::test]
async fn postgres_diff_adds_columns_with_their_declared_defaults() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_diff_adds_columns_with_their_declared_defaults: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let Some(_) = connect_or_skip::<migration_default_cases::v1::MdProduct>(
        "postgres_diff_adds_columns_with_their_declared_defaults",
        &url,
    )
    .await
    else {
        return;
    };
    migration_default_cases::cases(&url, " CASCADE", "TRUE", "1.50").await;
}

/// R7-1: instances that boot together on a fresh PostgreSQL database all migrate. The loser
/// waits on the advisory lock and finds nothing to do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_concurrent_migrate_applies_each_file_once() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_concurrent_migrate: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<migration_default_cases::v1::MdProduct>(
        "postgres_concurrent_migrate",
        &url,
    )
    .await
    .is_none()
    {
        return;
    }
    let db = onrush_test::TestDatabase::create(&url).await;
    let dir = onrush_test::unique_temp_dir("pg-migrate-lock");
    migrate_lock_cases::concurrent_migrate(db.url(), &dir).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_migrate_lock_is_released_on_every_path() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_migrate_lock_is_released: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<migration_default_cases::v1::MdProduct>("postgres_migrate_lock", &url)
        .await
        .is_none()
    {
        return;
    }
    let db = onrush_test::TestDatabase::create(&url).await;
    let dir = onrush_test::unique_temp_dir("pg-migrate-lock2");
    migrate_lock_cases::lock_is_released(db.url(), &dir).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run cancelled in the middle of a file frees the advisory lock: the `Drop` of the lock
/// unlocks the session before its connection goes back to the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_migrate_lock_is_released_when_cancelled_mid_run() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_migrate_lock_cancelled: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<migration_default_cases::v1::MdProduct>("postgres_migrate_lock3", &url)
        .await
        .is_none()
    {
        return;
    }
    let db = onrush_test::TestDatabase::create(&url).await;
    let dir = onrush_test::unique_temp_dir("pg-migrate-lock3");
    migrate_lock_cases::lock_is_released_when_cancelled_mid_run(
        db.url(),
        &dir,
        "CREATE TABLE ml_slow (n INTEGER); SELECT pg_sleep(2);",
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pool of one connection cannot hold the lock and run the files. The command says so,
/// instead of a pool timeout.
#[tokio::test]
async fn postgres_migrate_refuses_a_pool_of_one() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_migrate_pool_of_one: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<migration_default_cases::v1::MdProduct>("postgres_migrate_pool1", &url)
        .await
        .is_none()
    {
        return;
    }
    let db = onrush_test::TestDatabase::create(&url).await;
    let dir = onrush_test::unique_temp_dir("pg-migrate-pool1");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = Repo::builder()
        .pool(onrush_orm::PoolOptions {
            max_size: Some(1),
            ..Default::default()
        })
        .connect(db.url())
        .await
        .unwrap();
    let err = onrush_orm::migrations::migrate(&repo, &dir)
        .await
        .unwrap_err();
    assert!(err.is_refusal(), "{err}");
    let shown = onrush_orm::migrations::cli_message(&err);
    assert!(shown.contains("DATABASE_POOL_SIZE"), "{shown}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// K2: an aliased `Uuid` field type behaves like a literal one on PostgreSQL.
#[tokio::test]
async fn postgres_uuid_alias() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_uuid_alias: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(repo) = connect_or_skip::<uuid_cases::AliasedUuid>("postgres_uuid_alias", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS uuid_aliased")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    uuid_cases::exercise_alias(&repo).await;
}

/// K3 guard: the `#[key] #[auto] id: Uuid` shape on real PostgreSQL (native `uuid`),
/// the same cases `toasty_auto_uuid_key.rs` runs on SQLite.
#[tokio::test]
async fn postgres_auto_uuid_key() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_auto_uuid_key: TEST_DATABASE_URL is not set");
        return;
    };
    // Probe the driver first so a build without `--features postgres` skips loudly.
    if connect_or_skip::<PgArticle>("postgres_auto_uuid_key", &url)
        .await
        .is_none()
    {
        return;
    }
    // One flow: the cases share the `uk_*` tables, each resets them first.
    uuid_key_cases::ids_unique_update_delete(&url, true).await;
    uuid_key_cases::includes(&url, true).await;
    uuid_key_cases::relation_filters_and_null(&url, true).await;
    uuid_key_cases::text_pk_and_text_fk_work(&url, true).await;
}

macro_rules! pg_key_matrix {
    (families: [$($f:ident),*]; cases: [$($c:ident),*]; rep: [$($r:ident),*];) => {
        async fn run_key_matrix(url: &str) {
            pg_key_matrix!(@fam url [$($c),*] $($f),*);
            $( eprintln!("key matrix: rep::{}", stringify!($r)); key_matrix::rep::$r(url, true).await; )*
        }
    };
    (@fam $url:ident $cases:tt $($f:ident),*) => {
        $( pg_key_matrix!(@one $url $f $cases); )*
    };
    (@one $url:ident $f:ident [$($c:ident),*]) => {
        $( eprintln!("key matrix: {}::{}", stringify!($f), stringify!($c)); key_matrix::$f::$c($url, true).await; )*
    };
}
matrix!(pg_key_matrix);

/// U1a: the bare uuid and bare `#[auto] i64` key matrix and the i64 reproducer cases on
/// real PostgreSQL, the same cases `toasty_keys.rs` runs on SQLite. One flow: the cases
/// share the `mx_*` tables and each resets its own first.
#[tokio::test]
async fn postgres_key_matrix() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_key_matrix: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<PgArticle>("postgres_key_matrix", &url)
        .await
        .is_none()
    {
        return;
    }
    run_key_matrix(&url).await;
}

/// U1b: the tests whose subject is an `i64` key, on real PostgreSQL, running the cases
/// `i64_subject.rs` and `migrations.rs` run on SQLite.
#[tokio::test]
async fn postgres_i64_subject() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_i64_subject: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<PgArticle>("postgres_i64_subject", &url)
        .await
        .is_none()
    {
        return;
    }
    i64_subject_cases::predicates_into_a_child_without_a_filter_bridge_are_a_named_error(
        &url, true,
    )
    .await;
    i64_subject_cases::diff_plans_create_table_for_missing_table(
        &url,
        true,
        "\"id\" BIGINT NOT NULL GENERATED BY DEFAULT AS IDENTITY",
    )
    .await;
    i64_subject_cases::sum_of_an_i64_key_filtered_on_a_uuid_column(&url, true).await;
    i64_subject_cases::diff_plans_create_table_for_missing_table_uuid(
        &url,
        true,
        "\"id\" UUID NOT NULL",
    )
    .await;
}

/// Canaries (`--ignored`) for `check_fk_storage` and `check_pg_uuid_storage` on PostgreSQL,
/// where toasty 0.8 panicked. When they pass after a bump, the checks are defensive.
#[tokio::test]
#[ignore = "canary: run with --ignored after a toasty bump; when it passes, check_fk_storage is defensive"]
async fn postgres_canary_text_pk_vs_uuid_fk_include() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    uuid_key_cases::canary_text_pk_vs_blob_fk_resolves(&url, true).await;
}

#[tokio::test]
#[ignore = "canary: run with --ignored after a toasty bump; when it passes, check_pg_uuid_storage is defensive"]
async fn postgres_canary_typed_filter_over_text_uuid() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    uuid_key_cases::canary_typed_filter_over_text_uuid(&url, true).await;
}

/// The text-PK-vs-uuid-FK mismatch that panics in Toasty's engine on PostgreSQL is
/// refused when the repo connects.
#[tokio::test]
async fn postgres_text_pk_vs_uuid_fk_is_refused() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_text_pk_vs_uuid_fk_is_refused: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<PgArticle>("postgres_text_pk_vs_uuid_fk_is_refused", &url)
        .await
        .is_none()
    {
        return;
    }
    uuid_key_cases::text_pk_vs_blob_fk_is_refused(&url).await;
    // The same schema through the onrush `Repo`, with Resource-derived models.
    repo_cases::mixed_storage_is_refused(&url).await;
}

/// K3: a `#[key] #[auto] id: Uuid` resource through `Repo`, `ActorRepo`, `TxRepo`,
/// `Actions`, relations and pagination on real PostgreSQL (native `uuid`), running the
/// same cases `uuid_keys.rs` does on SQLite.
#[tokio::test]
async fn postgres_uuid_keyed_resource() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_uuid_keyed_resource: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<repo_cases::KrDoc>("postgres_uuid_keyed_resource", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in repo_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<repo_cases::KrDoc>()
        .register::<repo_cases::KrNote>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    repo.check_schema().await.expect("catalog probe passes");
    repo_cases::exercise(&repo).await;
}

/// K6: a uuid owner column with `Actor::user(uuid)` and both kind mismatches on real
/// PostgreSQL, running the same cases `uuid_owner.rs` does on SQLite.
#[tokio::test]
async fn postgres_uuid_owner_scoping() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_uuid_owner_scoping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<owner_cases::UoDoc>("postgres_uuid_owner_scoping", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in owner_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<owner_cases::UoDoc>()
        .register::<owner_cases::UoOld>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    owner_cases::exercise(&repo).await;
}

/// ADR 0006 P0: the runtime writability guards (B1 to B4) on real PostgreSQL, running the
/// cases `writability_guards.rs` runs on SQLite. Each case seeds its own rows.
#[tokio::test]
async fn postgres_writability_guards() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_writability_guards: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<writability_cases::WgPost>("postgres_writability_guards", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in writability_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<writability_cases::WgPost>()
        .register::<writability_cases::WgComment>()
        .register::<writability_cases::WgPolicyDoc>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    writability_cases::exercise(&repo).await;
}

/// ADR 0006 P3: the update hook reads the stored key and managed columns on real PostgreSQL.
#[tokio::test]
async fn postgres_hook_merged_managed() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_hook_merged_managed: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<hook_merged_cases::HmPost>("postgres_hook_merged_managed", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in hook_merged_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<hook_merged_cases::HmPost>()
        .register::<hook_merged_cases::HmIntPost>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    hook_merged_cases::exercise(&repo).await;
}

/// ADR 0011: the rows of a reference `<select>` on real PostgreSQL.
#[tokio::test]
async fn postgres_reference_choices() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_reference_choices: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<choices_cases::ChTag>("postgres_reference_choices", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in choices_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<choices_cases::ChTag>()
        .register::<choices_cases::ChBare>()
        .register::<choices_cases::ChShelf>()
        .register::<choices_cases::ChIntNote>()
        .register::<choices_cases::ChBin>()
        .register::<choices_cases::ChSlot>()
        .register::<choices_cases::ChSku>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    choices_cases::exercise(&repo).await;
}

/// ADR 0015: a key that an actor sends must name a row it can read, on real PostgreSQL.
#[tokio::test]
async fn postgres_reference_checks() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_reference_checks: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<reference_cases::RfCustomer>("postgres_reference_checks", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in reference_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = reference_cases::builder()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    reference_cases::exercise(&repo).await;
}

/// A value that the hook `put`s is held to the per-field rules on real PostgreSQL.
#[tokio::test]
async fn postgres_hook_put_field_rules() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_hook_put_field_rules: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<hook_put_cases::HpWidget>("postgres_hook_put_field_rules", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in hook_put_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<hook_put_cases::HpWidget>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    hook_put_cases::exercise(&repo).await;
}

/// `Changeset::unchanged()` on real PostgreSQL.
#[tokio::test]
async fn postgres_unchanged_action() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_unchanged_action: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<unchanged_cases::UcJob>("postgres_unchanged_action", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in unchanged_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<unchanged_cases::UcJob>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    unchanged_cases::exercise(&repo).await;
}

/// B5: `#[rush(parent)]` over a native `uuid` foreign key on real PostgreSQL.
#[tokio::test]
async fn postgres_parent_key_scoping() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_parent_key_scoping: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<parent_cases::PcBoard>("postgres_parent_key_scoping", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in parent_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<parent_cases::PcBoard>()
        .register::<parent_cases::PcCard>()
        .register::<parent_cases::PcNote>()
        .register::<parent_cases::PcTag>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    parent_cases::exercise(&repo).await;
}

/// The query builder inside a transaction on real PostgreSQL: the trusted and the scoped query,
/// the bulk writes (a cascade is a savepoint there), the notices and the parent narrowing, then
/// a row lock that holds a second transaction back (several connections: multi-threaded).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_query_in_transactions() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_query_in_transactions: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<tx_query_cases::TqNote>("postgres_query_in_transactions", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in tx_query_cases::tables() {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = tx_query_cases::builder()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    tx_query_cases::exercise(&repo).await;
    tx_query_cases::case_lock_rows_blocks_a_second_transaction(&repo).await;
    tx_query_cases::case_fetch_locked_stops_an_oversell(&repo).await;
    tx_query_cases::case_scoped_fetch_locked_rechecks_after_the_wait(&repo).await;
    tx_query_cases::case_opposite_lock_orders_end_one_transaction_with_a_503(&repo).await;
    tx_query_cases::case_a_repeatable_read_lock_on_a_changed_row_is_a_503(&repo).await;
}

/// A write of a soft-deleted row on real PostgreSQL: the trusted, scoped and child forms, then
/// two refunds of one delisted product at once, which only a row lock keeps from losing a unit
/// (several connections: multi-threaded).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_writes_of_trashed_rows() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_writes_of_trashed_rows: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<trashed_cases::TwItem>("postgres_writes_of_trashed_rows", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in trashed_cases::tables() {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = trashed_cases::builder()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    trashed_cases::exercise(&repo).await;
    trashed_cases::case_two_restocks_of_a_trashed_product_both_count(&repo).await;
    trashed_cases::case_two_scoped_restocks_of_a_trashed_child_both_count(&repo).await;
}

/// A bulk delete changes exactly what single deletes of the same rows change, on PostgreSQL:
/// with no change sink (existence reads only) and with one (the notice reads). Then a row that
/// a concurrent transaction moves out of the scope (several connections: multi-threaded).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_bulk_cascade_matches_single_deletes() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_bulk_cascade_matches_single_deletes: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let Some(probe) = connect_or_skip::<bulk_cascade_cases::BcFolder>(
        "postgres_bulk_cascade_matches_single_deletes",
        &url,
    )
    .await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in bulk_cascade_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = bulk_cascade_cases::register(Repo::builder())
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    let cases = bulk_cascade_cases::cases().len();
    assert_eq!(bulk_cascade_cases::differential(&repo).await.len(), cases);
    let _log = onrush_test::ChangeLog::attach_repo(&repo);
    assert_eq!(bulk_cascade_cases::differential(&repo).await.len(), cases);
    bulk_cascade_cases::case_a_row_moved_out_of_scope_during_a_bulk_cascade_stays(&repo).await;
}

/// The audit trail on PostgreSQL (ADR 0033): the audit row joins the transaction of the write,
/// also for a bulk write and a cascade, and a rollback leaves none.
#[tokio::test]
async fn postgres_audit_trail() {
    const NAME: &str = "postgres_audit_trail";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<audit_cases::AuProduct>(NAME, &url).await else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in audit_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = audit_cases::register(Repo::builder())
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    audit_cases::all_cases(&repo).await;
    audit_cases::clear(&repo).await;
    audit_cases::case_concurrent_updates_chain_their_before_values(&repo).await;
    // The migrations case leaves a ledger, which makes `sync_schema` refuse the database. The
    // other tests of this binary share the database in parallel, so the case runs on a
    // database of its own.
    {
        let mut conn = toasty_conn(&repo).await;
        for sql in [
            "DROP DATABASE IF EXISTS onrush_audit_migrations",
            "CREATE DATABASE onrush_audit_migrations",
        ] {
            toasty::sql::statement(sql.to_string())
                .exec(&mut conn)
                .await
                .expect(sql);
        }
    }
    drop(repo);
    let (base, _) = url.rsplit_once('/').expect("a database name in the URL");
    let own_url = format!("{base}/onrush_audit_migrations");
    let repo = audit_cases::register(Repo::builder())
        .connect(&own_url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    let dir = onrush_test::unique_temp_dir("pg-audit-migrations");
    audit_cases::case_migrations_plan_the_audit_table(&repo, &dir).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A bulk delete of a model with relations keeps its matched rows in a temporary table. A role
/// without the `TEMPORARY` privilege gets an error that names it, and nothing changes. A
/// single destroy and a bulk delete of a model without relations need no such table. The case
/// runs in a database of its own: the privilege is revoked from `PUBLIC` there, which would
/// race the other tests in the shared database.
#[tokio::test]
async fn postgres_a_bulk_cascade_without_temporary_names_the_privilege() {
    const NAME: &str = "postgres_a_bulk_cascade_without_temporary_names_the_privilege";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<bulk_cascade_cases::BcFolder>(NAME, &url).await else {
        return;
    };
    let run = |repo: &Repo, sql: String| {
        let repo = repo.clone();
        async move {
            let mut conn = toasty_conn(&repo).await;
            toasty::sql::statement(sql.clone())
                .exec(&mut conn)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    };
    let db = "rush_notemp";
    run(&admin, format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
    run(&admin, format!("CREATE DATABASE {db}")).await;
    run(
        &admin,
        format!("REVOKE TEMPORARY ON DATABASE {db} FROM PUBLIC"),
    )
    .await;
    run(
        &admin,
        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rush_notemp') \
         THEN CREATE ROLE rush_notemp LOGIN PASSWORD 'notemp'; END IF; END $$"
            .to_string(),
    )
    .await;
    let (base, _) = url.rsplit_once('/').expect("a URL with a database");
    let owner = bulk_cascade_cases::register(Repo::builder())
        .connect(&format!("{base}/{db}"))
        .await
        .expect("connect to the new database");
    owner.sync_schema().await.expect("sync_schema");
    run(
        &owner,
        "GRANT USAGE ON SCHEMA public TO rush_notemp".to_string(),
    )
    .await;
    run(
        &owner,
        "GRANT ALL ON ALL TABLES IN SCHEMA public TO rush_notemp".to_string(),
    )
    .await;
    bulk_cascade_cases::build(&owner).await;
    let before = bulk_cascade_cases::snapshot(&owner).await;

    let (scheme, rest) = base.split_once("://").expect("a URL");
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let limited = bulk_cascade_cases::register(Repo::builder())
        .connect(&format!("{scheme}://rush_notemp:notemp@{host}/{db}"))
        .await
        .expect("connect as the role without TEMPORARY");
    use bulk_cascade_cases::{BcBoard, BcItem};
    let err = limited
        .query::<BcBoard>()
        .filter(BcBoard::TAG.eq("b1"))
        .destroy_all()
        .await
        .expect_err("a bulk cascade needs a temporary table");
    let message = format!("{err:?}");
    assert!(
        message.contains("TEMPORARY privilege") && message.contains("BcBoard"),
        "{message}"
    );
    assert_eq!(
        bulk_cascade_cases::snapshot(&owner).await,
        before,
        "nothing changed"
    );
    // No relations: one statement, no table.
    let n = limited
        .query::<BcItem>()
        .filter(BcItem::TAG.eq("i6"))
        .destroy_all()
        .await
        .expect("a model without relations needs no temporary table");
    assert_eq!(n, 1);
    // A single destroy is planned by the engine, with no table.
    let board = limited
        .query::<BcBoard>()
        .filter(BcBoard::TAG.eq("b1"))
        .first()
        .await
        .unwrap()
        .unwrap();
    assert!(limited.destroy::<BcBoard>(board.id).await.unwrap());

    drop(limited);
    drop(owner);
    run(&admin, format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
}

/// Collection actions (create-one through the create path) on real PostgreSQL.
#[tokio::test]
async fn postgres_collection_actions() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_collection_actions: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<collection_cases::CcNote>("postgres_collection_actions", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in collection_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<collection_cases::CcAudit>()
        .register::<collection_cases::CcNote>()
        .register::<collection_cases::CcGated>()
        .register::<collection_cases::CcPlain>()
        .register::<collection_cases::CcPolicyOnly>()
        .register::<collection_cases::CcBoard>()
        .register::<collection_cases::CcCard>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    collection_cases::exercise(&repo).await;
}

/// Struct-form action arguments (`#[derive(ActionInput)]`) on real PostgreSQL.
#[tokio::test]
async fn postgres_action_input() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_action_input: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<action_input_cases::InTask>("postgres_action_input", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in action_input_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<action_input_cases::InTask>()
        .register::<action_input_cases::InCol>()
        .register::<action_input_cases::InParity>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    action_input_cases::exercise(&repo).await;
}

/// `run_many` (a member action over a set of ids, all or nothing) on real PostgreSQL.
#[tokio::test]
async fn postgres_run_many() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_run_many: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<run_many_cases::RmNote>("postgres_run_many", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in run_many_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<run_many_cases::RmAudit>()
        .register::<run_many_cases::RmNote>()
        .register::<run_many_cases::RmPlain>()
        .register::<run_many_cases::RmBoard>()
        .register::<run_many_cases::RmCard>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    run_many_cases::case_overlapping_runs_do_not_deadlock(&repo).await;
    run_many_cases::exercise(&repo).await;
}

/// `after_commit` callbacks of a transaction and of an action, on real PostgreSQL.
#[tokio::test]
async fn postgres_after_commit() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_after_commit: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<after_commit_cases::AcItem>("postgres_after_commit", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in after_commit_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<after_commit_cases::AcItem>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    after_commit_cases::exercise(&repo).await;
}

/// `edges(none)`, `prepare` (outside the transaction, on a pool of one connection) and
/// `Filter::is_actor` (uuid and `i64` keys) on real PostgreSQL.
#[tokio::test]
async fn postgres_engine_pieces() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_engine_pieces: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<engine_cases::EsDoc>("postgres_engine_pieces", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in engine_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .pool(engine_cases::one_connection())
        .register::<engine_cases::EsDoc>()
        .register::<engine_cases::EsUserU>()
        .register::<engine_cases::EsUserI>()
        .register::<engine_cases::EsMember>()
        .register::<engine_cases::EsShelf>()
        .register::<engine_cases::EsItem>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    engine_cases::exercise(&repo).await;
}

/// After-commit change notices on real PostgreSQL: the shared matrix, then item 5 -- a **commit
/// that fails** emits nothing. A `DEFERRABLE INITIALLY DEFERRED` unique constraint lets two
/// inserts of one label succeed inside the transaction (each notice is buffered) and fails only at
/// `COMMIT`, which is the one failure no statement-level check can see.
#[tokio::test]
async fn postgres_change_notices() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_change_notices: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<change_cases::CnNote>("postgres_change_notices", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in change_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = change_cases::register(Repo::builder())
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    change_cases::exercise(&repo).await;
    // Triggers differ by dialect: this case takes the PostgreSQL spelling.
    change_cases::case_a_bulk_cascade_that_fails_changes_nothing(&repo, true).await;

    // Item 5: a commit that fails.
    let mut conn = toasty_conn(&repo).await;
    toasty::sql::statement("DELETE FROM cn_tags")
        .exec(&mut conn)
        .await
        .expect("clears the matrix's rows");
    toasty::sql::statement(
        "ALTER TABLE cn_tags ADD CONSTRAINT cn_tags_label_deferred \
         UNIQUE (label) DEFERRABLE INITIALLY DEFERRED",
    )
    .exec(&mut conn)
    .await
    .expect("adds the deferred constraint");
    drop(conn);
    let log = onrush_test::ChangeLog::attach_repo(&repo);
    let before = repo.count::<change_cases::CnTag>().await.unwrap();
    let outcome = repo
        .transaction(async |tx| {
            tx.create::<change_cases::CnTag>(&params(&[("label", "dup-at-commit")]))
                .await?;
            // Both inserts succeed: the constraint is only checked at COMMIT.
            tx.create::<change_cases::CnTag>(&params(&[("label", "dup-at-commit")]))
                .await?;
            tx.notify_changed::<change_cases::CnTag>(onrush_orm::ChangeKind::Updated, [])?;
            Ok(())
        })
        .await;
    assert!(outcome.is_err(), "the commit itself must fail");
    assert!(log.notices().is_empty(), "{:?}", log.notices());
    assert_eq!(repo.count::<change_cases::CnTag>().await.unwrap(), before);
}

/// An `i64`-keyed parent of `i64`-keyed, parent-scoped children.
#[derive(Clone, toasty::Model, Resource)]
struct PgShelf {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    name: String,
    #[has_many]
    pg_books: onrush_orm::HasMany<PgBook>,
}

/// The `i64`-keyed child of `PgShelf`.
#[derive(Clone, toasty::Model, Resource)]
struct PgBook {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(parent)]
    #[index]
    pg_shelf_id: i64,
    #[belongs_to(key = pg_shelf_id, references = id)]
    pg_shelf: onrush_orm::BelongsTo<PgShelf>,
}

/// A cascade over `i64` keys names the children by integer id and parent key, also inside a
/// transaction (the read before the delete runs on the transaction's connection).
#[tokio::test]
async fn postgres_cascade_notices_over_i64_keys() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_cascade_notices_over_i64_keys: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<PgShelf>("postgres_cascade_notices_over_i64_keys", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in ["pg_books", "pg_shelves"] {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<PgShelf>()
        .register::<PgBook>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    let book = |shelf: i64, title: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<PgBook>(
                Changeset::new()
                    .put(PgBook::TITLE, title)
                    .put(PgBook::PG_SHELF_ID, shelf),
            )
            .await
            .unwrap()
            .id
        }
    };
    for in_tx in [false, true] {
        let shelf = repo
            .create::<PgShelf>(&params(&[("name", "s")]))
            .await
            .unwrap();
        let mut books = vec![book(shelf.id, "a").await, book(shelf.id, "b").await];
        books.sort();
        let log = onrush_test::ChangeLog::attach_repo(&repo);
        if in_tx {
            repo.transaction(async |tx| tx.destroy::<PgShelf>(shelf.id).await)
                .await
                .unwrap();
        } else {
            repo.destroy::<PgShelf>(shelf.id).await.unwrap();
        }
        let gone: Vec<_> = log
            .notices()
            .into_iter()
            .filter(|n| n.resource == "pg_books")
            .collect();
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert_eq!(gone[0].kind, onrush_orm::ChangeKind::Destroyed);
        assert_eq!(gone[0].parent, Some(onrush_orm::AnyId::Int(shelf.id)));
        let mut ids: Vec<i64> = gone[0]
            .ids
            .iter()
            .map(|id| match id {
                onrush_orm::AnyId::Int(n) => *n,
                other => panic!("an i64 key is named as an integer: {other:?}"),
            })
            .collect();
        ids.sort();
        assert_eq!(ids, books, "in_tx = {in_tx}");
        assert_eq!(repo.count::<PgBook>().await.unwrap(), 0);
    }

    // A bulk delete cascades over `i64` keys too: the children go, other parents keep theirs,
    // and the notices name integer ids and parent keys.
    let mut shelves = Vec::new();
    for name in ["a", "b", "c"] {
        let shelf = repo
            .create::<PgShelf>(&params(&[("name", name)]))
            .await
            .unwrap();
        shelves.push(shelf.id);
    }
    let (s1, s2, keep) = (shelves[0], shelves[1], shelves[2]);
    let mut gone = vec![
        book(s1, "1").await,
        book(s1, "2").await,
        book(s2, "3").await,
    ];
    gone.sort();
    let kept = book(keep, "4").await;
    let log = onrush_test::ChangeLog::attach_repo(&repo);
    let removed = repo
        .query::<PgShelf>()
        .filter(PgShelf::ID.is_in([s1, s2]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(removed, 2);
    assert_eq!(repo.count::<PgBook>().await.unwrap(), 1);
    assert!(repo.fetch::<PgBook>(kept).await.unwrap().is_some());
    let notices: Vec<_> = log
        .notices()
        .into_iter()
        .filter(|n| n.resource == "pg_books")
        .collect();
    assert_eq!(notices.len(), 2, "one per shelf: {notices:?}");
    let mut ids: Vec<i64> = notices
        .iter()
        .flat_map(|n| n.ids.iter())
        .map(|id| match id {
            onrush_orm::AnyId::Int(n) => *n,
            other => panic!("an i64 key is named as an integer: {other:?}"),
        })
        .collect();
    ids.sort();
    assert_eq!(ids, gone);
    assert!(notices.iter().all(|n| matches!(
        n.parent,
        Some(onrush_orm::AnyId::Int(p)) if p == s1 || p == s2
    )));
}

/// A parent for the column-privilege case below.
#[derive(Clone, toasty::Model, Resource)]
struct PgRack {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    pg_crates: onrush_orm::HasMany<PgCrate>,
}

/// The child of `PgRack`.
#[derive(Clone, toasty::Model, Resource)]
struct PgCrate {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[index]
    pg_rack_id: Uuid,
    #[belongs_to(key = pg_rack_id, references = id)]
    pg_rack: onrush_orm::BelongsTo<PgRack>,
}

/// The read before a cascade names a column the delete does not (the child key). A role that
/// may delete the children but not read that column makes the read fail alone. The destroy
/// still succeeds, with a coarse notice, also inside a transaction, where a failed statement
/// would abort the transaction without the savepoint around the read.
#[tokio::test]
async fn postgres_a_refused_cascade_read_does_not_fail_the_destroy() {
    const NAME: &str = "postgres_a_refused_cascade_read_does_not_fail_the_destroy";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<PgRack>(NAME, &url).await else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in ["pg_crates", "pg_racks"] {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let admin = Repo::builder()
        .register::<PgRack>()
        .register::<PgCrate>()
        .connect(&url)
        .await
        .expect("connect");
    admin.sync_schema().await.expect("sync_schema on Postgres");
    pg_cluster_ddl(
        &admin,
        &[
        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rush_cascade_limited') \
         THEN CREATE ROLE rush_cascade_limited LOGIN PASSWORD 'limited'; END IF; END $$",
        "GRANT USAGE ON SCHEMA public TO rush_cascade_limited",
        "GRANT ALL ON pg_racks TO rush_cascade_limited",
        "REVOKE ALL ON pg_crates FROM rush_cascade_limited",
        "GRANT DELETE ON pg_crates TO rush_cascade_limited",
        "GRANT SELECT (pg_rack_id) ON pg_crates TO rush_cascade_limited",
        ],
    )
    .await;
    // The same database, as the limited role.
    let (scheme, rest) = url.split_once("://").expect("a URL");
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let limited = Repo::builder()
        .register::<PgRack>()
        .register::<PgCrate>()
        .connect(&format!("{scheme}://rush_cascade_limited:limited@{host}"))
        .await
        .expect("connect as the limited role");

    for in_tx in [false, true] {
        let rack = admin
            .create::<PgRack>(&params(&[("name", "r")]))
            .await
            .unwrap();
        admin
            .create_with::<PgCrate>(
                Changeset::new()
                    .put(PgCrate::LABEL, "c")
                    .put(PgCrate::PG_RACK_ID, rack.id),
            )
            .await
            .unwrap();
        let log = onrush_test::ChangeLog::attach_repo(&limited);
        let removed = if in_tx {
            limited
                .transaction(async |tx| tx.destroy::<PgRack>(rack.id).await)
                .await
        } else {
            limited.destroy::<PgRack>(rack.id).await
        };
        assert!(removed.unwrap(), "in_tx = {in_tx}");
        assert_eq!(
            admin.count::<PgCrate>().await.unwrap(),
            0,
            "in_tx = {in_tx}"
        );
        let crates: Vec<_> = log
            .notices()
            .into_iter()
            .filter(|n| n.resource == "pg_crates")
            .collect();
        assert_eq!(crates.len(), 1, "{crates:?}");
        assert_eq!(
            crates[0].kind,
            onrush_orm::ChangeKind::Bulk(onrush_orm::BulkOp::Destroy),
            "a read that fails gives a coarse notice"
        );
    }

    // A bulk destroy reads the child key for its notices under a savepoint of its own
    // transaction: the role still removes the children, and the notice is coarse too.
    let mut racks = Vec::new();
    for name in ["r1", "r2"] {
        let rack = admin
            .create::<PgRack>(&params(&[("name", name)]))
            .await
            .unwrap();
        for label in ["a", "b"] {
            admin
                .create_with::<PgCrate>(
                    Changeset::new()
                        .put(PgCrate::LABEL, label)
                        .put(PgCrate::PG_RACK_ID, rack.id),
                )
                .await
                .unwrap();
        }
        racks.push(rack.id);
    }
    let log = onrush_test::ChangeLog::attach_repo(&limited);
    let removed = limited
        .query::<PgRack>()
        .filter(PgRack::ID.is_in(racks))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(removed, 2);
    assert_eq!(admin.count::<PgCrate>().await.unwrap(), 0);
    let crates: Vec<_> = log
        .notices()
        .into_iter()
        .filter(|n| n.resource == "pg_crates")
        .collect();
    assert_eq!(crates.len(), 1, "{crates:?}");
    assert_eq!(
        crates[0].kind,
        onrush_orm::ChangeKind::Bulk(onrush_orm::BulkOp::Destroy),
        "a bulk read that fails gives a coarse notice"
    );
}

/// A parent-scoped, uuid-keyed child for the parent-key read below.
#[derive(Clone, toasty::Model, Resource)]
struct PgBin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    pg_parts: onrush_orm::HasMany<PgPart>,
}

/// The child of `PgBin`: its `#[rush(parent)]` key is what the notice reads before a destroy.
#[derive(Clone, toasty::Model, Resource)]
struct PgPart {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(parent)]
    #[index]
    pg_bin_id: Uuid,
    #[belongs_to(key = pg_bin_id, references = id)]
    pg_bin: onrush_orm::BelongsTo<PgBin>,
}

/// The read of the parent key (before a destroy, restore or move) can fail alone: here a
/// row-level security policy raises an error for that one statement, as a lock timeout or a
/// refused column would. Inside a transaction the write still works: the read runs under a
/// savepoint, so the transaction is not aborted, and the notice has no parent. (A refused
/// column cannot make the test: Toasty's own delete reads every column of the row first.)
#[tokio::test]
async fn postgres_a_failed_parent_key_read_does_not_fail_the_destroy() {
    const NAME: &str = "postgres_a_failed_parent_key_read_does_not_fail_the_destroy";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<PgBin>(NAME, &url).await else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in ["pg_parts", "pg_bins"] {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let admin = Repo::builder()
        .register::<PgBin>()
        .register::<PgPart>()
        .connect(&url)
        .await
        .expect("connect");
    admin.sync_schema().await.expect("sync_schema on Postgres");
    pg_cluster_ddl(
        &admin,
        &[
        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rush_parent_limited') \
         THEN CREATE ROLE rush_parent_limited LOGIN PASSWORD 'limited'; END IF; END $$",
        "GRANT USAGE ON SCHEMA public TO rush_parent_limited",
        "GRANT ALL ON pg_bins, pg_parts TO rush_parent_limited",
        // Raises for the one statement that reads the parent key, and for no other.
        "CREATE OR REPLACE FUNCTION rush_refuse_parent_read() RETURNS boolean LANGUAGE plpgsql \
         AS $$ BEGIN IF current_query() LIKE 'SELECT \"pg_bin_id\", \"id\"%' THEN \
         RAISE EXCEPTION 'refused'; END IF; RETURN true; END $$",
        "GRANT EXECUTE ON FUNCTION rush_refuse_parent_read() TO rush_parent_limited",
        "ALTER TABLE pg_parts ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY rush_refuse ON pg_parts FOR SELECT TO rush_parent_limited \
         USING (rush_refuse_parent_read())",
        // Permissive policies are ORed, so the rest has none for `SELECT`.
        "CREATE POLICY rush_delete ON pg_parts FOR DELETE TO rush_parent_limited USING (true)",
        "CREATE POLICY rush_insert ON pg_parts FOR INSERT TO rush_parent_limited WITH CHECK (true)",
        ],
    )
    .await;
    let (scheme, rest) = url.split_once("://").expect("a URL");
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let limited = Repo::builder()
        .register::<PgBin>()
        .register::<PgPart>()
        .connect(&format!("{scheme}://rush_parent_limited:limited@{host}"))
        .await
        .expect("connect as the limited role");

    for in_tx in [false, true] {
        let bin = admin
            .create::<PgBin>(&params(&[("name", "b")]))
            .await
            .unwrap();
        let part = admin
            .create_with::<PgPart>(
                Changeset::new()
                    .put(PgPart::LABEL, "p")
                    .put(PgPart::PG_BIN_ID, bin.id),
            )
            .await
            .unwrap();
        let log = onrush_test::ChangeLog::attach_repo(&limited);
        let removed = if in_tx {
            limited
                .transaction(async |tx| {
                    let removed = tx.destroy::<PgPart>(part.id).await?;
                    // The transaction is alive after the failed read.
                    tx.count::<PgBin>().await?;
                    Ok(removed)
                })
                .await
        } else {
            limited.destroy::<PgPart>(part.id).await
        };
        assert!(removed.unwrap(), "in_tx = {in_tx}");
        assert!(admin.fetch::<PgPart>(part.id).await.unwrap().is_none());
        let notices: Vec<_> = log
            .notices()
            .into_iter()
            .filter(|n| n.resource == "pg_parts")
            .collect();
        assert!(!notices.is_empty(), "in_tx = {in_tx}");
        assert!(
            notices.iter().all(|n| n.parent.is_none()),
            "a read that fails gives a parentless notice: {notices:?}"
        );
    }
}

/// K4: the raw-SQL paths over a native `uuid` key and foreign key, and over the same
/// columns stored as text, on real PostgreSQL.
#[tokio::test]
async fn postgres_uuid_raw_sql() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_uuid_raw_sql: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<raw_cases::RwPost>("postgres_uuid_raw_sql", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in raw_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<raw_cases::RwPost>()
        .register::<raw_cases::RwComment>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    repo.check_schema().await.expect("catalog probe passes");
    raw_cases::exercise_default(&repo).await;
    // A text-stored uuid is refused at connect on PostgreSQL.
    let err = match Repo::builder()
        .register::<raw_cases::RwTxtPost>()
        .register::<raw_cases::RwTxtComment>()
        .connect(&url)
        .await
    {
        Ok(_) => panic!("text-stored uuid must be refused on PostgreSQL"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("native `uuid`"), "{err}");
}

/// K4: a live `bigint` under a `Uuid` model (and the reverse) fails boot with a named
/// error instead of a driver error on the first request, on `information_schema`.
#[tokio::test]
async fn postgres_schema_check_compares_column_types() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_schema_check_compares_column_types: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let Some(_) = connect_or_skip::<schema_type_cases::TyIntPost>(
        "postgres_schema_check_compares_column_types",
        &url,
    )
    .await
    else {
        return;
    };
    schema_type_cases::cases(&url, &schema_type_cases::POSTGRES).await;
}

/// D6/B4.3: a `T` / `Option<T>` mismatch is a boot error under strict nullability (the default) and diffs to `ALTER COLUMN … NOT NULL`.
#[tokio::test]
async fn postgres_strict_nullability_refuses_drift_and_diffs() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_strict_nullability_refuses_drift_and_diffs: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let Some(admin) = connect_or_skip::<nullability_cases::NdReq>(
        "postgres_strict_nullability_refuses_drift_and_diffs",
        &url,
    )
    .await
    else {
        return;
    };
    // Case 1b runs `migrate`, so it fills the `schema_migrations` ledger for a moment. In the
    // shared database, `sync_schema` of a parallel test would refuse it then. Own a database.
    let own = own_database(&admin, &url, "rush_nullability").await;
    nullability_cases::cases(&own, true).await;
    drop_database(&admin, "rush_nullability").await;
}

/// Create (again) a throwaway database `db` on the server of `url`, and return its URL. A test
/// that fills the `schema_migrations` ledger needs one: `sync_schema` refuses a database with a
/// ledger, and the other tests of this binary call it on the shared database in parallel.
async fn own_database(admin: &Repo, url: &str, db: &str) -> String {
    drop_database(admin, db).await;
    admin_exec(admin, format!("CREATE DATABASE {db}")).await;
    // The same server, the throwaway database: swap the path of the URL, keep its query.
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (url, String::new()),
    };
    let (server, _) = base.rsplit_once('/').expect("a database name in the URL");
    format!("{server}/{db}{query}")
}

async fn drop_database(admin: &Repo, db: &str) {
    admin_exec(admin, format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
}

async fn admin_exec(admin: &Repo, sql: String) {
    let mut conn = toasty_conn(admin).await;
    toasty::sql::statement(sql.clone())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Adopting managed migrations on PostgreSQL. It owns a throwaway database: the cases
/// fill the `schema_migrations` ledger, and `sync_schema` refuses a database with a
/// ledger, so they must not share the database of the other tests.
#[tokio::test]
async fn postgres_baseline_adoption() {
    const NAME: &str = "postgres_baseline_adoption";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<baseline_cases::BlItem>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_baseline").await;
    baseline_cases::cases(&own, true).await;
    drop_database(&admin, "rush_baseline").await;
}

/// The first deploy of a database that `sync_schema` made, with more migration files than the
/// baseline (R6-1), on PostgreSQL. It owns a database like the adoption case.
#[tokio::test]
async fn postgres_first_deploy_of_a_synced_database() {
    const NAME: &str = "postgres_first_deploy_of_a_synced_database";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<baseline_cases::BlItem>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_first_deploy").await;
    baseline_cases::first_deploy_cases(&own).await;
    drop_database(&admin, "rush_first_deploy").await;
}

/// The catch-up of a nullable foreign-key column on PostgreSQL: `NOT VALID`, then `VALIDATE`.
#[tokio::test]
async fn postgres_catch_up_adds_a_foreign_key_column() {
    const NAME: &str = "postgres_catch_up_adds_a_foreign_key_column";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<baseline_cases::BlItem>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_fk_catch_up").await;
    baseline_cases::fk_catch_up_cases(&own).await;
    drop_database(&admin, "rush_fk_catch_up").await;
}

/// The catch-up of a NOT NULL uuid column on PostgreSQL: the advice runs, and the second run
/// adopts the database.
#[tokio::test]
async fn postgres_uuid_catch_up_gives_advice_that_works() {
    const NAME: &str = "postgres_uuid_catch_up_gives_advice_that_works";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<baseline_cases::BlItem>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_uuid_catch_up").await;
    baseline_cases::uuid_catch_up_cases(&own).await;
    drop_database(&admin, "rush_uuid_catch_up").await;
}

/// ADR 0021: the `FOREIGN KEY` of every `belongs_to` on PostgreSQL: the schema, the delete rules,
/// a cycle (an `ALTER TABLE`), the baseline SQL, and an old database that the diff upgrades. It
/// owns a database because the cases keep a migrations ledger.
#[tokio::test]
async fn postgres_foreign_keys() {
    const NAME: &str = "postgres_foreign_keys";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<fk_cases::FkAuthor>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_fk").await;
    let repo = fk_cases::register(Repo::builder())
        .connect(&own)
        .await
        .expect("connect");
    fk_cases::schema_and_enforcement(&repo).await;
    fk_cases::cascades(&repo).await;
    fk_cases::one_sided(&repo).await;
    fk_cases::has_one_pair(&repo).await;
    fk_cases::nested_creates(&repo).await;
    fk_cases::baseline_sql(&repo, true).await;
    fk_cases::old_database(&repo, true).await;
    fk_cases::switched_off(&own).await;
    drop(repo);
    drop_database(&admin, "rush_fk").await;
}

/// R7-6 and R7-7 on PostgreSQL: a required owner column is added nullable and tightened later,
/// and a column that becomes NOT NULL takes the declared default.
#[tokio::test]
async fn postgres_owner_column_and_declared_default() {
    const NAME: &str = "postgres_owner_column_and_declared_default";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<migration_owner_cases::MoUser>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_owner_column").await;
    migration_owner_cases::owner_column(&own, true).await;
    migration_owner_cases::tighten_with_default(&own, true).await;
    migration_owner_cases::boot_refusal_is_plain(&own).await;
    drop_database(&admin, "rush_owner_column").await;
}

/// R4-2, R4-3, R4-4: a column that becomes NOT NULL (`SET NOT NULL`, failing while a row holds
/// NULL), a key whose `ON DELETE` action changed (drop and add the constraint), and the
/// `mark-applied` shape check of both. It owns a database: the cases keep a migrations ledger.
#[tokio::test]
async fn postgres_migration_edges() {
    const NAME: &str = "postgres_migration_edges";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<migration_edge_cases::MeOwner>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_edges").await;
    migration_edge_cases::tighten_and_relax(&own, true).await;
    migration_edge_cases::key_action_drift(&own, true).await;
    migration_edge_cases::key_action_only(&own, true).await;
    migration_edge_cases::mark_applied_checks_constraints(&own, true).await;
    migration_edge_cases::mark_applied_accepts_a_sync_schema_database(&own).await;
    drop_database(&admin, "rush_edges").await;
}

/// R3-B2: a delete that another table still blocks is a 409 that names the blocker, on
/// PostgreSQL too (the pre-check runs under a savepoint inside a transaction).
#[tokio::test]
async fn postgres_blocked_delete_is_a_409() {
    const NAME: &str = "postgres_blocked_delete_is_a_409";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<fk_blocked_cases::FkbProduct>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_fk_blocked").await;
    let repo = fk_blocked_cases::register(Repo::builder())
        .connect(&own)
        .await
        .expect("connect");
    fk_blocked_cases::cases(&repo).await;
    drop(repo);
    drop_database(&admin, "rush_fk_blocked").await;
}

/// R3-B4 on PostgreSQL: a file with `-- rush:no-transaction` runs `CREATE INDEX CONCURRENTLY`,
/// which PostgreSQL refuses inside a transaction, and the version is recorded. The same file
/// without the marker fails. A marked file that fails part-way is not recorded.
#[tokio::test]
async fn postgres_no_transaction_marker() {
    const NAME: &str = "postgres_no_transaction_marker";
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping {NAME}: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(admin) = connect_or_skip::<fk_blocked_cases::FkbProduct>(NAME, &url).await else {
        return;
    };
    let own = own_database(&admin, &url, "rush_no_tx").await;
    let repo = Repo::builder().connect(&own).await.expect("connect");
    let dir = onrush_test::unique_temp_dir("pg-no-tx");
    std::fs::create_dir_all(&dir).unwrap();
    let write = |version: &str, up: &str| {
        std::fs::write(dir.join(format!("{version}.sql")), up).unwrap();
    };
    write(
        "20260101000000_table",
        "CREATE TABLE \"nt_pg\" (\"id\" INT PRIMARY KEY, \"v\" INT);\n",
    );
    write(
        "20260101000001_index",
        "CREATE INDEX CONCURRENTLY \"nt_pg_plain\" ON \"nt_pg\" (\"v\");\n",
    );
    let err = migrations::migrate(&repo, &dir)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("CONCURRENTLY"), "{err}");
    write(
        "20260101000001_index",
        "-- rush:no-transaction\nCREATE INDEX CONCURRENTLY \"nt_pg_v\" ON \"nt_pg\" (\"v\");\n",
    );
    migrations::migrate(&repo, &dir).await.unwrap();
    let status = migrations::status(&repo, &dir).await.unwrap();
    assert!(status.iter().all(|s| s.applied), "{status:?}");
    // Fails at its second statement: the first stays, and nothing is recorded.
    write(
        "20260101000002_broken",
        "-- rush:no-transaction\nDROP INDEX CONCURRENTLY \"nt_pg_v\";\nINSERT INTO \"nt_missing\" VALUES (1);\n",
    );
    let err = migrations::migrate(&repo, &dir)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("NOT undone"), "{err}");
    let status = migrations::status(&repo, &dir).await.unwrap();
    assert_eq!(status.iter().filter(|s| s.applied).count(), 2, "{status:?}");
    // The connection is usable, and the index is gone (the first statement ran).
    write(
        "20260101000002_broken",
        "-- rush:no-transaction\nDROP INDEX CONCURRENTLY IF EXISTS \"nt_pg_v\";\n",
    );
    migrations::migrate(&repo, &dir).await.unwrap();

    // R3-6 on PostgreSQL: `mark-applied` folds a bare name to lower case, as PostgreSQL does.
    let mixed = onrush_test::unique_temp_dir("pg-mark-mixed");
    std::fs::create_dir_all(&mixed).unwrap();
    let sql = "CREATE TABLE Mixed_Case (Some_Col INT, \"Quoted\" INT)";
    std::fs::write(mixed.join("20270101000000_mixed.sql"), format!("{sql};\n")).unwrap();
    let missing = migrations::mark_applied(&repo, &mixed, "20270101000000_mixed")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        missing.contains("table `mixed_case` is missing"),
        "{missing}"
    );
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    migrations::mark_applied(&repo, &mixed, "20270101000000_mixed")
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&mixed);
    let _ = std::fs::remove_dir_all(&dir);
    drop(repo);
    drop_database(&admin, "rush_no_tx").await;
}

/// K4: `sql::id_value` binds a uuid natively on PostgreSQL and an i64 as an integer.
#[tokio::test]
async fn postgres_id_value_binds_ids() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_id_value_binds_ids: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) =
        connect_or_skip::<id_value_cases::IvDoc>("postgres_id_value_binds_ids", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in id_value_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<id_value_cases::IvDoc>()
        .register::<id_value_cases::IvNum>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    id_value_cases::cases(&repo).await;
}

/// U3: `legacy_id` reads a hand-made `onrush_id_map` whose `new_id` is a `uuid` or a `bytea`
/// column, and answers `None` while the table is missing.
#[tokio::test]
async fn postgres_legacy_id_reads_the_map() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_legacy_id_reads_the_map: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(_) =
        connect_or_skip::<legacy_id_cases::LgPost>("postgres_legacy_id_reads_the_map", &url).await
    else {
        return;
    };
    legacy_id_cases::cases(&url, legacy_id_cases::POSTGRES_UUID).await;
    legacy_id_cases::cases(&url, legacy_id_cases::POSTGRES_BYTEA).await;
}

/// U3: `stamp` reads a hand-made `onrush_id_migration` and answers `None` while it is missing.
#[tokio::test]
async fn postgres_stamp_reads_the_migration_table() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_stamp_reads_the_migration_table: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let Some(_) = connect_or_skip::<legacy_id_cases::LgPost>(
        "postgres_stamp_reads_the_migration_table",
        &url,
    )
    .await
    else {
        return;
    };
    legacy_id_cases::stamp_cases(&url).await;
}

/// K4: the differ adds a nullable uuid column as `UUID` and refuses a NOT NULL one.
#[tokio::test]
async fn postgres_diff_renders_uuid_columns() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_diff_renders_uuid_columns: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(_) = connect_or_skip::<migration_uuid_cases::v1::MuThing>(
        "postgres_diff_renders_uuid_columns",
        &url,
    )
    .await
    else {
        return;
    };
    migration_uuid_cases::cases(&url, " CASCADE", "UUID").await;
}

/// `rush db diff` over exact `Decimal` columns on PostgreSQL: a `NUMERIC` column, a `0`
/// default for a NOT NULL one, and no drift afterwards.
#[tokio::test]
async fn postgres_diff_renders_decimal_columns() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_diff_renders_decimal_columns: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(_) = connect_or_skip::<migration_decimal_cases::v1::MdThing>(
        "postgres_diff_renders_decimal_columns",
        &url,
    )
    .await
    else {
        return;
    };
    migration_decimal_cases::cases(&url, " CASCADE", "NUMERIC", "0").await;
}

/// A `Uuid`-keyed model with a `Uuid` reference column, default (native `uuid`) storage.
#[derive(Clone, toasty::Model, Resource)]
#[table = "zd_comments"]
struct ZdComment {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
    #[index]
    post_id: onrush_orm::uuid::Uuid,
}

/// The same table with the reference column stored as text.
#[derive(Clone, toasty::Model, Resource)]
#[table = "zd_comments"]
struct ZdTextComment {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
    #[index]
    #[column(type = text)]
    post_id: onrush_orm::uuid::Uuid,
}

async fn pg_exec(repo: &Repo, sql: &str) {
    let mut conn = toasty_conn(repo).await;
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// K4: a native-`uuid` model column that is live as `bytea` or `text` (or a text PK) must
/// fail the boot check with a named `table.column` error, and the raw reads (which skip the
/// boot check when a caller never runs it) must return an `Err`/`Ok`, never panic the task:
/// toasty-driver-postgresql panics decoding a typed `Uuid` hint over such a cell.
#[tokio::test]
async fn postgres_uuid_model_over_bytea_or_text_is_a_named_error_not_a_panic() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_uuid_model_over_bytea_or_text_is_a_named_error_not_a_panic: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let Some(setup) = connect_or_skip::<ZdComment>("postgres_uuid_drift", &url).await else {
        return;
    };
    let cases = [
        (
            "post_id",
            "CREATE TABLE zd_comments (id UUID NOT NULL PRIMARY KEY, body TEXT NOT NULL, post_id BYTEA NOT NULL)",
            "INSERT INTO zd_comments (id, body, post_id) VALUES ('0190aaaa-bbbb-7ccc-8ddd-eeeeffff0001', 'g', '\\x0102')",
        ),
        (
            "post_id",
            "CREATE TABLE zd_comments (id UUID NOT NULL PRIMARY KEY, body TEXT NOT NULL, post_id TEXT NOT NULL)",
            "INSERT INTO zd_comments (id, body, post_id) VALUES ('0190aaaa-bbbb-7ccc-8ddd-eeeeffff0001', 'g', 'not-a-uuid')",
        ),
        (
            "id",
            "CREATE TABLE zd_comments (id TEXT NOT NULL PRIMARY KEY, body TEXT NOT NULL, post_id UUID NOT NULL)",
            "INSERT INTO zd_comments (id, body, post_id) VALUES ('garbage', 'g', '0190aaaa-bbbb-7ccc-8ddd-eeeeffff0001')",
        ),
    ];
    for (column, ddl, row) in cases {
        pg_exec(&setup, "DROP TABLE IF EXISTS zd_comments CASCADE").await;
        pg_exec(&setup, ddl).await;
        pg_exec(
            &setup,
            "CREATE INDEX zd_comments_post_id ON zd_comments (post_id)",
        )
        .await;
        pg_exec(&setup, row).await;
        let repo = Repo::builder()
            .register::<ZdComment>()
            .connect(&url)
            .await
            .expect("connect");
        let err = repo.sync_schema().await.unwrap_err().to_string();
        assert!(
            err.contains(&format!("zd_comments.{column}")),
            "names the column: {err}"
        );
        assert!(repo.check_schema().await.is_err());
        // The raw reads on their own: no panic, whatever they return.
        let r = repo.clone();
        let joined = tokio::spawn(async move {
            let _ = r.query::<ZdComment>().group_count(ZdComment::POST_ID).await;
            let _ = r
                .query::<ZdComment>()
                .filter(ZdComment::BODY.eq("g"))
                .delete_unless_last(SiblingGuard::Require, "post_id")
                .await;
            let _ = r
                .query::<ZdComment>()
                .filter(ZdComment::BODY.eq("g"))
                .delete_unless_last(SiblingGuard::Require, "body")
                .await;
        })
        .await;
        assert!(joined.is_ok(), "a raw uuid read panicked: {joined:?}");
    }
    pg_exec(&setup, "DROP TABLE IF EXISTS zd_comments CASCADE").await;
}

/// K4: a `#[column(type = text)]` uuid column is refused at connect on PostgreSQL (the typed
/// path panics in Toasty 0.8 there), naming the column and the fix.
#[tokio::test]
async fn postgres_text_stored_uuid_is_refused_at_connect() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_text_stored_uuid_is_refused_at_connect: TEST_DATABASE_URL is not set"
        );
        return;
    };
    if connect_or_skip::<PgArticle>("postgres_text_stored_uuid_is_refused_at_connect", &url)
        .await
        .is_none()
    {
        return;
    }
    let err = match Repo::builder()
        .register::<ZdTextComment>()
        .connect(&url)
        .await
    {
        Ok(_) => panic!("a text-stored uuid must be refused on PostgreSQL"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("zd_comments.post_id"),
        "names the column: {err}"
    );
    assert!(err.contains("native `uuid`"), "names the fix: {err}");
}

/// Runs role and privilege DDL under a cluster-wide advisory lock. Roles are global to the
/// cluster, and `GRANT ... ON SCHEMA public` rewrites the one `pg_namespace` row of the schema
/// that every test shares. Two tests that run it at once fail with `tuple concurrently updated`
/// (SQLSTATE XX000). The lock makes them take turns. It is a session lock on one connection,
/// so the statements and the unlock share it. Each test still uses its own role name.
async fn pg_cluster_ddl(repo: &Repo, statements: &[&str]) {
    // Any constant: all role DDL of this suite must agree on it.
    const LOCK: i64 = 0x7275_7368_5f64_646c;
    let mut conn = toasty_conn(repo).await;
    toasty::sql::statement(format!("SELECT pg_advisory_lock({LOCK})"))
        .exec(&mut conn)
        .await
        .expect("take the role DDL lock");
    let mut failure = None;
    for sql in statements {
        if let Err(e) = toasty::sql::statement(sql.to_string())
            .exec(&mut conn)
            .await
        {
            failure = Some(format!("{sql}: {e}"));
            break;
        }
    }
    toasty::sql::statement(format!("SELECT pg_advisory_unlock({LOCK})"))
        .exec(&mut conn)
        .await
        .expect("release the role DDL lock");
    if let Some(message) = failure {
        panic!("{message}");
    }
}

/// A raw Toasty connection for the DROP TABLE reset (the repo's own surface has
/// no "drop table", deliberately).
async fn toasty_conn(repo: &Repo) -> toasty::db::Connection {
    repo.db().connection().await.expect("acquires a connection")
}

/// Substring of the error Toasty's `Connect::new` returns when
/// `TEST_DATABASE_URL` names the `postgres`/`postgresql` scheme but this
/// crate was built without `--features postgres` — see
/// `toasty-0.8.0/src/db/connect.rs`: `Error::unsupported_feature("\`postgresql\`
/// feature not enabled")`. Distinct in shape from any genuine connection
/// failure (auth, host, database-not-found), which Toasty/tokio-postgres
/// phrase entirely differently and never with this text.
const POSTGRES_FEATURE_NOT_COMPILED_IN: &str = "feature not enabled";

/// Connect to `url`, skipping the test loudly (return `None`) *only* when the
/// failure is Toasty's "driver feature not compiled in" error — i.e.
/// `TEST_DATABASE_URL` is set but this crate was built without `--features
/// postgres`. Any other connection failure (wrong password, wrong database,
/// unreachable host — a genuine misconfiguration of a real attempt to run
/// this suite) panics instead: silently treating those the same as "no
/// driver compiled in" would make the whole Postgres lane fail-open — a
/// broken `TEST_DATABASE_URL` would print three passing tests and exit 0,
/// exactly the sort of silent-green this suite's module doc promises never
/// happens. See that doc for the fuller account.
async fn connect_or_skip<M: toasty::schema::Model + 'static>(
    test_name: &str,
    url: &str,
) -> Option<Repo> {
    match Repo::builder().register::<M>().connect(url).await {
        Ok(repo) => Some(repo),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains(POSTGRES_FEATURE_NOT_COMPILED_IN) {
                eprintln!(
                    "skipping {test_name}: crate wasn't built with `--features postgres` \
                     ({msg}) — rebuild with the feature to actually run this test"
                );
                return None;
            }
            panic!(
                "{test_name}: failed to connect to Postgres at the URL in \
                 TEST_DATABASE_URL: {msg}\n(this is a genuine connection failure — bad \
                 password, wrong database, unreachable host — not \"the postgres feature \
                 isn't compiled in\", so it must fail the run rather than skip quietly)"
            );
        }
    }
}

// --- Query::delete_unless_last: the last-factor race, on real PostgreSQL ----
//
// This is the test the bug in `onrush_auth::passkey::remove_unless_last_factor`
// (which ran on this guard up to 0.25) hid from: a `COUNT(*) > 1` subquery folded into a `DELETE`'s own `WHERE`
// clause looks race-safe ("a statement and its own WHERE clause run
// atomically") but isn't, on PostgreSQL specifically — PostgreSQL only locks
// the row(s) a statement *matches*, and two `DELETE`s targeting two different
// sibling rows never match the same row, so they never conflict, and each
// evaluates its `COUNT(*)` against its own READ COMMITTED snapshot. See
// `onrush_orm::aggregate::execute_delete_unless_last`'s doc for the fix (an
// explicit `SELECT … FOR UPDATE` lock on every row sharing the sibling-scoping
// value, which two racing calls both touch and therefore genuinely conflict
// on).

#[derive(Clone, toasty::Model, Resource)]
struct PgCredential {
    #[key]
    #[auto]
    id: Uuid,
    user_id: i64,
    #[rush(required)]
    label: String,
}

async fn pg_seed(repo: &Repo, user_id: i64, label: &str) -> Uuid {
    let row: PgCredential = repo
        .create_with(
            Changeset::new()
                .put(PgCredential::USER_ID, user_id)
                .put(PgCredential::LABEL, label),
        )
        .await
        .unwrap();
    row.id
}

const PG_RACE_ROUNDS: i64 = 25;

/// One round of the guarded race: a fresh two-row sibling group, two
/// connections racing to remove a *different* row each, synchronized so both
/// reads land before either write commits in the overwhelming majority of
/// runs. Returns the survivor count — `1` is correct, `0` is the bug.
async fn pg_race_round_guarded(url: &str, user_id: i64) -> u64 {
    let repo = Repo::builder()
        .register::<PgCredential>()
        .connect(url)
        .await
        .unwrap();
    let a = pg_seed(&repo, user_id, "a").await;
    let b = pg_seed(&repo, user_id, "b").await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for target in [a, b] {
        let repo = Repo::builder()
            .register::<PgCredential>()
            .connect(url)
            .await
            .unwrap();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            repo.query::<PgCredential>()
                .filter(PgCredential::ID.eq(target))
                .filter(PgCredential::USER_ID.eq(user_id))
                .delete_unless_last(SiblingGuard::Require, "user_id")
                .await
                .unwrap()
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    repo.query::<PgCredential>()
        .filter(PgCredential::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

/// The naive, pre-fix shape this replaces: count survivors, then
/// unconditionally `destroy` if more than one — two separate statements, no
/// lock, no transaction. Run through the identical harness as the control
/// that proves this test actually detects the bug it exists to catch — this
/// is the exact reproduction the task brief describes (22/25 lost pre-fix on
/// real Postgres).
async fn pg_race_round_bypassed(url: &str, user_id: i64) -> u64 {
    let repo = Repo::builder()
        .register::<PgCredential>()
        .connect(url)
        .await
        .unwrap();
    let a = pg_seed(&repo, user_id, "a").await;
    let b = pg_seed(&repo, user_id, "b").await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for target in [a, b] {
        let repo = Repo::builder()
            .register::<PgCredential>()
            .connect(url)
            .await
            .unwrap();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let siblings = repo
                .query::<PgCredential>()
                .filter(PgCredential::USER_ID.eq(user_id))
                .count()
                .await
                .unwrap();
            if siblings > 1 {
                repo.destroy::<PgCredential>(target).await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    repo.query::<PgCredential>()
        .filter(PgCredential::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_delete_unless_last_race() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_delete_unless_last_race: TEST_DATABASE_URL is not set \
             (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };

    let Some(setup_repo) =
        connect_or_skip::<PgCredential>("postgres_delete_unless_last_race", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&setup_repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS pg_credentials")
        .exec(&mut conn)
        .await;
    drop(conn);
    setup_repo
        .sync_schema()
        .await
        .expect("sync_schema on Postgres");

    let mut guarded_zeroed = 0;
    let mut guarded_not_one = 0;
    for round in 0..PG_RACE_ROUNDS {
        let survivors = pg_race_round_guarded(&url, round).await;
        if survivors == 0 {
            guarded_zeroed += 1;
        }
        // Same tightening as the SQLite harness: `zeroed == 0` alone also
        // passes for a guard that live-locked and refused *both* racers
        // (survivors == 2) every round instead of genuinely resolving the
        // conflict — assert the exactly-one-winner outcome directly too.
        if survivors != 1 {
            guarded_not_one += 1;
        }
    }
    eprintln!(
        "postgres_delete_unless_last_race: guarded — {guarded_zeroed}/{PG_RACE_ROUNDS} \
         rounds lost a sibling to zero"
    );
    assert_eq!(
        guarded_zeroed, 0,
        "delete_unless_last must never leave a group of two at zero survivors on \
         PostgreSQL ({guarded_zeroed}/{PG_RACE_ROUNDS} rounds did)"
    );
    assert_eq!(
        guarded_not_one, 0,
        "exactly one of the two racing removals must win every round on PostgreSQL — \
         got a survivor count other than 1 in {guarded_not_one}/{PG_RACE_ROUNDS} rounds \
         (2 would mean the guard live-locked and refused both racers instead of \
         resolving the race)"
    );

    let mut bypassed_zeroed = 0;
    for round in 0..PG_RACE_ROUNDS {
        let survivors = pg_race_round_bypassed(&url, 1_000_000 + round).await;
        if survivors == 0 {
            bypassed_zeroed += 1;
        }
    }
    eprintln!(
        "postgres_delete_unless_last_race: bypassed-guard control — \
         {bypassed_zeroed}/{PG_RACE_ROUNDS} rounds lost a sibling to zero (expected: > 0 \
         — this is what proves the harness detects the bug it exists to catch)"
    );
    assert!(
        bypassed_zeroed > 0,
        "the naive check-then-act control was expected to lose rows at least once in \
         {PG_RACE_ROUNDS} rounds on real PostgreSQL — got {bypassed_zeroed}/{PG_RACE_ROUNDS}; \
         if this ever reads 0, the harness itself may no longer be exercising the race"
    );
}

// --- Query::delete_unless_last: N-way races, on real PostgreSQL ------------
//
// Generalizes `pg_race_round_guarded` from 2 siblings/2 racers to `n`/`n` —
// the PostgreSQL half of the "2-, 3-, and 5-way … races" this crate's race
// harness is cited as having in `execute_delete_unless_last`'s doc (the
// SQLite half lives in `delete_unless_last.rs`'s `race_round_n_way`). Every
// racer's sibling-group lock (`SELECT … FOR UPDATE`, ordered by primary key)
// covers the *entire* n-row group regardless of which row it individually
// targets, so all `n` concurrent transactions contend on the same locked row
// set and serialize; each one that proceeds re-reads the post-commit state.
// That makes the outcome deterministic: exactly one survivor every round,
// for any `n` — and zero deadlocks, since every racer locks the group in the
// same primary-key order.
//
// Each of the two tests below gets its own model/table (`PgTrio` →
// `pg_trios`, `PgQuintet` → `pg_quintets`), distinct from `PgCredential`
// above and from each other — `postgres_delete_unless_last_race` and these
// two tests are separate `#[tokio::test]` functions that cargo runs
// concurrently by default, and each does its own `DROP TABLE IF EXISTS` +
// `sync_schema` at startup, which would otherwise race against any other
// test sharing the same table.

#[derive(Clone, toasty::Model, Resource)]
struct PgTrio {
    #[key]
    #[auto]
    id: Uuid,
    user_id: i64,
    #[rush(required)]
    label: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct PgQuintet {
    #[key]
    #[auto]
    id: Uuid,
    user_id: i64,
    #[rush(required)]
    label: String,
}

/// One round of the N-way race, generic over which of the two identically-shaped
/// models (`PgTrio` or `PgQuintet`) owns the table this round runs against: `n`
/// siblings, `n` racers each removing a distinct one, synchronized by a single
/// `n`-party barrier. Returns the final survivor count — `1` is the
/// (deterministic) correct outcome, `0` is the bug. A `macro_rules!` rather than
/// a generic function because the per-model `ID`/`USER_ID` filter constants and
/// `create_with` target type are resolved by macro-generated inherent items, not
/// a shared trait.
macro_rules! pg_race_round_n_way {
    ($model:ty, $url:expr, $user_id:expr, $n:expr) => {{
        async fn go(url: &str, user_id: i64, n: usize) -> u64 {
            let repo = Repo::builder()
                .register::<$model>()
                .connect(url)
                .await
                .unwrap();
            let mut targets = Vec::with_capacity(n);
            for i in 0..n {
                let row: $model = repo
                    .create_with(
                        Changeset::new()
                            .put(<$model>::USER_ID, user_id)
                            .put(<$model>::LABEL, format!("s{i}")),
                    )
                    .await
                    .unwrap();
                targets.push(row.id);
            }

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(n));
            let mut tasks = Vec::new();
            for target in targets {
                let repo = Repo::builder()
                    .register::<$model>()
                    .connect(url)
                    .await
                    .unwrap();
                let barrier = barrier.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    repo.query::<$model>()
                        .filter(<$model>::ID.eq(target))
                        .filter(<$model>::USER_ID.eq(user_id))
                        .delete_unless_last(SiblingGuard::Require, "user_id")
                        .await
                        .unwrap()
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }
            repo.query::<$model>()
                .filter(<$model>::USER_ID.eq(user_id))
                .count()
                .await
                .unwrap()
        }
        go($url, $user_id, $n).await
    }};
}

const PG_N_WAY_ROUNDS: i64 = 10;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn postgres_delete_unless_last_three_way_race() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_delete_unless_last_three_way_race: TEST_DATABASE_URL is not \
             set (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };
    let Some(setup_repo) =
        connect_or_skip::<PgTrio>("postgres_delete_unless_last_three_way_race", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&setup_repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS pg_trios")
        .exec(&mut conn)
        .await;
    drop(conn);
    setup_repo
        .sync_schema()
        .await
        .expect("sync_schema on Postgres");

    let mut zeroed = 0;
    let mut not_one = 0;
    for round in 0..PG_N_WAY_ROUNDS {
        let survivors = pg_race_round_n_way!(PgTrio, &url, 4_000_000 + round, 3);
        if survivors == 0 {
            zeroed += 1;
        }
        if survivors != 1 {
            not_one += 1;
        }
    }
    assert_eq!(
        zeroed, 0,
        "a 3-way race must never strip a 3-row sibling group to zero survivors on \
         PostgreSQL ({zeroed}/{PG_N_WAY_ROUNDS} rounds did)"
    );
    assert_eq!(
        not_one, 0,
        "a 3-way race over a 3-row group must deterministically converge on exactly one \
         survivor on PostgreSQL — got a count other than 1 in {not_one}/{PG_N_WAY_ROUNDS} \
         rounds"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn postgres_delete_unless_last_five_way_race() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_delete_unless_last_five_way_race: TEST_DATABASE_URL is not \
             set (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };
    let Some(setup_repo) =
        connect_or_skip::<PgQuintet>("postgres_delete_unless_last_five_way_race", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&setup_repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS pg_quintets")
        .exec(&mut conn)
        .await;
    drop(conn);
    setup_repo
        .sync_schema()
        .await
        .expect("sync_schema on Postgres");

    let mut zeroed = 0;
    let mut not_one = 0;
    for round in 0..PG_N_WAY_ROUNDS {
        let survivors = pg_race_round_n_way!(PgQuintet, &url, 5_000_000 + round, 5);
        if survivors == 0 {
            zeroed += 1;
        }
        if survivors != 1 {
            not_one += 1;
        }
    }
    assert_eq!(
        zeroed, 0,
        "a 5-way race must never strip a 5-row sibling group to zero survivors on \
         PostgreSQL ({zeroed}/{PG_N_WAY_ROUNDS} rounds did)"
    );
    assert_eq!(
        not_one, 0,
        "a 5-way race over a 5-row group must deterministically converge on exactly one \
         survivor on PostgreSQL — got a count other than 1 in {not_one}/{PG_N_WAY_ROUNDS} \
         rounds"
    );
}

// --- Query::delete_unless_last: the insert-race widening bug, on real Postgres ---
//
// A different race than the sibling-removal one above — not two concurrent
// *removals*, but one removal racing a concurrent *INSERT* that lands
// between step 2 (the unlocked read that identifies the target row and its
// primary key) and step 4 (the `DELETE`). `SELECT … FOR UPDATE` in step 3
// only locks rows that already exist at the moment it runs, and READ
// COMMITTED takes no gap/predicate lock — so a row a concurrent `INSERT`
// commits *after* step 3 is neither locked by it nor counted by it. If that
// new row also happens to satisfy the caller's *original* filters (not just
// the sibling-scoping field), re-running those filters verbatim in step 4 —
// rather than binding to the specific row step 2 identified — sweeps the new
// row into the same `DELETE`, silently widening a single-row removal into a
// two-row one and stripping the group to zero survivors. See
// `onrush_orm::aggregate::execute_delete_unless_last`'s doc for the fix: step
// 4 binds its `DELETE` to the primary key `render_select_target` read off
// the target row in step 2, ANDed with (not replaced by) the caller's
// filters — a primary-key equality cannot be widened by a row that didn't
// exist when it was read.
//
// Uses its own table (`pg_factors`) so it can't collide with the sibling-race
// test above when both run concurrently in the same test binary.

#[derive(Clone, toasty::Model, Resource)]
struct PgFactor {
    #[key]
    #[auto]
    id: Uuid,
    user_id: i64,
    #[rush(required)]
    label: String,
}

async fn pg_seed_factor(repo: &Repo, user_id: i64, label: &str) -> Uuid {
    let row: PgFactor = repo
        .create_with(
            Changeset::new()
                .put(PgFactor::USER_ID, user_id)
                .put(PgFactor::LABEL, label),
        )
        .await
        .unwrap();
    row.id
}

const PG_INSERT_RACE_ROUNDS: i64 = 60;

/// One round: a fresh, exactly-one-row group (`label = "target"`), one task
/// removing it by `(user_id, label)` — deliberately **not** by id, matching
/// the motivating shape (a caller narrowing by a scoping value it believes
/// is unique, not by primary key) — racing a second task that inserts a
/// second row sharing the *same* `user_id` **and** the same `label`.
/// Synchronized by a barrier so both operations start together; which one's
/// statements interleave where is left to real network/scheduler timing,
/// exactly like the sibling-race harness above. Returns the final row count
/// for this `user_id`:
///
/// - `0` — **the bug**: the insert landed in the window between step 2 and
///   step 4, step 3 legitimately saw two siblings and passed the guard, and
///   step 4's `DELETE` matched both the target row and the freshly inserted
///   one (both carry `label = "target"`) — the group was stripped to zero.
/// - `1` — the fix working under the exact same race window: the guard
///   still passes (two siblings existed when step 3 locked), but step 4
///   removes only the row step 2 identified, leaving the newly inserted row
///   standing.
/// - `2` — no meaningful overlap this round (the insert landed too early —
///   step 2 saw two rows and refused loudly — or too late — step 3 saw only
///   one sibling and refused). Not a signal either way.
async fn pg_insert_race_round(url: &str, user_id: i64) -> u64 {
    let repo = Repo::builder()
        .register::<PgFactor>()
        .connect(url)
        .await
        .unwrap();
    let _target = pg_seed_factor(&repo, user_id, "target").await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

    let remover = {
        let repo = Repo::builder()
            .register::<PgFactor>()
            .connect(url)
            .await
            .unwrap();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            // Deliberately filtered by (user_id, label), not id — the point
            // is that a concurrent insert sharing both can widen this.
            repo.query::<PgFactor>()
                .filter(PgFactor::USER_ID.eq(user_id))
                .filter(PgFactor::LABEL.eq("target"))
                .delete_unless_last(SiblingGuard::Require, "user_id")
                .await
        })
    };
    let inserter = {
        let repo = Repo::builder()
            .register::<PgFactor>()
            .connect(url)
            .await
            .unwrap();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            pg_seed_factor(&repo, user_id, "target").await
        })
    };

    // A refused/errored removal (the insert landed before step 2, so step 2
    // saw two rows matching `filters` and refused loudly) is a legitimate,
    // non-buggy outcome for this probe — only the final row count matters.
    let _ = remover.await.unwrap();
    let _ = inserter.await.unwrap();

    repo.query::<PgFactor>()
        .filter(PgFactor::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_delete_unless_last_insert_race() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_delete_unless_last_insert_race: TEST_DATABASE_URL is not \
             set (export a postgres:// URL and build with --features postgres to run it)"
        );
        return;
    };

    let Some(setup_repo) =
        connect_or_skip::<PgFactor>("postgres_delete_unless_last_insert_race", &url).await
    else {
        return;
    };
    let mut conn = toasty_conn(&setup_repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS pg_factors")
        .exec(&mut conn)
        .await;
    drop(conn);
    setup_repo
        .sync_schema()
        .await
        .expect("sync_schema on Postgres");

    let mut zeroed = 0;
    for round in 0..PG_INSERT_RACE_ROUNDS {
        let survivors = pg_insert_race_round(&url, round).await;
        if survivors == 0 {
            zeroed += 1;
        }
    }
    eprintln!(
        "postgres_delete_unless_last_insert_race: {zeroed}/{PG_INSERT_RACE_ROUNDS} rounds \
         had a concurrent insert silently widen the DELETE and strip the group to zero"
    );
    assert_eq!(
        zeroed, 0,
        "a concurrent INSERT landing between delete_unless_last's target read and its \
         DELETE must never widen the DELETE beyond the row it identified \
         ({zeroed}/{PG_INSERT_RACE_ROUNDS} rounds did)"
    );
}

// Slice 2 of the change notices on an `i64` key: a bulk write's `RETURNING` reads integer ids and the integer parent key,
// and a destroy reads the parent before it writes.
#[derive(Clone, toasty::Model, Resource)]
pub struct NtPost {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: onrush_orm::HasMany<NtComment>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct NtComment {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    body: String,
    #[rush(parent)]
    #[index]
    nt_post_id: i64,
    #[belongs_to(key = nt_post_id, references = id)]
    nt_post: onrush_orm::BelongsTo<NtPost>,
}

#[tokio::test]
async fn postgres_change_notices_i64_bulk_ids_and_parents() {
    use onrush_orm::{AnyId, ChangeKind, Changeset};
    use onrush_test::ChangeLog;
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_change_notices_i64: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<NtPost>("postgres_change_notices_i64", &url).await else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in ["nt_comments", "nt_posts"] {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = Repo::builder()
        .register::<NtPost>()
        .register::<NtComment>()
        .connect(&url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema");
    let post = repo
        .create::<NtPost>(&params(&[("title", "p")]))
        .await
        .unwrap();
    let mut ids = Vec::new();
    for i in 0..3 {
        let c = repo
            .transaction(async |tx| {
                tx.create_with::<NtComment>(
                    Changeset::new()
                        .put(NtComment::BODY, format!("c{i}"))
                        .put(NtComment::NT_POST_ID, post.id),
                )
                .await
            })
            .await
            .unwrap();
        ids.push(AnyId::Int(c.id));
    }
    let log = ChangeLog::attach_repo(&repo);

    let n = repo
        .query::<NtComment>()
        .update_all(Changeset::new().put(NtComment::BODY, "edited"))
        .await
        .unwrap();
    assert_eq!(n, 3);
    let mut notices = log.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    let updated = notices.remove(0);
    assert_eq!(updated.kind, ChangeKind::Updated);
    assert_eq!(updated.parent, Some(AnyId::Int(post.id)));
    let mut got = updated.ids.clone();
    got.sort_by_key(|id| id.to_string());
    ids.sort_by_key(|id| id.to_string());
    assert_eq!(got, ids);
    log.clear();

    let first = repo.query::<NtComment>().first().await.unwrap().unwrap();
    assert!(repo.destroy::<NtComment>(first.id).await.unwrap());
    let destroyed = log.notices().remove(0);
    assert_eq!(destroyed.kind, ChangeKind::Destroyed);
    assert_eq!(destroyed.parent, Some(AnyId::Int(post.id)));
    log.clear();

    assert_eq!(repo.query::<NtComment>().purge_all().await.unwrap(), 2);
    let purged = log.notices().remove(0);
    assert_eq!(purged.kind, ChangeKind::Purged);
    assert_eq!(purged.ids.len(), 2);
    assert_eq!(purged.parent, Some(AnyId::Int(post.id)));
}

/// ADR 0009: role rules in `#[policy]` (claims source, every verb, `run_many`, the loud
/// unresolved actor) on real PostgreSQL.
#[tokio::test]
async fn postgres_roles() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_roles: TEST_DATABASE_URL is not set");
        return;
    };
    let Some(probe) = connect_or_skip::<role_cases::RlStaff>("postgres_roles", &url).await else {
        return;
    };
    let mut conn = toasty_conn(&probe).await;
    for t in role_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(probe);
    let repo = role_cases::builder().connect(&url).await.expect("connect");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    role_cases::exercise(&repo).await;
    // The two cases with a repo of their own run on a fresh schema.
    let mut conn = toasty_conn(&repo).await;
    for t in role_cases::TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    drop(repo);
    role_cases::case_claims_with(&url).await;
    role_cases::case_without_a_source(&url).await;
}

/// `#[rush(sequence)]` on PostgreSQL: the numbers of each scope, and 32 creates racing in one
/// scope (the counter row lock must hand each one its own number).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_sequences_are_gap_free_and_race_safe() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!(
            "skipping postgres_sequences_are_gap_free_and_race_safe: TEST_DATABASE_URL is not set"
        );
        return;
    };
    let repo = match Repo::builder()
        .register::<sequence_cases::SeqOrder>()
        .register::<sequence_cases::SeqTicket>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains(POSTGRES_FEATURE_NOT_COMPILED_IN) => {
            eprintln!(
                "skipping postgres_sequences_are_gap_free_and_race_safe: no postgres feature"
            );
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let mut conn = toasty_conn(&repo).await;
    for table in ["seq_orders", "seq_tickets", "rush_sequences"] {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    sequence_cases::exercise(&repo).await;
    sequence_cases::race(&repo, 32).await;
}

/// The windows of a streamed export on PostgreSQL, where `NULL` sorts last in an ascending
/// order (first on SQLite): no row repeats or goes missing under a concurrent writer.
#[tokio::test]
async fn postgres_export_windows_page_by_key() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_export_windows_page_by_key: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = match Repo::builder()
        .register::<export_cases::ExRow>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains(POSTGRES_FEATURE_NOT_COMPILED_IN) => {
            eprintln!("skipping postgres_export_windows_page_by_key: no postgres feature");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let mut conn = toasty_conn(&repo).await;
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS export_rows")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.expect("sync_schema on Postgres");
    export_cases::exercise(&repo).await;
}

/// R9-1 on PostgreSQL: the checksum, the `modified` flag, `rehash` and the in-place ledger
/// upgrade.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_migration_checksums() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_migration_checksums: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<migration_default_cases::v1::MdProduct>("postgres_checksums", &url)
        .await
        .is_none()
    {
        return;
    }
    for (tag, case) in [("edit", 0), ("mark", 1), ("upgrade", 2)] {
        let db = onrush_test::TestDatabase::create(&url).await;
        let dir = onrush_test::unique_temp_dir(&format!("pg-checksum-{tag}"));
        match case {
            0 => checksum_cases::edited_applied_file(db.url(), &dir).await,
            1 => checksum_cases::mark_applied_records_checksum(db.url(), &dir).await,
            _ => checksum_cases::upgrades_a_036_ledger(db.url(), &dir).await,
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// PostgreSQL has no write gate: a held `write_permit` holds nothing, so an autocommit
/// write, a bulk write and a transaction all run at once (a SQLite file would make each of
/// them wait, see `write_gate.rs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_has_no_write_gate() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_has_no_write_gate: TEST_DATABASE_URL is not set");
        return;
    };
    if connect_or_skip::<PgArticle>("postgres_has_no_write_gate", &url)
        .await
        .is_none()
    {
        return;
    }
    let db = onrush_test::TestDatabase::create(&url).await;
    let repo = Repo::builder()
        .register::<PgArticle>()
        .write_wait(std::time::Duration::from_millis(150))
        .connect(db.url())
        .await
        .expect("connects to Postgres");
    repo.sync_schema().await.expect("sync_schema on Postgres");
    let permit = repo.write_permit().await.unwrap();
    let a = repo
        .create::<PgArticle>(&params(&[("slug", "gate"), ("title", "A")]))
        .await
        .expect("a create runs while a permit is held");
    repo.update::<PgArticle>(a.id, &params(&[("title", "B")]))
        .await
        .expect("an update runs while a permit is held");
    repo.transaction(async |tx| tx.count::<PgArticle>().await)
        .await
        .expect("a transaction runs while a permit is held");
    let gone = repo
        .query::<PgArticle>()
        .destroy_all()
        .await
        .expect("a bulk write runs while a permit is held");
    assert_eq!(gone, 1);
    drop(permit);
}
