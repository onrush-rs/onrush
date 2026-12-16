//! K4: the boot schema check compares column TYPES (not just names). A table created for
//! an `i64` model passes a names-only check under a `Uuid` model and then panics inside
//! the SQLite driver on the first read. Shared by the SQLite test (`schema_type_check.rs`)
//! and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::{Repo, toasty};

/// An `i64`-keyed model on the table `ty_posts`.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ty_posts"]
pub struct TyIntPost {
    #[key]
    #[auto]
    pub id: i64,
    #[rush(required)]
    pub title: String,
}

/// The same table, `Uuid`-keyed (the dev flow: switch `id: i64` to `Uuid`).
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ty_posts"]
pub struct TyUuidPost {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub title: String,
    #[has_many(pair = post)]
    pub comments: toasty::Deferred<Vec<TyUuidComment>>,
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ty_comments"]
pub struct TyUuidComment {
    #[key]
    #[auto]
    pub id: onrush_orm::uuid::Uuid,
    #[index]
    pub post_id: onrush_orm::uuid::Uuid,
    #[belongs_to(key = post_id, references = id)]
    pub post: toasty::Deferred<TyUuidPost>,
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ty_comments"]
pub struct TyIntComment {
    #[key]
    #[auto]
    pub id: i64,
    #[index]
    pub post_id: i64,
}

/// The same table once more, `Uuid`-keyed but stored as text.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ty_posts"]
pub struct TyTextUuidPost {
    #[key]
    #[auto]
    #[column(type = text)]
    pub id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    pub title: String,
}

pub const TABLES: [&str; 2] = ["ty_comments", "ty_posts"];

pub async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.expect("connection");
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Dialect spellings of the three column types the cases need.
pub struct Dialect {
    pub int_pk: &'static str,
    pub uuid: &'static str,
    pub bigint: &'static str,
    pub cascade: &'static str,
    /// A byte column distinct from the dialect's uuid column (`bytea` next to `uuid`);
    /// `None` where they are the same type (SQLite `BLOB`).
    pub bytes: Option<&'static str>,
    /// Whether a `#[column(type = text)]` uuid may connect (SQLite yes, PostgreSQL no).
    pub text_uuid_ok: bool,
}

pub const SQLITE: Dialect = Dialect {
    int_pk: "INTEGER PRIMARY KEY",
    uuid: "BLOB",
    bigint: "INTEGER",
    cascade: "",
    bytes: None,
    text_uuid_ok: true,
};
pub const POSTGRES: Dialect = Dialect {
    int_pk: "BIGINT PRIMARY KEY",
    uuid: "UUID",
    bigint: "BIGINT",
    cascade: " CASCADE",
    bytes: Some("BYTEA"),
    text_uuid_ok: false,
};

async fn reset(repo: &Repo, d: &Dialect) {
    for t in TABLES {
        run(repo, &format!("DROP TABLE IF EXISTS {t}{}", d.cascade)).await;
    }
}

/// `url` names a database the cases may create and drop `ty_posts`/`ty_comments` in.
pub async fn cases(url: &str, d: &Dialect) {
    // Repos are built per case: the models registered decide what the check expects.
    let uuid_repo = || async {
        Repo::builder()
            .register::<TyUuidPost>()
            .register::<TyUuidComment>()
            .connect(url)
            .await
            .expect("connect")
    };
    // `util` runs raw SQL; `int_repo`/`int_comment_repo` connect the i64 models.
    let util = uuid_repo().await;
    let int_repo = Some(
        Repo::builder()
            .register::<TyIntPost>()
            .connect(url)
            .await
            .expect("connect"),
    );
    let int_comment_repo = Some(
        Repo::builder()
            .register::<TyIntComment>()
            .connect(url)
            .await
            .expect("connect"),
    );
    // The i64 `ty_posts` table: created by the i64 model where it connects, else by hand.
    let make_int_posts = || async {
        match &int_repo {
            Some(r) => r.sync_schema().await.expect("creates the i64 table"),
            None => {
                run(
                    &util,
                    &format!(
                        "CREATE TABLE ty_posts (id {} NOT NULL, title TEXT NOT NULL)",
                        d.int_pk
                    ),
                )
                .await
            }
        }
    };

    // 1. A table created for the i64 model, then the model becomes Uuid: a named Err,
    //    not a panic on the first request.
    reset(&util, d).await;
    make_int_posts().await;
    if let Some(int_repo) = &int_repo {
        int_repo.check_schema().await.expect("no drift for i64");
    }
    let repo = uuid_repo().await;
    let err = repo.sync_schema().await.unwrap_err().to_string();
    assert!(err.contains("ty_posts.id"), "names the column: {err}");
    assert!(
        err.contains("Uuid") || err.contains("uuid"),
        "names the cause: {err}"
    );
    assert!(err.contains("Recreate the table"), "names the fix: {err}");
    assert!(repo.check_schema().await.is_err());

    // 2. The parent is a real uuid table, but the child's FK column is still an integer
    //    (an i64 FK whose parent key became Uuid).
    reset(&util, d).await;
    run(
        &util,
        &format!(
            "CREATE TABLE ty_posts (id {} NOT NULL PRIMARY KEY, title TEXT NOT NULL)",
            d.uuid
        ),
    )
    .await;
    run(
        &util,
        &format!(
            "CREATE TABLE ty_comments (id {} NOT NULL PRIMARY KEY, post_id {} NOT NULL)",
            d.uuid, d.bigint
        ),
    )
    .await;
    run(
        &util,
        "CREATE INDEX ty_comments_post_id ON ty_comments (post_id)",
    )
    .await;
    let repo = uuid_repo().await;
    let err = repo.sync_schema().await.unwrap_err().to_string();
    assert!(
        err.contains("ty_comments.post_id"),
        "names the FK column: {err}"
    );

    // 3. The reverse: the table is uuid-keyed but the model is i64 again.
    if let Some(int_comment_repo) = &int_comment_repo {
        let err = int_comment_repo
            .sync_schema()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ty_comments"), "names the table: {err}");
    }

    // 4. A freshly created uuid-keyed pair reports no drift.
    reset(&util, d).await;
    let repo = uuid_repo().await;
    repo.sync_schema().await.expect("creates the uuid tables");
    repo.check_schema()
        .await
        .expect("no drift on a fresh uuid table");
    repo.sync_schema().await.expect("idempotent on every boot");

    // 5. And a matching i64 pair stays clean (the integer width is not compared).
    reset(&util, d).await;
    run(
        &util,
        &format!(
            "CREATE TABLE ty_comments (id {}, post_id {} NOT NULL)",
            d.int_pk, d.bigint
        ),
    )
    .await;
    run(
        &util,
        "CREATE INDEX ty_comments_post_id ON ty_comments (post_id)",
    )
    .await;
    if let Some(int_comment_repo) = &int_comment_repo {
        int_comment_repo
            .check_schema()
            .await
            .expect("i64 over integers is fine");
    }
    // 6. A text-stored Uuid over a live integer key is the same drift (storage-independent).
    //    PostgreSQL refuses a text-stored uuid at connect instead.
    let text_connect = Repo::builder()
        .register::<TyTextUuidPost>()
        .connect(url)
        .await;
    if d.text_uuid_ok {
        let text_repo = text_connect.expect("connect");
        reset(&util, d).await;
        make_int_posts().await;
        let err = text_repo.sync_schema().await.unwrap_err().to_string();
        assert!(err.contains("ty_posts.id"), "names the column: {err}");
        reset(&util, d).await;
        text_repo
            .sync_schema()
            .await
            .expect("a fresh text-stored uuid table is clean");
        // 9. The reverse of 7: a text-stored model over a live uuid/BLOB column.
        reset(&util, d).await;
        run(
            &util,
            &format!(
                "CREATE TABLE ty_posts (id {} NOT NULL PRIMARY KEY, title TEXT NOT NULL)",
                d.uuid
            ),
        )
        .await;
        let err = text_repo.sync_schema().await.unwrap_err().to_string();
        assert!(err.contains("ty_posts.id"), "names the column: {err}");
    } else {
        let err = text_connect.err().expect("refused").to_string();
        assert!(err.contains("ty_posts.id"), "names the column: {err}");
    }

    // 7. A uuid model over a live TEXT key: a Blob/uuid column read as text matches
    //    nothing (SQLite) or panics the driver (PostgreSQL).
    reset(&util, d).await;
    run(
        &util,
        "CREATE TABLE ty_posts (id TEXT NOT NULL PRIMARY KEY, title TEXT NOT NULL)",
    )
    .await;
    let err = uuid_repo()
        .await
        .sync_schema()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("ty_posts.id"), "names the column: {err}");

    // 8. On PostgreSQL a native `uuid` model column over a live `bytea` is its own drift.
    if let Some(bytes) = d.bytes {
        reset(&util, d).await;
        run(
            &util,
            &format!(
                "CREATE TABLE ty_posts (id {bytes} NOT NULL PRIMARY KEY, title TEXT NOT NULL)"
            ),
        )
        .await;
        let err = uuid_repo()
            .await
            .sync_schema()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ty_posts.id"), "names the column: {err}");
    }
    reset(&util, d).await;
}
