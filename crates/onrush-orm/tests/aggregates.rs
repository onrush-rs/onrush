//! Typed aggregates (`sum`/`avg`/`min`/`max`/`group_count`) against a real seeded
//! SQLite database.
//!
//! These run as rush-rendered, **parameterized** SQL (Toasty 0.7's typed layer has
//! no aggregate functions beyond `COUNT`), so this file is the living definition of
//! their semantics — in particular the honest `NULL` story: `SUM`/`AVG`/`MIN`/`MAX`
//! over zero contributing rows are `None` (SQL's `NULL`), never an invented `0`,
//! and nullable columns skip their `NULL`s exactly like SQL does. The SQL-dialect
//! rendering itself (placeholders, casts, EXISTS shapes, for both SQLite and
//! PostgreSQL) is pinned by unit tests in `onrush_orm::aggregate`.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{FieldRef, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    published: bool,
    views: i64,
    rating: Option<f64>,
    category: Option<String>,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

mod common;
use common::Legacy;

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// One seed row: (title, published, views, rating, category).
type SeedRow = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
);

/// Five posts: (title, published, views, rating, category) — two `NULL` ratings,
/// two `NULL` categories. Comments: Alpha has two (one spam), Beta one.
async fn seeded_repo() -> Repo {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .register::<Legacy>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let rows: &[SeedRow] = &[
        ("Alpha", "true", "100", Some("4.5"), Some("news")),
        ("Beta", "true", "50", None, Some("tech")),
        ("Gamma", "false", "10", Some("2.5"), None),
        ("Alpaca", "true", "75", None, Some("news")),
        ("Delta", "false", "200", Some("1.0"), None),
    ];
    let mut ids = Vec::new();
    for (title, published, views, rating, category) in rows {
        let mut p = params(&[("title", title), ("published", published), ("views", views)]);
        if let Some(r) = rating {
            p.insert("rating".into(), r.to_string());
        }
        if let Some(c) = category {
            p.insert("category".into(), c.to_string());
        }
        let post: Post = repo.create(&p).await.unwrap();
        ids.push(post.id);
    }
    for (body, post) in [
        ("real spam", ids[0]),
        ("fine", ids[0]),
        ("also fine", ids[1]),
    ] {
        repo.create::<Comment>(&params(&[("body", body), ("post_id", &post.to_string())]))
            .await
            .unwrap();
    }
    repo
}

// --- sum -----------------------------------------------------------------------

#[tokio::test]
async fn sum_int_with_and_without_filters() {
    let repo = seeded_repo().await;
    let total = repo.query::<Post>().sum(Post::VIEWS).await.unwrap();
    assert_eq!(total, Some(435));

    let published = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(true))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(published, Some(225));
}

#[tokio::test]
async fn sum_over_zero_rows_is_none_not_zero() {
    let repo = seeded_repo().await;
    // No matching row: SQL says NULL, rush says None — never an invented 0.
    let none = repo
        .query::<Post>()
        .filter(Post::VIEWS.gt(100_000))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn sum_of_nullable_float_skips_nulls() {
    let repo = seeded_repo().await;
    // rating is Option<f64>: NULLs don't contribute (SQL semantics), the result is
    // the sum of the non-NULL values.
    let total = repo.query::<Post>().sum(Post::RATING).await.unwrap();
    assert_eq!(total, Some(8.0));

    // All matching ratings NULL → None (zero contributing rows).
    let none = repo
        .query::<Post>()
        .filter(Post::TITLE.eq("Beta"))
        .sum(Post::RATING)
        .await
        .unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn sum_with_constant_false_filter_answers_without_the_database() {
    let repo = seeded_repo().await;
    // An empty `is_in` folds to match-nothing: the aggregate over zero rows is None.
    let none = repo
        .query::<Post>()
        .filter(Post::TITLE.is_in(Vec::<&str>::new()))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn aggregates_render_not_in_filters() {
    let repo = seeded_repo().await;
    let all = repo.query::<Post>().sum(Post::VIEWS).await.unwrap();
    let some = repo
        .query::<Post>()
        .filter(Post::TITLE.is_not_in(["Alpha", "Beta"]))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    let excluded = repo
        .query::<Post>()
        .filter(Post::TITLE.is_in(["Alpha", "Beta"]))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(some.unwrap() + excluded.unwrap(), all.unwrap());
    // Empty NOT IN folds to match-everything.
    let every = repo
        .query::<Post>()
        .filter(Post::TITLE.is_not_in(Vec::<&str>::new()))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(every, all);
}

// --- avg -----------------------------------------------------------------------

#[tokio::test]
async fn avg_of_ints_is_fractional() {
    let repo = seeded_repo().await;
    let avg = repo.query::<Post>().avg(Post::VIEWS).await.unwrap();
    assert_eq!(avg, Some(87.0)); // 435 / 5

    // Of a filtered subset — fractional result, no integer truncation.
    let avg = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(false))
        .avg(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(avg, Some(105.0));
}

#[tokio::test]
async fn avg_skips_nulls_and_is_none_over_all_nulls() {
    let repo = seeded_repo().await;
    // AVG over the three non-NULL ratings: (4.5 + 2.5 + 1.0) / 3.
    let avg = repo.query::<Post>().avg(Post::RATING).await.unwrap();
    assert!((avg.unwrap() - 8.0 / 3.0).abs() < 1e-9);

    // Every matching rating is NULL → None, not NaN or 0.
    let none = repo
        .query::<Post>()
        .filter(Post::RATING.is_null())
        .avg(Post::RATING)
        .await
        .unwrap();
    assert_eq!(none, None);

    // Zero matching rows → None.
    let none = repo
        .query::<Post>()
        .filter(Post::VIEWS.gt(100_000))
        .avg(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(none, None);
}

// --- min / max -----------------------------------------------------------------

#[tokio::test]
async fn min_max_on_numbers() {
    let repo = seeded_repo().await;
    assert_eq!(
        repo.query::<Post>().min(Post::VIEWS).await.unwrap(),
        Some(10)
    );
    assert_eq!(
        repo.query::<Post>().max(Post::VIEWS).await.unwrap(),
        Some(200)
    );
    // Nullable float column: NULLs are skipped, not treated as zero.
    assert_eq!(
        repo.query::<Post>().min(Post::RATING).await.unwrap(),
        Some(1.0)
    );
    assert_eq!(
        repo.query::<Post>().max(Post::RATING).await.unwrap(),
        Some(4.5)
    );
}

#[tokio::test]
async fn min_max_on_text_uses_collation_order() {
    let repo = seeded_repo().await;
    assert_eq!(
        repo.query::<Post>()
            .min(Post::TITLE)
            .await
            .unwrap()
            .as_deref(),
        Some("Alpaca")
    );
    assert_eq!(
        repo.query::<Post>()
            .max(Post::TITLE)
            .await
            .unwrap()
            .as_deref(),
        Some("Gamma")
    );
}

#[tokio::test]
async fn min_max_over_zero_rows_is_none() {
    let repo = seeded_repo().await;
    let none = repo
        .query::<Post>()
        .filter(Post::TITLE.eq("does-not-exist"))
        .min(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(none, None);
    let none = repo
        .query::<Post>()
        .filter(Post::TITLE.eq("does-not-exist"))
        .max(Post::TITLE)
        .await
        .unwrap();
    assert_eq!(none, None);
}

// --- group_count -----------------------------------------------------------------

#[tokio::test]
async fn group_count_counts_rows_per_key() {
    let repo = seeded_repo().await;
    // Comments per post id: Alpha (first id) has 2, Beta has 1; comment-less posts
    // produce no group (SQL semantics: COUNT per existing group is never 0).
    let groups = repo
        .query::<Comment>()
        .group_count(Comment::POST_ID)
        .await
        .unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].1, 2);
    assert_eq!(groups[1].1, 1);
    assert!(groups[0].0 < groups[1].0, "ordered by key ascending");
}

#[tokio::test]
async fn group_count_composes_with_filters() {
    let repo = seeded_repo().await;
    let groups = repo
        .query::<Comment>()
        .filter(Comment::BODY.like("%fine%"))
        .group_count(Comment::POST_ID)
        .await
        .unwrap();
    // One matching comment on each of the two posts.
    assert_eq!(groups.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [1, 1]);
}

#[tokio::test]
async fn group_count_on_nullable_text_key_yields_a_none_group_last() {
    let repo = seeded_repo().await;
    let groups = repo
        .query::<Post>()
        .group_count(Post::CATEGORY)
        .await
        .unwrap();
    // "news" × 2, "tech" × 1, NULL × 2 — keys ascending, the NULL group last on
    // every backend (the renderer orders by `IS NULL` first).
    assert_eq!(
        groups,
        vec![
            (Some("news".to_string()), 2),
            (Some("tech".to_string()), 1),
            (None, 2),
        ]
    );
}

#[tokio::test]
async fn group_count_on_bool_key() {
    let repo = seeded_repo().await;
    let groups = repo
        .query::<Post>()
        .group_count(Post::PUBLISHED)
        .await
        .unwrap();
    assert_eq!(groups, vec![(false, 2), (true, 3)]);
}

#[tokio::test]
async fn group_count_with_constant_false_filter_is_empty() {
    let repo = seeded_repo().await;
    let groups = repo
        .query::<Comment>()
        .filter(Comment::ID.is_in(Vec::<Uuid>::new()))
        .group_count(Comment::POST_ID)
        .await
        .unwrap();
    assert!(groups.is_empty());
}

// --- aggregates × relation predicates (the EXISTS path) --------------------------

#[tokio::test]
async fn aggregates_compose_with_relation_predicates() {
    let repo = seeded_repo().await;
    // Sum of views over posts having a spam comment — the filter renders as a
    // correlated EXISTS subquery inside the aggregate SELECT.
    let spam_views = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%")))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(spam_views, Some(100)); // Alpha only

    // …and the NOT EXISTS direction.
    let clean_views = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::BODY.like("%spam%")))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(clean_views, Some(335)); // everything but Alpha

    // group_count with a relation predicate too.
    let groups = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.like("%fine%")))
        .group_count(Post::PUBLISHED)
        .await
        .unwrap();
    assert_eq!(groups, vec![(true, 2)]); // Alpha + Beta, both published
}

// --- explicit-error paths ---------------------------------------------------------

#[tokio::test]
async fn models_without_a_toasty_model_id_report_aggregates_unsupported() {
    let repo = seeded_repo().await;
    repo.create::<Legacy>(&params(&[("name", "old")]))
        .await
        .unwrap();
    // No silent fallback: the error names the model and the fix. (The hand-built
    // FieldRef stands in for the consts only the derive can generate.)
    // The `i64` is only the numeric type `sum` demands of a handle (a Uuid handle does not
    // compile); the call fails on the model before any column type is looked at.
    let views: FieldRef<Legacy, i64> = FieldRef::new("id");
    let err = repo.query::<Legacy>().sum(views).await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(!err.is_public());
    let msg = err.to_string();
    assert!(
        msg.contains("Legacy") && msg.contains("derive(Resource)"),
        "{msg}"
    );
}

#[tokio::test]
async fn hand_built_field_ref_with_a_typo_is_a_named_error() {
    let repo = seeded_repo().await;
    // Unreachable through the derived consts; checked at execution.
    let bogus: FieldRef<Post, i64> = FieldRef::new("view_count");
    let err = repo.query::<Post>().sum(bogus).await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(msg.contains("view_count") && msg.contains("Post"), "{msg}");
}

#[tokio::test]
async fn hand_built_field_ref_with_a_type_lie_is_a_named_error() {
    let repo = seeded_repo().await;
    // A hand-built handle can claim an i64 type for a text column; the renderer
    // checks the *actual* column type instead of summing text to garbage.
    let lying: FieldRef<Post, i64> = FieldRef::new("title");
    let err = repo.query::<Post>().sum(lying).await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(msg.contains("SUM") && msg.contains("title"), "{msg}");
}

#[tokio::test]
async fn aggregates_on_unregistered_models_are_named_errors() {
    #[derive(Clone, toasty::Model, Resource)]
    struct Stray {
        #[key]
        #[auto]
        id: Uuid,
        n: i64,
    }
    let repo = seeded_repo().await; // Stray is not registered with this repo
    let err = repo.query::<Stray>().sum(Stray::N).await.unwrap_err();
    assert!(err.to_string().contains("Stray"), "{err}");
}
