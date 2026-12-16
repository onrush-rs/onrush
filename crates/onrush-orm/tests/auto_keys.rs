//! Regression for the i64 auto key on SQLite. Toasty 0.11 stored such a column in 4 bytes
//! (tokio-rs/toasty#1200), so onrush refused it at `Repo::connect`. Toasty 0.12 stores 8 bytes.
//! These tests write an id above `i32::MAX` through the `Repo` and read it back.

use std::collections::BTreeMap;

use onrush_orm::{Repo, toasty};

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ak_posts"]
pub struct AkPost {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: toasty::Deferred<Vec<AkComment>>,
}

#[derive(Clone, toasty::Model, onrush_orm::Resource)]
#[table = "ak_comments"]
pub struct AkComment {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    body: String,
    #[index]
    ak_post_id: i64,
    #[belongs_to(key = ak_post_id, references = id)]
    ak_post: toasty::Deferred<AkPost>,
}

const BIG: i64 = 3_000_000_000;

#[tokio::test]
async fn an_auto_i64_key_above_i32_max_round_trips_on_sqlite() {
    let repo = Repo::builder()
        .register::<AkPost>()
        .register::<AkComment>()
        .connect("sqlite::memory:")
        .await
        .expect("an auto i64 key connects on SQLite");
    repo.sync_schema().await.unwrap();
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(format!(
        "INSERT INTO ak_posts (id, title) VALUES ({BIG}, 'big')"
    ))
    .exec(&mut conn)
    .await
    .unwrap();
    toasty::sql::statement(format!(
        "INSERT INTO ak_comments (id, body, ak_post_id) VALUES ({}, 'c', {BIG})",
        BIG + 1
    ))
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);

    let post = repo.fetch::<AkPost>(BIG).await.unwrap().expect("row found");
    assert_eq!(post.id, BIG, "the id is not truncated to 4 bytes");

    // The next auto id continues after the largest rowid, so it is above `i32::MAX` too.
    let next = repo
        .create::<AkPost>(&BTreeMap::from([("title".to_string(), "next".to_string())]))
        .await
        .unwrap();
    assert_eq!(next.id, BIG + 1);

    // A relation include over the wide key (it panicked under toasty 0.11).
    let posts = repo
        .query::<AkPost>()
        .preload(AkPost::COMMENTS)
        .all()
        .await
        .unwrap();
    let big = posts.iter().find(|p| p.id == BIG).unwrap();
    assert_eq!(big.comments.get().len(), 1);
    assert_eq!(big.comments.get()[0].ak_post_id, BIG);
}
