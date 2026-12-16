//! K4: raw-SQL paths (aggregates, bulk writes, `delete_unless_last`) over a `Uuid` key and
//! a `Uuid` foreign key, in both storages a uuid can have: the default (a 16-byte BLOB on
//! SQLite, a native `uuid` on PostgreSQL) and `#[column(type = text)]`. Shared by the SQLite
//! test (`uuid_raw_sql.rs`) and the PostgreSQL lane (`postgres.rs`), so both backends run
//! exactly the same assertions. toasty-driver-sqlite 0.8 panics (`todo!()`) on a bound
//! `Value::Uuid` and on a BLOB decoded under a uuid hint, so a panic here is a bug.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, FieldRef, Repo, Resource, SiblingGuard, toasty};

#[derive(Clone, toasty::Model, Resource)]
pub struct RwPost {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[has_many(pair = post)]
    pub comments: toasty::Deferred<Vec<RwComment>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct RwComment {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub body: String,
    #[index]
    pub post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    pub post: toasty::Deferred<RwPost>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct RwTxtPost {
    #[key]
    #[auto]
    #[column(type = text)]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[has_many(pair = post)]
    pub comments: toasty::Deferred<Vec<RwTxtComment>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct RwTxtComment {
    #[key]
    #[auto]
    #[column(type = text)]
    pub id: Uuid,
    #[rush(required)]
    pub body: String,
    #[index]
    #[column(type = text)]
    pub post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    pub post: toasty::Deferred<RwTxtPost>,
}

pub const TABLES: [&str; 4] = ["rw_comments", "rw_posts", "rw_txt_comments", "rw_txt_posts"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

macro_rules! raw_cases {
    ($name:ident, $Post:ident, $Comment:ident) => {
        /// `repo` has the family registered and its tables created empty.
        pub async fn $name(repo: &Repo) {
            let post = |title: &'static str| async move {
                repo.create::<$Post>(&params(&[("title", title)]))
                    .await
                    .unwrap()
            };
            let comment = |body: &'static str, post_id: Uuid| async move {
                repo.create::<$Comment>(&params(&[
                    ("body", body),
                    ("post_id", &post_id.to_string()),
                ]))
                .await
                .unwrap()
            };
            let (p1, p2) = (post("p1").await, post("p2").await);
            let c1 = comment("a", p1.id).await;
            let c2 = comment("b", p1.id).await;
            let c3 = comment("c", p2.id).await;

            // count (typed) and aggregates filtered by a Uuid FK, `eq` and `IN`
            let q = || repo.query::<$Comment>();
            // Rows matching a filter, counted through the raw-SQL `group_count`. (Toasty
            // 0.8's *typed* equality on a text-stored Uuid column matches nothing on
            // SQLite, so `count()` with such a filter is not the assertion under test.)
            let n = |f: onrush_orm::Filter<$Comment>| async move {
                repo.query::<$Comment>()
                    .filter(f)
                    .group_count($Comment::BODY)
                    .await
                    .unwrap()
                    .iter()
                    .map(|(_, n)| *n)
                    .sum::<u64>()
            };
            assert_eq!(n($Comment::POST_ID.eq(p1.id)).await, 2);
            assert_eq!(n($Comment::POST_ID.is_in([p1.id, p2.id])).await, 3);
            assert_eq!(
                q().filter($Comment::POST_ID.eq(p2.id))
                    .min($Comment::BODY)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("c")
            );

            // group_count by a Uuid FK (key decoded by storage), and with a filter
            let mut expected = vec![(p1.id, 2), (p2.id, 1)];
            expected.sort();
            assert_eq!(q().group_count($Comment::POST_ID).await.unwrap(), expected);
            assert_eq!(
                q().filter($Comment::BODY.ne("a"))
                    .group_count($Comment::POST_ID)
                    .await
                    .unwrap()
                    .iter()
                    .map(|(_, n)| *n)
                    .sum::<u64>(),
                2
            );
            // a group key on the uuid *key* works too
            assert_eq!(q().group_count($Comment::ID).await.unwrap().len(), 3);
            // relation predicates join the Uuid FK to the Uuid key inside raw SQL
            let with_a = repo
                .query::<$Post>()
                .filter($Post::COMMENTS.any($Comment::BODY.eq("a")))
                .group_count($Post::TITLE)
                .await
                .unwrap();
            assert_eq!(with_a, vec![("p1".to_string(), 1)]);
            let without_a = repo
                .query::<$Post>()
                .filter($Post::COMMENTS.none($Comment::BODY.eq("a")))
                .group_count($Post::TITLE)
                .await
                .unwrap();
            assert_eq!(without_a, vec![("p2".to_string(), 1)]);

            // update_all filtered by a Uuid, and writing a Uuid
            let moved = q()
                .filter($Comment::POST_ID.eq(p2.id))
                .update_all(Changeset::new().put($Comment::POST_ID, p1.id))
                .await
                .unwrap();
            assert_eq!(moved, 1);
            assert_eq!(n($Comment::POST_ID.eq(p1.id)).await, 3);
            assert_eq!(
                n($Comment::ID.eq(c3.id).and($Comment::POST_ID.eq(p1.id))).await,
                1
            );
            let renamed = q()
                .filter($Comment::ID.is_in([c1.id, c2.id]))
                .update_all(Changeset::new().put($Comment::BODY, "z"))
                .await
                .unwrap();
            assert_eq!(renamed, 2);
            // text into a uuid column stays rejected
            let err = q()
                .update_all(Changeset::new().put(FieldRef::<$Comment, String>::new("post_id"), "x"))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("does not match"), "got: {err}");
            // ...and so does comparing a uuid column with text
            let err = q()
                .filter(FieldRef::<$Comment, String>::new("post_id").eq("x"))
                .destroy_all()
                .await
                .unwrap_err();
            assert!(err.to_string().contains("does not match"), "got: {err}");

            // delete_unless_last, the passkey shape: a Uuid PK, a Uuid sibling column
            let last = |id: Uuid, guard: SiblingGuard| {
                let filter = $Comment::ID.eq(id);
                async move {
                    repo.query::<$Comment>()
                        .filter(filter)
                        .delete_unless_last(guard, "post_id")
                        .await
                        .unwrap()
                }
            };
            assert_eq!(last(c1.id, SiblingGuard::Require).await, 1);
            assert_eq!(last(c2.id, SiblingGuard::Require).await, 1);
            assert_eq!(
                last(c3.id, SiblingGuard::Require).await,
                0,
                "the last sibling stays"
            );
            assert_eq!(q().count().await.unwrap(), 1);
            assert_eq!(last(c3.id, SiblingGuard::Waive).await, 1);
            assert_eq!(q().count().await.unwrap(), 0);

            // destroy_all filtered by a Uuid FK and by a Uuid key list
            let d1 = comment("d", p1.id).await;
            let d2 = comment("e", p2.id).await;
            let _d3 = comment("f", p2.id).await;
            assert_eq!(
                q().filter($Comment::ID.is_in([d1.id, d2.id]))
                    .destroy_all()
                    .await
                    .unwrap(),
                2
            );
            assert_eq!(
                q().filter($Comment::POST_ID.eq(p2.id))
                    .destroy_all()
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(q().count().await.unwrap(), 0);
        }
    };
}

raw_cases!(exercise_default, RwPost, RwComment);
raw_cases!(exercise_text, RwTxtPost, RwTxtComment);
