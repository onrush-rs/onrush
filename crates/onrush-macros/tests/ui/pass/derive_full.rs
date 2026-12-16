//! A model exercising every `#[rush(...)]` attribute kind compiles, and the derive's
//! generated surface (field handles, schema, permitted set) is present and correct.
use onrush_orm::{FieldRef, Managed, Resource, ServerSet, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min_length = 1, max_length = 80)]
    title: String,
    #[rush(min = 0, max = 5)]
    rating: i64,
    #[rush(min = 0)]
    score: f64,
    published: bool,
    subtitle: Option<String>,
    #[rush(required, datetime)]
    publish_at: i64,
    #[rush(decimal, min = 0)]
    price: Option<i64>,
    #[rush(private)]
    token: String,
    #[rush(skip)]
    cached_html: Option<String>,
    #[rush(actor)]
    author_id: i64,
}

fn main() {
    // Typed field handles exist for every scalar column, key and private included.
    let _: FieldRef<Post, i64, Managed> = Post::ID;
    let _: FieldRef<Post, String> = Post::TITLE;
    let _: FieldRef<Post, Option<String>> = Post::SUBTITLE;
    let _: FieldRef<Post, String, ServerSet> = Post::TOKEN;
    let _: FieldRef<Post, Option<String>, Managed> = Post::CACHED_HTML;
    let _: FieldRef<Post, i64, ServerSet> = Post::AUTHOR_ID;
    assert_eq!(Post::TITLE.name(), "title");

    // Typed filter ops compile where the types allow them. The datetime/decimal
    // markers don't change the Rust-side story: the columns stay plain i64.
    let _ = Post::TITLE.eq("x");
    let _ = Post::TITLE.like("x%");
    let _ = Post::RATING.gt(3);
    let _ = Post::SCORE.le(1.5);
    let _ = Post::PUBLISHED.eq(true);
    let _ = Post::SUBTITLE.eq("draft");
    let _: FieldRef<Post, i64> = Post::PUBLISH_AT;
    let _ = Post::PUBLISH_AT.gt(0);
    let _: FieldRef<Post, Option<i64>> = Post::PRICE;

    // The public input surface excludes key/private/actor/skip columns.
    assert_eq!(
        <Post as Resource>::permitted(),
        &[
            "title",
            "rating",
            "score",
            "published",
            "subtitle",
            "publish_at",
            "price"
        ]
    );
}
