//! The onrush paths that read or write an `#[auto]` i64 key on SQLite with its own SQL, not
//! Toasty's: the bulk cascade (its TEMPORARY table of root keys), the `RETURNING` ids of the
//! bulk writes and their change notices, a `#[rush(parent)]` key in the notices, a nullable FK
//! that the cascade detaches, `sql::id_value`, and the relation predicates. Every key is above
//! `i32::MAX`, so a 4-byte column or an `i32` decode anywhere on the path shows up as a wrong id.
//! Toasty 0.11 stored such a key in 4 bytes on SQLite (tokio-rs/toasty#1200).

use std::collections::BTreeMap;

use onrush_orm::{AnyId, ChangeKind, Changeset, Repo, toasty};
use onrush_test::ChangeLog;

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "isp_posts"]
pub struct IspPost {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: onrush_orm::HasMany<IspComment>,
    #[has_many]
    pins: onrush_orm::HasMany<IspPin>,
}

/// A required, parent-scoped child: the cascade deletes it.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "isp_comments"]
pub struct IspComment {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    body: String,
    #[rush(parent)]
    #[index]
    isp_post_id: i64,
    #[belongs_to(key = isp_post_id, references = id)]
    isp_post: onrush_orm::BelongsTo<IspPost>,
}

/// A nullable child: the cascade detaches it.
#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "isp_pins"]
pub struct IspPin {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    label: String,
    #[index]
    isp_post_id: Option<i64>,
    #[belongs_to(key = isp_post_id, references = id)]
    isp_post: onrush_orm::BelongsTo<Option<IspPost>>,
}

const BIG: i64 = 5_000_000_000;

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<IspPost>()
        .register::<IspComment>()
        .register::<IspPin>()
        .connect("sqlite::memory:")
        .await
        .expect("an auto i64 key connects on SQLite");
    repo.sync_schema().await.unwrap();
    // Start every sequence above `i32::MAX`: the next auto id follows the largest rowid.
    let mut conn = repo.db().connection().await.unwrap();
    for (table, cols) in [
        ("isp_posts", "(id, title) VALUES (?, 'seed')"),
        (
            "isp_comments",
            "(id, body, isp_post_id) VALUES (?, 'seed', ?)",
        ),
        (
            "isp_pins",
            "(id, label, isp_post_id) VALUES (?, 'seed', NULL)",
        ),
    ] {
        let mut q = toasty::sql::statement(format!("INSERT INTO {table} {cols}"))
            .bind(onrush_orm::sql::id_value(&repo, BIG));
        if table == "isp_comments" {
            q = q.bind(onrush_orm::sql::id_value(&repo, BIG));
        }
        q.exec(&mut conn).await.unwrap();
    }
    drop(conn);
    repo
}

#[tokio::test]
async fn bulk_writes_and_the_cascade_keep_wide_i64_ids_on_sqlite() {
    let repo = repo().await;
    let a = repo
        .create::<IspPost>(&params(&[("title", "a")]))
        .await
        .unwrap();
    let b = repo
        .create::<IspPost>(&params(&[("title", "b")]))
        .await
        .unwrap();
    assert!(a.id > BIG && b.id > a.id, "{} {}", a.id, b.id);

    let mut comments = Vec::new();
    for post in [a.id, a.id, b.id] {
        let c = repo
            .transaction(async |tx| {
                tx.create_with::<IspComment>(
                    Changeset::new()
                        .put(IspComment::BODY, "c")
                        .put(IspComment::ISP_POST_ID, post),
                )
                .await
            })
            .await
            .unwrap();
        assert!(c.id > BIG);
        comments.push(c);
    }
    let pin = repo
        .create_with::<IspPin>(
            Changeset::new()
                .put(IspPin::LABEL, "p")
                .put(IspPin::ISP_POST_ID, Some(a.id)),
        )
        .await
        .unwrap();
    assert!(pin.id > BIG);

    // `sql::id_value` binds a wide key in raw SQL.
    let mut conn = repo.db().connection().await.unwrap();
    let rows: Vec<i64> = toasty::sql::query("SELECT id FROM isp_comments WHERE isp_post_id = ?")
        .bind(onrush_orm::sql::id_value(&repo, a.id))
        .column_types([toasty::stmt::Type::I64])
        .exec(&mut conn)
        .await
        .unwrap()
        .into_iter()
        .map(|row| match row {
            toasty::stmt::Value::Record(r) => match r.into_iter().next() {
                Some(toasty::stmt::Value::I64(id)) => id,
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    drop(conn);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|id| *id > BIG), "{rows:?}");

    // Relation predicates and both includes over the wide key.
    let with_comments = repo
        .query::<IspPost>()
        .filter(IspPost::COMMENTS.any(IspComment::ID.eq(comments[2].id)))
        .all()
        .await
        .unwrap();
    assert_eq!(
        with_comments.iter().map(|p| p.id).collect::<Vec<_>>(),
        [b.id]
    );
    let loaded = repo
        .query::<IspComment>()
        .filter(IspComment::ID.eq(comments[0].id))
        .preload(IspComment::ISP_POST)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.isp_post.get().id, a.id);

    let log = ChangeLog::attach_repo(&repo);

    // `update_all`: `RETURNING` reads the wide ids and the wide parent key.
    let n = repo
        .query::<IspComment>()
        .filter(IspComment::ISP_POST_ID.eq(a.id))
        .update_all(Changeset::new().put(IspComment::BODY, "edited"))
        .await
        .unwrap();
    assert_eq!(n, 2);
    let notices = log.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].kind, ChangeKind::Updated);
    assert_eq!(notices[0].parent, Some(AnyId::Int(a.id)));
    let mut got = notices[0].ids.clone();
    got.sort();
    assert_eq!(
        got,
        [AnyId::Int(comments[0].id), AnyId::Int(comments[1].id)]
    );
    log.clear();

    // The bulk cascade: the TEMPORARY table holds the wide root keys, the comments of `a`
    // go, the pin is detached, `b` and its comment stay.
    let n = repo
        .query::<IspPost>()
        .filter(IspPost::ID.eq(a.id))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(repo.fetch::<IspPost>(a.id).await.unwrap().is_none());
    assert!(repo.fetch::<IspPost>(b.id).await.unwrap().is_some());
    assert!(
        repo.fetch::<IspComment>(comments[0].id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repo.fetch::<IspComment>(comments[2].id)
            .await
            .unwrap()
            .is_some()
    );
    let pin = repo.fetch::<IspPin>(pin.id).await.unwrap().unwrap();
    assert_eq!(pin.isp_post_id, None, "the nullable child is detached");

    let notices = log.notices();
    let by = |resource: &str| {
        notices
            .iter()
            .find(|n| n.resource == resource)
            .unwrap_or_else(|| panic!("no notice for {resource}: {notices:?}"))
            .clone()
    };
    let posts = by("isp_posts");
    assert_eq!(posts.ids, [AnyId::Int(a.id)], "{posts:?}");
    let gone = by("isp_comments");
    let mut got = gone.ids.clone();
    got.sort();
    assert_eq!(
        got,
        [AnyId::Int(comments[0].id), AnyId::Int(comments[1].id)],
        "{gone:?}"
    );
    assert_eq!(gone.parent, Some(AnyId::Int(a.id)), "{gone:?}");
    let pins = by("isp_pins");
    assert_eq!(pins.ids, [AnyId::Int(pin.id)], "{pins:?}");
    log.clear();

    // `purge_all` reads the wide ids too.
    assert_eq!(repo.query::<IspPost>().purge_all().await.unwrap(), 2);
    let notices = log.notices();
    let posts = notices.iter().find(|n| n.resource == "isp_posts").unwrap();
    let mut got = posts.ids.clone();
    got.sort();
    assert_eq!(got, [AnyId::Int(BIG), AnyId::Int(b.id)], "{notices:?}");
}
