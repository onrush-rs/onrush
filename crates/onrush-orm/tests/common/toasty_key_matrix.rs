//! The toasty key guard matrix, shared by `toasty_keys.rs` (SQLite) and the PostgreSQL
//! lane (`postgres.rs`), so both backends run exactly the same assertions. Plain Toasty
//! only: nothing here goes through an onrush API (`toasty` is onrush-orm's re-export), so
//! a failure is an upstream failure.
//!
//! Ported from the toasty 0.11 spike (/root/toasty-spike, tests/spike.rs). Families:
//!
//! - `bu`: `#[key] #[auto] id: Uuid`, with `Uuid` foreign keys;
//! - `bi`: `#[key] #[auto] id: i64`, with `i64` foreign keys;
//! - `rep`: the reproducer cases that used to live in `toasty_auto_i64_key.rs`
//!   (has_many and belongs_to include, any/none, a key above `i32::MAX`, and the auto
//!   `u64` and manual `i64` controls).
//!
//! The spike's newtype families (`np`, `ni`) are not here: they belong to K10.
//!
//! On stock toasty 0.11, SQLite failed nine cases (toasty#1200: an `#[auto]` i64 key bridged
//! as `I32` there): `bi::{includes, any_none, nullable_fk_include, nullable_fk_any}` and
//! `rep::{has_many_include, belongs_to_include, any_none, above_i32_max,
//! above_i32_max_via_create_and_include}`. Toasty 0.12 stores the key in 8 bytes, so every
//! case passes on both backends.
//!
//! Adaptations from the spike's 0.11 API: none were needed in the case bodies (0.8
//! accepts them verbatim). Two differences in shape: the spike's `bare` families have no
//! embed, so its `inner path` and `embed path` ordering variants are the same query here
//! (both kept, so the case list matches the spike's 17 one for one), and the tests are
//! plain `#[tokio::test]` rather than `multi_thread`. `matrix!` lists the cases once for
//! both callers.

#![allow(dead_code)]

use onrush_orm::toasty;
use onrush_orm::uuid::Uuid;
use toasty::stmt::Path;

fn path<M, U>(f: impl Into<Path<M, U>>) -> Path<M, U> {
    f.into()
}

fn tables(prefix: &str) -> [String; 4] {
    ["profiles", "notes", "comments", "posts"].map(|t| format!("mx_{prefix}_{t}"))
}

/// Expands `$cb! { families: [..]; cases: [..]; rep: [..] }` so the SQLite tests and
/// the PostgreSQL flow list the cases once.
macro_rules! matrix {
    ($cb:ident) => {
        $cb! {
            families: [bu, bi];
            cases: [
                auto_ids, lookups, get_update_delete, order_by_key_embed_path,
                order_by_key_inner_path, range_on_key, in_list_on_key, order_limit,
                paginate, order_limit_embed, paginate_embed, fk_eq, includes, any_none,
                nullable_fk_columns, nullable_fk_include, nullable_fk_any
            ];
            rep: [
                has_many_include, belongs_to_include, any_none, above_i32_max,
                above_i32_max_via_create_and_include, control_u64_includes,
                control_manual_i64_has_many_include
            ];
        }
    };
}

macro_rules! key_family {
    ($m:ident, $Id:ty, $Post:ident, $Comment:ident, $Note:ident, $Profile:ident, $mk:expr) => {
        pub mod $m {
            use super::*;

            #[derive(Debug, toasty::Model)]
            pub struct $Post {
                #[key]
                #[auto]
                pub id: $Id,
                pub title: String,
                #[unique]
                pub slug: $Id,
                #[has_many(pair = post)]
                pub comments: toasty::Deferred<Vec<$Comment>>,
                #[has_many(pair = post)]
                pub notes: toasty::Deferred<Vec<$Note>>,
                #[has_one(pair = post)]
                pub profile: toasty::Deferred<Option<$Profile>>,
            }

            #[derive(Debug, toasty::Model)]
            pub struct $Comment {
                #[key]
                #[auto]
                pub id: $Id,
                pub body: String,
                #[index]
                pub post_id: $Id,
                #[belongs_to(key = post_id, references = id)]
                pub post: toasty::Deferred<$Post>,
            }

            #[derive(Debug, toasty::Model)]
            pub struct $Note {
                #[key]
                #[auto]
                pub id: $Id,
                pub body: String,
                #[index]
                pub post_id: Option<$Id>,
                #[belongs_to(key = post_id, references = id)]
                pub post: toasty::Deferred<Option<$Post>>,
            }

            #[derive(Debug, toasty::Model)]
            pub struct $Profile {
                #[key]
                #[auto]
                pub id: $Id,
                pub bio: String,
                #[unique]
                pub post_id: $Id,
                #[belongs_to(key = post_id, references = id)]
                pub post: toasty::Deferred<$Post>,
            }

            pub async fn connect(url: &str, reset: bool) -> toasty::db::Connection {
                let mut models = toasty::schema::ModelSet::default();
                <$Post as toasty::schema::Model>::register(&mut models);
                <$Comment as toasty::schema::Model>::register(&mut models);
                <$Note as toasty::schema::Model>::register(&mut models);
                <$Profile as toasty::schema::Model>::register(&mut models);
                let mut builder = toasty::Db::builder();
                builder.models(models);
                let db = builder.connect(url).await.unwrap();
                if reset {
                    let mut conn = db.connection().await.unwrap();
                    for t in tables(stringify!($m)) {
                        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
                            .exec(&mut conn)
                            .await;
                    }
                }
                db.push_schema().await.unwrap();
                db.connection().await.unwrap()
            }

            fn mk(n: u128) -> $Id {
                ($mk)(n)
            }

            async fn posts(conn: &mut toasty::db::Connection, n: u128) -> Vec<$Post> {
                let mut out = Vec::new();
                for i in 0..n {
                    out.push(
                        $Post::create()
                            .title(format!("p{i}"))
                            .slug(mk(0x1000 + i))
                            .exec(conn)
                            .await
                            .unwrap(),
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
                out
            }

            pub async fn auto_ids(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let mut sorted: Vec<$Id> = made.iter().map(|p| p.id).collect();
                let inserted = sorted.clone();
                sorted.sort();
                assert_eq!(sorted, inserted, "auto ids sort in insert order");
                assert_eq!($Post::all().exec(&mut conn).await.unwrap().len(), 5);
                assert_eq!(made[3].slug, mk(0x1003));
            }

            pub async fn lookups(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let found = $Post::filter_by_id(made[2].id)
                    .first()
                    .exec(&mut conn)
                    .await
                    .unwrap()
                    .expect("filter_by_id finds the row");
                assert_eq!(found.title, "p2");
                assert!(
                    $Post::filter_by_id(mk(0x7777_0000))
                        .first()
                        .exec(&mut conn)
                        .await
                        .unwrap()
                        .is_none()
                );
                let by_slug = $Post::filter_by_slug(mk(0x1003))
                    .first()
                    .exec(&mut conn)
                    .await
                    .unwrap()
                    .expect("unique lookup");
                assert_eq!(by_slug.id, made[3].id);
            }

            pub async fn get_update_delete(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 3).await;
                let mut p = $Post::filter_by_id(made[1].id)
                    .get(&mut conn)
                    .await
                    .unwrap();
                p.update().title("renamed").exec(&mut conn).await.unwrap();
                let again = $Post::filter_by_id(made[1].id)
                    .get(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(again.title, "renamed");
                $Post::filter_by_id(made[0].id)
                    .delete()
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!($Post::all().exec(&mut conn).await.unwrap().len(), 2);
            }

            pub async fn order_by_key_embed_path(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 3).await;
                let ordered = $Post::all()
                    .order_by(path($Post::fields().id()).desc())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(ordered[0].id, made[2].id);
                let asc = $Post::all()
                    .order_by(path($Post::fields().id()).asc())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(asc[0].id, made[0].id);
            }

            pub async fn order_by_key_inner_path(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 3).await;
                let ordered = $Post::all()
                    .order_by($Post::fields().id().desc())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(ordered[0].id, made[2].id);
                let asc = $Post::all()
                    .order_by($Post::fields().id().asc())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(asc[0].id, made[0].id);
            }

            pub async fn range_on_key(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let after = $Post::filter(path($Post::fields().id()).gt(made[2].id))
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(after.len(), 2);
            }

            pub async fn in_list_on_key(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let listed =
                    $Post::filter(path($Post::fields().id()).in_list([made[0].id, made[4].id]))
                        .exec(&mut conn)
                        .await
                        .unwrap();
                assert_eq!(listed.len(), 2);
            }

            pub async fn order_limit(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let top = $Post::all()
                    .order_by($Post::fields().id().desc())
                    .limit(2)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(top.len(), 2);
                assert_eq!(top[0].id, made[4].id);
                assert_eq!(top[1].id, made[3].id);
            }

            pub async fn paginate(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let page1 = $Post::all()
                    .order_by($Post::fields().id().desc())
                    .paginate(2)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(page1.items.len(), 2);
                assert_eq!(page1.items[0].id, made[4].id);
                let cur = page1.next_cursor.clone().expect("next cursor");
                let page2 = $Post::all()
                    .order_by($Post::fields().id().desc())
                    .paginate(2)
                    .after(cur)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(page2.items.len(), 2);
                assert_eq!(page2.items[0].id, made[2].id);
            }

            pub async fn order_limit_embed(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let top = $Post::all()
                    .order_by(path($Post::fields().id()).desc())
                    .limit(2)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(top[0].id, made[4].id);
                assert_eq!(top[1].id, made[3].id);
            }

            pub async fn paginate_embed(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 5).await;
                let page1 = $Post::all()
                    .order_by(path($Post::fields().id()).desc())
                    .paginate(2)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(page1.items[0].id, made[4].id);
                let cur = page1.next_cursor.clone().expect("next cursor");
                let page2 = $Post::all()
                    .order_by(path($Post::fields().id()).desc())
                    .paginate(2)
                    .after(cur)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(page2.items[0].id, made[2].id);
            }

            pub async fn fk_eq(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 2).await;
                for (p, body) in [(&made[0], "a"), (&made[1], "b")] {
                    $Comment::create()
                        .body(body)
                        .post_id(p.id)
                        .exec(&mut conn)
                        .await
                        .unwrap();
                }
                let hits = $Comment::filter($Comment::fields().post_id().eq(made[1].id))
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].body, "b");
            }

            pub async fn includes(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let post = $Post::create()
                    .title("p")
                    .slug(mk(1))
                    .exec(&mut conn)
                    .await
                    .unwrap();
                $Comment::create()
                    .body("c")
                    .post_id(post.id)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                $Profile::create()
                    .bio("b")
                    .post_id(post.id)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                let found = $Post::all()
                    .include($Post::fields().comments())
                    .include($Post::fields().profile())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(found[0].comments.get().len(), 1);
                assert_eq!(found[0].profile.get().as_ref().unwrap().bio, "b");
                let comments = $Comment::all()
                    .include($Comment::fields().post())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(comments[0].post.get().title, "p");
                let profiles = $Profile::all()
                    .include($Profile::fields().post())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(profiles[0].post.get().title, "p");
            }

            pub async fn any_none(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 3).await;
                for (p, body) in [(&made[0], "spam"), (&made[1], "fine")] {
                    $Comment::create()
                        .body(body)
                        .post_id(p.id)
                        .exec(&mut conn)
                        .await
                        .unwrap();
                }
                let titles = |ps: Vec<$Post>| {
                    let mut t: Vec<String> = ps.into_iter().map(|p| p.title).collect();
                    t.sort();
                    t
                };
                let any = $Post::filter(
                    $Post::fields()
                        .comments()
                        .any($Comment::fields().body().eq("spam")),
                )
                .exec(&mut conn)
                .await
                .unwrap();
                assert_eq!(titles(any), ["p0"]);
                let none = $Post::filter(
                    $Post::fields()
                        .comments()
                        .any($Comment::fields().body().eq("spam"))
                        .not(),
                )
                .exec(&mut conn)
                .await
                .unwrap();
                assert_eq!(titles(none), ["p1", "p2"]);
            }

            pub async fn nullable_fk_columns(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 1).await;
                $Note::create()
                    .body("owned")
                    .post_id(made[0].id)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                $Note::create()
                    .body("orphan")
                    .exec(&mut conn)
                    .await
                    .unwrap();
                let orphans = $Note::filter($Note::fields().post_id().is_none())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(orphans.len(), 1);
                assert_eq!(orphans[0].body, "orphan");
                let owned = $Note::filter($Note::fields().post_id().is_some())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(owned.len(), 1);
                assert_eq!(owned[0].post_id, Some(made[0].id));
                let eq = $Note::filter($Note::fields().post_id().eq(made[0].id))
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(eq.len(), 1);
            }

            pub async fn nullable_fk_include(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 1).await;
                $Note::create()
                    .body("n")
                    .post_id(made[0].id)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                let found = $Post::all()
                    .include($Post::fields().notes())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(found[0].notes.get().len(), 1);
                let notes = $Note::all()
                    .include($Note::fields().post())
                    .exec(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(notes[0].post.get().as_ref().unwrap().title, "p0");
            }

            pub async fn nullable_fk_any(url: &str, reset: bool) {
                let mut conn = connect(url, reset).await;
                let made = posts(&mut conn, 2).await;
                $Note::create()
                    .body("spam")
                    .post_id(made[0].id)
                    .exec(&mut conn)
                    .await
                    .unwrap();
                let any = $Post::filter(
                    $Post::fields()
                        .notes()
                        .any($Note::fields().body().eq("spam")),
                )
                .exec(&mut conn)
                .await
                .unwrap();
                assert_eq!(any.len(), 1);
                assert_eq!(any[0].title, "p0");
                let none = $Post::filter(
                    $Post::fields()
                        .notes()
                        .any($Note::fields().body().eq("spam"))
                        .not(),
                )
                .exec(&mut conn)
                .await
                .unwrap();
                assert_eq!(none.len(), 1);
                assert_eq!(none[0].title, "p1");
            }
        }
    };
}

key_family!(
    bu,
    Uuid,
    MxBuPost,
    MxBuComment,
    MxBuNote,
    MxBuProfile,
    |n: u128| Uuid::from_u128(n)
);
key_family!(
    bi,
    i64,
    MxBiPost,
    MxBiComment,
    MxBiNote,
    MxBiProfile,
    |n: u128| n as i64
);

// ---- the i64 reproducer (toasty_auto_i64_key.rs port) ----
mod auto_i64 {
    #[derive(Debug, toasty::Model)]
    #[table = "mx_r_posts"]
    pub struct Post {
        #[key]
        #[auto]
        pub id: i64,
        pub title: String,
        #[has_many]
        pub comments: toasty::Deferred<Vec<Comment>>,
    }
    #[derive(Debug, toasty::Model)]
    #[table = "mx_r_comments"]
    pub struct Comment {
        #[key]
        #[auto]
        pub id: i64,
        pub body: String,
        #[index]
        pub post_id: i64,
        #[belongs_to(key = post_id, references = id)]
        pub post: toasty::Deferred<Post>,
    }
}

mod manual_i64 {
    #[derive(Debug, toasty::Model)]
    #[table = "mx_m_posts"]
    pub struct Post {
        #[key]
        pub id: i64,
        pub title: String,
        #[has_many]
        pub comments: toasty::Deferred<Vec<Comment>>,
    }
    #[derive(Debug, toasty::Model)]
    #[table = "mx_m_comments"]
    pub struct Comment {
        #[key]
        pub id: i64,
        pub body: String,
        #[index]
        pub post_id: i64,
        #[belongs_to(key = post_id, references = id)]
        pub post: toasty::Deferred<Post>,
    }
}

mod auto_u64 {
    #[derive(Debug, toasty::Model)]
    #[table = "mx_u_posts"]
    pub struct Post {
        #[key]
        #[auto]
        pub id: u64,
        pub title: String,
        #[has_many]
        pub comments: toasty::Deferred<Vec<Comment>>,
    }
    #[derive(Debug, toasty::Model)]
    #[table = "mx_u_comments"]
    pub struct Comment {
        #[key]
        #[auto]
        pub id: u64,
        pub body: String,
        #[index]
        pub post_id: u64,
        #[belongs_to(key = post_id, references = id)]
        pub post: toasty::Deferred<Post>,
    }
}

async fn rconnect<P: toasty::schema::Model, C: toasty::schema::Model>(
    url: &str,
    reset: bool,
    tabs: &[&str],
) -> toasty::db::Connection {
    let mut models = toasty::schema::ModelSet::default();
    P::register(&mut models);
    C::register(&mut models);
    let mut builder = toasty::Db::builder();
    builder.models(models);
    let db = builder.connect(url).await.unwrap();
    if reset {
        let mut conn = db.connection().await.unwrap();
        for t in tabs {
            let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
                .exec(&mut conn)
                .await;
        }
    }
    db.push_schema().await.unwrap();
    db.connection().await.unwrap()
}

pub mod rep {
    use super::*;
    const T: [&str; 2] = ["mx_r_comments", "mx_r_posts"];

    pub async fn has_many_include(url: &str, reset: bool) {
        use auto_i64::*;
        let mut conn = rconnect::<Post, Comment>(url, reset, &T).await;
        let post = Post::create().title("p").exec(&mut conn).await.unwrap();
        Comment::create()
            .body("c")
            .post_id(post.id)
            .exec(&mut conn)
            .await
            .unwrap();
        let posts = Post::all()
            .include(Post::fields().comments())
            .exec(&mut conn)
            .await
            .unwrap();
        assert_eq!(posts[0].comments.get().len(), 1);
    }
    pub async fn belongs_to_include(url: &str, reset: bool) {
        use auto_i64::*;
        let mut conn = rconnect::<Post, Comment>(url, reset, &T).await;
        let post = Post::create().title("p").exec(&mut conn).await.unwrap();
        Comment::create()
            .body("c")
            .post_id(post.id)
            .exec(&mut conn)
            .await
            .unwrap();
        let comments = Comment::all()
            .include(Comment::fields().post())
            .exec(&mut conn)
            .await
            .unwrap();
        assert_eq!(comments[0].post.get().title, "p");
    }
    pub async fn any_none(url: &str, reset: bool) {
        use auto_i64::*;
        let mut conn = rconnect::<Post, Comment>(url, reset, &T).await;
        let p1 = Post::create().title("p1").exec(&mut conn).await.unwrap();
        Post::create().title("p2").exec(&mut conn).await.unwrap();
        Comment::create()
            .body("c")
            .post_id(p1.id)
            .exec(&mut conn)
            .await
            .unwrap();
        let any = Post::filter(
            Post::fields()
                .comments()
                .any(Comment::fields().body().eq("c")),
        )
        .exec(&mut conn)
        .await
        .unwrap();
        assert_eq!(any.len(), 1);
        let none = Post::filter(
            Post::fields()
                .comments()
                .any(Comment::fields().body().eq("c"))
                .not(),
        )
        .exec(&mut conn)
        .await
        .unwrap();
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].title, "p2");
    }
    pub async fn above_i32_max(url: &str, reset: bool) {
        use auto_i64::*;
        let mut conn = rconnect::<Post, Comment>(url, reset, &T).await;
        toasty::sql::statement("INSERT INTO mx_r_posts (id, title) VALUES (3000000000, 'big')")
            .exec(&mut conn)
            .await
            .unwrap();
        let ids: Vec<i64> = Post::all()
            .exec(&mut conn)
            .await
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, [3_000_000_000]);
        // SQLite continues after the max rowid, so the next id is checked there only; PG's
        // sequence is independent of the ids inserted, so on PG only the read-back is asserted.
        if url.starts_with("sqlite") {
            let next = Post::create().title("next").exec(&mut conn).await.unwrap();
            assert_eq!(next.id, 3_000_000_001);
        }
    }
    pub async fn above_i32_max_via_create_and_include(url: &str, reset: bool) {
        // key > i32::MAX, read through has_many include (end-to-end)
        use auto_i64::*;
        let mut conn = rconnect::<Post, Comment>(url, reset, &T).await;
        toasty::sql::statement("INSERT INTO mx_r_posts (id, title) VALUES (3000000000, 'big')")
            .exec(&mut conn)
            .await
            .unwrap();
        Comment::create()
            .body("c")
            .post_id(3_000_000_000)
            .exec(&mut conn)
            .await
            .unwrap();
        let posts = Post::all()
            .include(Post::fields().comments())
            .exec(&mut conn)
            .await
            .unwrap();
        assert_eq!(posts[0].id, 3_000_000_000);
        assert_eq!(posts[0].comments.get().len(), 1);
    }
    pub async fn control_u64_includes(url: &str, reset: bool) {
        use auto_u64::*;
        let mut conn =
            rconnect::<Post, Comment>(url, reset, &["mx_u_comments", "mx_u_posts"]).await;
        let post = Post::create().title("p").exec(&mut conn).await.unwrap();
        Comment::create()
            .body("c")
            .post_id(post.id)
            .exec(&mut conn)
            .await
            .unwrap();
        let posts = Post::all()
            .include(Post::fields().comments())
            .exec(&mut conn)
            .await
            .unwrap();
        assert_eq!(posts[0].comments.get().len(), 1);
        let comments = Comment::all()
            .include(Comment::fields().post())
            .exec(&mut conn)
            .await
            .unwrap();
        assert_eq!(comments[0].post.get().title, "p");
    }

    pub async fn control_manual_i64_has_many_include(url: &str, reset: bool) {
        // A manual (non-auto) i64 key: passes on every toasty version, SQLite included.
        use manual_i64::*;
        let mut conn =
            rconnect::<Post, Comment>(url, reset, &["mx_m_comments", "mx_m_posts"]).await;
        Post::create()
            .id(1)
            .title("p")
            .exec(&mut conn)
            .await
            .unwrap();
        Comment::create()
            .id(1)
            .body("c")
            .post_id(1)
            .exec(&mut conn)
            .await
            .unwrap();
        let posts = Post::all()
            .include(Post::fields().comments())
            .exec(&mut conn)
            .await
            .unwrap();
        assert_eq!(posts[0].comments.get().len(), 1);
    }
}
