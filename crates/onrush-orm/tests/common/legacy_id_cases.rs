//! U3: `migrate_ids::legacy_id` against a hand-made `onrush_id_map` (the migrator itself is a
//! separate slice), in the contract's shape: `onrush_id_map(table_name TEXT NOT NULL, old_id
//! INTEGER NOT NULL, new_id BLOB NOT NULL, PRIMARY KEY (table_name, old_id))` plus
//! `UNIQUE (new_id)`. Shared by the SQLite test (`legacy_ids.rs`) and the PostgreSQL lane
//! (`postgres.rs`), where `new_id` is a `uuid` or a `bytea` column.

#![allow(dead_code)]

use onrush_orm::migrate_ids::{legacy_id, stamp};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "lg_posts"]
pub struct LgPost {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "lg_comments"]
pub struct LgComment {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub body: String,
}

/// A model the cases never register: `legacy_id` must fail closed, not panic.
#[derive(Clone, toasty::Model, Resource)]
#[table = "lg_unregistered"]
pub struct LgUnregistered {
    #[key]
    #[auto]
    pub id: Uuid,
}

/// How the map's `new_id` column is declared and bound.
#[derive(Clone, Copy)]
pub struct MapDialect {
    pub new_id_ty: &'static str,
    pub bind: fn(Uuid) -> toasty::stmt::Value,
}

pub const SQLITE: MapDialect = MapDialect {
    new_id_ty: "BLOB",
    bind: |u| toasty::stmt::Value::Bytes(u.as_bytes().to_vec()),
};
pub const POSTGRES_UUID: MapDialect = MapDialect {
    new_id_ty: "UUID",
    bind: toasty::stmt::Value::Uuid,
};
pub const POSTGRES_BYTEA: MapDialect = MapDialect {
    new_id_ty: "BYTEA",
    bind: |u| toasty::stmt::Value::Bytes(u.as_bytes().to_vec()),
};

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.expect("connection");
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn insert(repo: &Repo, d: MapDialect, table: &str, old: i64, new: Uuid) {
    let (p1, p2, p3) = match repo.sql_backend() {
        Ok(onrush_orm::SqlBackend::Postgres) => ("$1", "$2::bigint", "$3"),
        _ => ("?1", "?2", "?3"),
    };
    let mut conn = repo.db().connection().await.expect("connection");
    toasty::sql::statement(format!(
        "INSERT INTO onrush_id_map (table_name, old_id, new_id) VALUES ({p1}, {p2}, {p3})"
    ))
    .bind(table.to_string())
    .bind(toasty::stmt::Value::I64(old))
    .bind((d.bind)(new))
    .exec(&mut conn)
    .await
    .expect("insert into the map");
}

/// `url` names a database the cases may create and drop `onrush_id_map` in.
pub async fn cases(url: &str, d: MapDialect) {
    let repo = Repo::builder()
        .register::<LgPost>()
        .register::<LgComment>()
        .connect(url)
        .await
        .expect("connect");
    let cascade = if matches!(repo.sql_backend(), Ok(onrush_orm::SqlBackend::Postgres)) {
        " CASCADE"
    } else {
        ""
    };
    let drop_map = || format!("DROP TABLE IF EXISTS onrush_id_map{cascade}");
    run(&repo, &drop_map()).await;

    let post_a = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f60);
    let post_b = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f61);
    let comment_a = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f62);

    // 1. A database that was never migrated has no map: `None`, not an error and not a panic.
    assert_eq!(legacy_id::<LgPost>(&repo, 7).await.unwrap(), None);

    run(
        &repo,
        &format!(
            "CREATE TABLE onrush_id_map (table_name TEXT NOT NULL, old_id {} NOT NULL, \
             new_id {} NOT NULL, PRIMARY KEY (table_name, old_id), UNIQUE (new_id))",
            if cascade.is_empty() {
                "INTEGER"
            } else {
                "BIGINT"
            },
            d.new_id_ty
        ),
    )
    .await;

    // 2. An empty map: still `None`. A model this repo never registered is an error.
    assert_eq!(legacy_id::<LgPost>(&repo, 7).await.unwrap(), None);
    let err = legacy_id::<LgUnregistered>(&repo, 7).await.unwrap_err();
    assert!(err.to_string().contains("not registered"), "{err}");

    insert(&repo, d, "lg_posts", 7, post_a).await;
    insert(&repo, d, "lg_posts", 3_000_000_000, post_b).await;
    insert(&repo, d, "lg_comments", 9, comment_a).await;

    // 3. An id that is not mapped, another table's id under the same number, and ids that
    //    could never be mapped.
    assert_eq!(legacy_id::<LgPost>(&repo, 8).await.unwrap(), None);
    assert_eq!(legacy_id::<LgPost>(&repo, 9).await.unwrap(), None);
    assert_eq!(legacy_id::<LgComment>(&repo, 7).await.unwrap(), None);
    assert_eq!(legacy_id::<LgPost>(&repo, 0).await.unwrap(), None);
    assert_eq!(legacy_id::<LgPost>(&repo, -7).await.unwrap(), None);
    assert_eq!(legacy_id::<LgPost>(&repo, i64::MAX).await.unwrap(), None);

    // 4. The mapped ids, per table, including one above u32.
    assert_eq!(legacy_id::<LgPost>(&repo, 7).await.unwrap(), Some(post_a));
    assert_eq!(
        legacy_id::<LgPost>(&repo, 3_000_000_000).await.unwrap(),
        Some(post_b)
    );
    assert_eq!(
        legacy_id::<LgComment>(&repo, 9).await.unwrap(),
        Some(comment_a)
    );

    // 5. Nothing is cached: a changed or removed row, and a swapped-out map, show at once.
    run(&repo, "DELETE FROM onrush_id_map WHERE old_id = 7").await;
    assert_eq!(legacy_id::<LgPost>(&repo, 7).await.unwrap(), None);
    let post_c = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f63);
    insert(&repo, d, "lg_posts", 7, post_c).await;
    assert_eq!(legacy_id::<LgPost>(&repo, 7).await.unwrap(), Some(post_c));
    run(&repo, &drop_map()).await;
    assert_eq!(legacy_id::<LgPost>(&repo, 7).await.unwrap(), None);
}

/// `migrate_ids::stamp` against a hand-made `onrush_id_migration(key TEXT PRIMARY KEY, value
/// TEXT NOT NULL)`.
pub async fn stamp_cases(url: &str) {
    let repo = Repo::builder()
        .register::<LgPost>()
        .connect(url)
        .await
        .expect("connect");
    let (p1, cascade) = match repo.sql_backend() {
        Ok(onrush_orm::SqlBackend::Postgres) => ("$1", " CASCADE"),
        _ => ("?1", ""),
    };
    let drop_stamp = || format!("DROP TABLE IF EXISTS onrush_id_migration{cascade}");
    run(&repo, &drop_stamp()).await;

    // A database that was never migrated: `None`, not an error and not a panic.
    assert_eq!(stamp(&repo, "migrated_at").await.unwrap(), None);

    run(
        &repo,
        "CREATE TABLE onrush_id_migration (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .await;
    // An empty table, then a key that is not there.
    assert_eq!(stamp(&repo, "migrated_at").await.unwrap(), None);

    for (k, v) in [("migrated_at", "1792756800"), ("tool_version", "1.2.3")] {
        let mut conn = repo.db().connection().await.expect("connection");
        toasty::sql::statement(format!(
            "INSERT INTO onrush_id_migration (key, value) VALUES ({p1}, {})",
            if p1 == "$1" { "$2" } else { "?2" }
        ))
        .bind(k.to_string())
        .bind(v.to_string())
        .exec(&mut conn)
        .await
        .expect("insert a stamp");
    }
    assert_eq!(stamp(&repo, "source_sha256").await.unwrap(), None);
    assert_eq!(stamp(&repo, "").await.unwrap(), None);
    assert_eq!(stamp(&repo, "MIGRATED_AT").await.unwrap(), None);
    assert_eq!(
        stamp(&repo, "migrated_at").await.unwrap().as_deref(),
        Some("1792756800")
    );
    assert_eq!(
        stamp(&repo, "tool_version").await.unwrap().as_deref(),
        Some("1.2.3")
    );

    // Nothing is cached.
    run(&repo, "DELETE FROM onrush_id_migration").await;
    assert_eq!(stamp(&repo, "migrated_at").await.unwrap(), None);
    run(&repo, &drop_stamp()).await;
    assert_eq!(stamp(&repo, "tool_version").await.unwrap(), None);
}
