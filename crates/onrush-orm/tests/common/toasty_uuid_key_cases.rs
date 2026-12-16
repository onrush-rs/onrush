//! K3 guard cases: the shape every uuid-keyed onrush resource sits on, in PLAIN Toasty
//! (nothing here goes through an onrush API; `toasty` is onrush-orm's re-export).
//!
//! Shared by `toasty_auto_uuid_key.rs` (SQLite) and the PostgreSQL lane (`postgres.rs`),
//! so both backends run exactly the same assertions. On SQLite a `Uuid` is a *bridged*
//! type (stored as a BLOB, wrapped in `Expr::cast`): the last bridged key type (0.9's
//! `I32`) panicked in the engine's `cast_expr` and in toasty-sql's serializer, so every
//! query shape onrush emits over a uuid key or foreign key is pinned here.

#![allow(dead_code)]

use onrush_orm::toasty;
use onrush_orm::uuid::Uuid;

pub mod models {
    use super::{Uuid, toasty};

    #[derive(Debug, toasty::Model)]
    pub struct UkPost {
        #[key]
        #[auto]
        pub id: Uuid,
        pub title: String,
        #[unique]
        pub slug: Uuid,
        #[has_many(pair = post)]
        pub comments: toasty::Deferred<Vec<UkComment>>,
        #[has_many(pair = post)]
        pub notes: toasty::Deferred<Vec<UkNote>>,
        #[has_one(pair = post)]
        pub profile: toasty::Deferred<Option<UkProfile>>,
    }

    #[derive(Debug, toasty::Model)]
    pub struct UkComment {
        #[key]
        #[auto]
        pub id: Uuid,
        pub body: String,
        #[index]
        pub post_id: Uuid,
        #[belongs_to(key = post_id, references = id)]
        pub post: toasty::Deferred<UkPost>,
    }

    /// A nullable Uuid FK.
    #[derive(Debug, toasty::Model)]
    pub struct UkNote {
        #[key]
        #[auto]
        pub id: Uuid,
        pub body: String,
        #[index]
        pub post_id: Option<Uuid>,
        #[belongs_to(key = post_id, references = id)]
        pub post: toasty::Deferred<Option<UkPost>>,
    }

    #[derive(Debug, toasty::Model)]
    pub struct UkProfile {
        #[key]
        #[auto]
        pub id: Uuid,
        pub bio: String,
        #[unique]
        pub post_id: Uuid,
        #[belongs_to(key = post_id, references = id)]
        pub post: toasty::Deferred<UkPost>,
    }

    /// `#[auto(uuid(v4))]` is allowed (generators never emit it).
    #[derive(Debug, toasty::Model)]
    pub struct UkV4 {
        #[key]
        #[auto(uuid(v4))]
        pub id: Uuid,
        pub label: String,
    }

    /// A Uuid PK stored as text (`#[column(type = text)]`).
    #[derive(Debug, toasty::Model)]
    pub struct UkTextPost {
        #[key]
        #[column(type = text)]
        pub id: Uuid,
        pub title: String,
        #[has_many(pair = text_post)]
        pub twins: toasty::Deferred<Vec<UkTextTwin>>,
    }

    /// A second text-keyed parent, referenced only by the mismatched child.
    #[derive(Debug, toasty::Model)]
    pub struct UkMixPost {
        #[key]
        #[column(type = text)]
        pub id: Uuid,
        #[has_many(pair = mix_post)]
        pub kids: toasty::Deferred<Vec<UkTextKid>>,
    }

    /// Mismatch: a default-storage (BLOB / native uuid) FK to the text PK.
    #[derive(Debug, toasty::Model)]
    pub struct UkTextKid {
        #[key]
        #[auto]
        pub id: Uuid,
        #[index]
        pub mix_post_id: Uuid,
        #[belongs_to(key = mix_post_id, references = id)]
        pub mix_post: toasty::Deferred<UkMixPost>,
    }

    /// Match: the FK is declared text as well.
    #[derive(Debug, toasty::Model)]
    pub struct UkTextTwin {
        #[key]
        #[auto]
        pub id: Uuid,
        #[index]
        #[column(type = text)]
        pub text_post_id: Uuid,
        #[belongs_to(key = text_post_id, references = id)]
        pub text_post: toasty::Deferred<UkTextPost>,
    }
}

use models::*;

const TABLES: [&str; 9] = [
    "uk_profiles",
    "uk_notes",
    "uk_comments",
    "uk_posts",
    "uk_v4s",
    "uk_text_kids",
    "uk_text_twins",
    "uk_text_posts",
    "uk_mix_posts",
];

/// A fresh database with the main models (reset first when `reset`, for a shared server).
pub async fn connect(url: &str, reset: bool) -> toasty::db::Connection {
    let mut models = toasty::schema::ModelSet::default();
    <UkPost as toasty::schema::Model>::register(&mut models);
    <UkComment as toasty::schema::Model>::register(&mut models);
    <UkNote as toasty::schema::Model>::register(&mut models);
    <UkProfile as toasty::schema::Model>::register(&mut models);
    <UkV4 as toasty::schema::Model>::register(&mut models);
    connect_models(url, reset, models).await
}

async fn connect_models(
    url: &str,
    reset: bool,
    models: toasty::schema::ModelSet,
) -> toasty::db::Connection {
    let mut builder = toasty::Db::builder();
    builder.models(models);
    let db = builder.connect(url).await.unwrap();
    if reset {
        drop_tables(&db).await;
    }
    db.push_schema().await.unwrap();
    db.connection().await.unwrap()
}

async fn drop_tables(db: &toasty::Db) {
    let mut conn = db.connection().await.unwrap();
    for t in TABLES {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
}

/// v7 ids (version nibble 7) sorting in insert order; `filter_by_id`; a `#[unique]`
/// Uuid; update and delete.
pub async fn ids_unique_update_delete(url: &str, reset: bool) {
    let mut conn = connect(url, reset).await;
    let mut posts = Vec::new();
    for i in 0..5 {
        posts.push(
            UkPost::create()
                .title(format!("p{i}"))
                .slug(Uuid::from_u128(0x1000 + i))
                .exec(&mut conn)
                .await
                .unwrap(),
        );
        // v7 is millisecond-ordered; keep inserts in distinct milliseconds.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    for p in &posts {
        assert_eq!(p.id.get_version_num(), 7, "toasty mints v7 for #[auto]");
    }
    let mut sorted: Vec<Uuid> = posts.iter().map(|p| p.id).collect();
    let inserted = sorted.clone();
    sorted.sort();
    assert_eq!(sorted, inserted, "v7 ids sort in insert order");

    let found = UkPost::filter_by_id(posts[2].id)
        .first()
        .exec(&mut conn)
        .await
        .unwrap()
        .expect("filter_by_id finds the row");
    assert_eq!(found.title, "p2");
    assert!(
        UkPost::filter_by_id(Uuid::from_u128(1))
            .first()
            .exec(&mut conn)
            .await
            .unwrap()
            .is_none()
    );

    let by_slug = UkPost::filter_by_slug(Uuid::from_u128(0x1003))
        .first()
        .exec(&mut conn)
        .await
        .unwrap()
        .expect("unique uuid lookup");
    assert_eq!(by_slug.id, posts[3].id);

    // Ordering and range on the key.
    let ordered = UkPost::all()
        .order_by(UkPost::fields().id().desc())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(ordered[0].id, posts[4].id);
    let after = UkPost::filter(UkPost::fields().id().gt(posts[2].id))
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(after.len(), 2);
    let listed = UkPost::filter(UkPost::fields().id().in_list([posts[0].id, posts[4].id]))
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);

    let mut p = UkPost::filter_by_id(posts[1].id)
        .get(&mut conn)
        .await
        .unwrap();
    p.update().title("renamed").exec(&mut conn).await.unwrap();
    let again = UkPost::filter_by_id(posts[1].id)
        .get(&mut conn)
        .await
        .unwrap();
    assert_eq!(again.title, "renamed");

    UkPost::filter_by_id(posts[0].id)
        .delete()
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(UkPost::all().exec(&mut conn).await.unwrap().len(), 4);

    // v4 on request.
    let v4 = UkV4::create().label("x").exec(&mut conn).await.unwrap();
    assert_eq!(v4.id.get_version_num(), 4);
}

/// has_many, belongs_to and has_one `.include` over a Uuid FK.
pub async fn includes(url: &str, reset: bool) {
    let mut conn = connect(url, reset).await;
    let post = UkPost::create()
        .title("p")
        .slug(Uuid::from_u128(1))
        .exec(&mut conn)
        .await
        .unwrap();
    UkComment::create()
        .body("c")
        .post_id(post.id)
        .exec(&mut conn)
        .await
        .unwrap();
    UkNote::create()
        .body("n")
        .post_id(post.id)
        .exec(&mut conn)
        .await
        .unwrap();
    UkProfile::create()
        .bio("b")
        .post_id(post.id)
        .exec(&mut conn)
        .await
        .unwrap();

    let posts = UkPost::all()
        .include(UkPost::fields().comments())
        .include(UkPost::fields().notes())
        .include(UkPost::fields().profile())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(posts[0].comments.get().len(), 1);
    assert_eq!(posts[0].notes.get().len(), 1);
    assert_eq!(posts[0].profile.get().as_ref().unwrap().bio, "b");

    let comments = UkComment::all()
        .include(UkComment::fields().post())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(comments[0].post.get().title, "p");
    let notes = UkNote::all()
        .include(UkNote::fields().post())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(notes[0].post.get().as_ref().unwrap().title, "p");
    let profiles = UkProfile::all()
        .include(UkProfile::fields().post())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(profiles[0].post.get().title, "p");
}

/// `.any(..)` and `.none(..)` over a non-nullable and a nullable Uuid FK, and
/// `is_none`/`is_some` (SQL `IS NULL` / `IS NOT NULL`) on the nullable FK column.
pub async fn relation_filters_and_null(url: &str, reset: bool) {
    let mut conn = connect(url, reset).await;
    let mut mk = async |n: u128| {
        UkPost::create()
            .title(format!("p{n}"))
            .slug(Uuid::from_u128(n))
            .exec(&mut conn)
            .await
            .unwrap()
    };
    let with_both = mk(1).await;
    let with_comment_only = mk(2).await;
    let bare = mk(3).await;

    for (p, body) in [(&with_both, "spam"), (&with_comment_only, "fine")] {
        UkComment::create()
            .body(body)
            .post_id(p.id)
            .exec(&mut conn)
            .await
            .unwrap();
    }
    UkNote::create()
        .body("spam")
        .post_id(with_both.id)
        .exec(&mut conn)
        .await
        .unwrap();
    // An orphan note with a NULL FK.
    UkNote::create()
        .body("orphan")
        .exec(&mut conn)
        .await
        .unwrap();

    let titles = |ps: Vec<UkPost>| {
        let mut t: Vec<String> = ps.into_iter().map(|p| p.title).collect();
        t.sort();
        t
    };

    // Non-nullable FK.
    let any = UkPost::filter(
        UkPost::fields()
            .comments()
            .any(UkComment::fields().body().eq("spam")),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    assert_eq!(titles(any), ["p1"]);
    let none = UkPost::filter(
        UkPost::fields()
            .comments()
            .any(UkComment::fields().body().eq("spam"))
            .not(),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    assert_eq!(titles(none), ["p2", "p3"]);
    let has_any_comment = UkPost::filter(
        UkPost::fields()
            .comments()
            .any(UkComment::fields().body().ne("never-matches")),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    assert_eq!(titles(has_any_comment), ["p1", "p2"]);

    // Nullable FK.
    let any = UkPost::filter(
        UkPost::fields()
            .notes()
            .any(UkNote::fields().body().eq("spam")),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    assert_eq!(titles(any), ["p1"]);
    let none = UkPost::filter(
        UkPost::fields()
            .notes()
            .any(UkNote::fields().body().eq("spam"))
            .not(),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    assert_eq!(titles(none), ["p2", "p3"]);
    // `none` over a nullable FK. toasty 0.8 lowered it to a plain `NOT IN` that the orphan (FK
    // NULL, body matches) poisoned, so onrush guards the subquery with `fk IS NOT NULL`;
    // toasty 0.11 changed those semantics (0.12 keeps them) on both backends and no longer needs the guard.
    // Pin both shapes (the guard is kept: it is right under either semantics).
    let childless = UkPost::filter(
        UkPost::fields()
            .notes()
            .any(
                UkNote::fields()
                    .body()
                    .ne("never-matches")
                    .and(UkNote::fields().post_id().is_some()),
            )
            .not(),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    assert_eq!(titles(childless), ["p2", "p3"]);
    let poisoned = UkPost::filter(
        UkPost::fields()
            .notes()
            .any(UkNote::fields().body().ne("never-matches"))
            .not(),
    )
    .exec(&mut conn)
    .await
    .unwrap();
    // 0.8 pinned `poisoned.is_empty()` here ("the unguarded form matches nothing").
    assert_eq!(
        titles(poisoned),
        ["p2", "p3"],
        "toasty 0.11/0.12 NOT IN / NULL semantics: the unguarded form matches too"
    );

    // IS NULL / IS NOT NULL on the nullable FK column.
    let orphans = UkNote::filter(UkNote::fields().post_id().is_none())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].body, "orphan");
    let owned = UkNote::filter(UkNote::fields().post_id().is_some())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0].post_id, Some(with_both.id));
    let eq = UkNote::filter(UkNote::fields().post_id().eq(with_both.id))
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(eq.len(), 1);
    let _ = bare;
}

/// A text-stored Uuid PK referenced by a default-storage Uuid FK is a misdeclared schema:
/// Toasty panics on it (PostgreSQL) or silently matches nothing (SQLite). onrush refuses it
/// when the repo connects, via `check_fk_storage`, naming both columns and the fix.
pub async fn text_pk_vs_blob_fk_is_refused(url: &str) {
    let mut models = toasty::schema::ModelSet::default();
    <UkMixPost as toasty::schema::Model>::register(&mut models);
    <UkTextKid as toasty::schema::Model>::register(&mut models);
    let mut builder = toasty::Db::builder();
    builder.models(models);
    let db = builder.connect(url).await.unwrap();
    let err = onrush_orm::check_fk_storage(&db).expect_err("mismatched storage must be refused");
    let msg = err.to_string();
    assert!(msg.contains("uk_text_kids.mix_post_id"), "{msg}");
    assert!(msg.contains("uk_mix_posts.id"), "{msg}");
    assert!(msg.contains("#[column(type = ...)]"), "{msg}");
}

/// CANARY for `check_fk_storage` (plain Toasty, no onrush check): a default-storage Uuid FK
/// to a text-stored Uuid PK. Toasty 0.8 panicked on PostgreSQL and matched nothing on
/// SQLite; this asserts the include and the FK `eq` both find the row. `#[ignore]`d in the
/// callers: when it passes after a toasty bump, `check_fk_storage` is purely defensive.
pub async fn canary_text_pk_vs_blob_fk_resolves(url: &str, reset: bool) {
    let mut models = toasty::schema::ModelSet::default();
    <UkMixPost as toasty::schema::Model>::register(&mut models);
    <UkTextKid as toasty::schema::Model>::register(&mut models);
    let mut conn = connect_models(url, reset, models).await;
    let post = UkMixPost::create()
        .id(Uuid::from_u128(9))
        .exec(&mut conn)
        .await
        .unwrap();
    UkTextKid::create()
        .mix_post_id(post.id)
        .exec(&mut conn)
        .await
        .unwrap();
    let eq = UkTextKid::filter(UkTextKid::fields().mix_post_id().eq(post.id))
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(eq.len(), 1, "FK eq finds the kid");
    let posts = UkMixPost::all()
        .include(UkMixPost::fields().kids())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        posts[0].kids.get().len(),
        1,
        "the include joins text to blob"
    );
}

/// CANARY for `check_pg_uuid_storage` (plain Toasty): a typed filter over a `#[column(type =
/// text)]` uuid. Toasty 0.8 panicked on PostgreSQL (`count()` hit `todo!`) and returned 0 on
/// SQLite. `#[ignore]`d in the callers; passing after a bump makes the check defensive.
pub async fn canary_typed_filter_over_text_uuid(url: &str, reset: bool) {
    let mut models = toasty::schema::ModelSet::default();
    <UkTextPost as toasty::schema::Model>::register(&mut models);
    <UkTextTwin as toasty::schema::Model>::register(&mut models);
    let mut conn = connect_models(url, reset, models).await;
    let id = Uuid::from_u128(11);
    UkTextPost::create()
        .id(id)
        .title("t")
        .exec(&mut conn)
        .await
        .unwrap();
    let n = UkTextPost::filter(UkTextPost::fields().id().eq(id))
        .count()
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

/// The fix the error suggests works: the same `#[column(type = text)]` on both sides passes
/// the check and the include resolves.
pub async fn text_pk_and_text_fk_work(url: &str, reset: bool) {
    let mut models = toasty::schema::ModelSet::default();
    <UkTextPost as toasty::schema::Model>::register(&mut models);
    <UkTextTwin as toasty::schema::Model>::register(&mut models);
    let mut builder = toasty::Db::builder();
    builder.models(models);
    let db = builder.connect(url).await.unwrap();
    onrush_orm::check_fk_storage(&db).expect("matching text storage passes");
    if reset {
        drop_tables(&db).await;
    }
    db.push_schema().await.unwrap();
    let mut conn = db.connection().await.unwrap();
    let post = UkTextPost::create()
        .id(Uuid::from_u128(7))
        .title("t")
        .exec(&mut conn)
        .await
        .unwrap();
    UkTextTwin::create()
        .text_post_id(post.id)
        .exec(&mut conn)
        .await
        .unwrap();
    let posts = UkTextPost::all()
        .include(UkTextPost::fields().twins())
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(posts[0].twins.get().len(), 1);
}
