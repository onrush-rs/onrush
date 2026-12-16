//! The scoped query builder (`repo.query::<R>()`) and the typed `FieldRef` handles,
//! exercised against a real (in-memory) SQLite database with seeded rows.
//!
//! Everything asserted here is pushed down to SQL by Toasty — these tests are also the
//! living definition of the supported op set (eq/ne on every scalar, gt/ge/lt/le on
//! numerics, like on text, order_by, limit/offset) and of the explicit-error behavior
//! for everything outside it.
//!
//! Tests that order by the key rely on uuid v7 creation order: toasty mints `#[auto]` Uuid
//! keys with `Uuid::now_v7()`, which sorts in creation order within a process.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, FieldRef, Repo, Resource, SortDir, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    published: bool,
    views: i64,
    rating: f64,
    subtitle: Option<String>,
}

mod common;
use common::Legacy;

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn seeded_repo() -> Repo {
    seeded_repo_with_ids().await.0
}

/// The seeded repo and the ids of its five rows, in creation order.
async fn seeded_repo_with_ids() -> (Repo, Vec<Uuid>) {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Legacy>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // (title, published, views, rating, subtitle)
    let rows: &[(&str, &str, &str, &str, Option<&str>)] = &[
        ("Alpha", "true", "100", "4.5", Some("first")),
        ("Beta", "true", "50", "3.0", None),
        ("Gamma", "false", "10", "2.5", Some("draft")),
        ("Alpaca", "true", "75", "5.0", None),
        ("Delta", "false", "200", "1.0", Some("draft")),
    ];
    let mut ids = Vec::new();
    for (title, published, views, rating, subtitle) in rows {
        let mut p = params(&[
            ("title", title),
            ("published", published),
            ("views", views),
            ("rating", rating),
        ]);
        if let Some(s) = subtitle {
            p.insert("subtitle".into(), s.to_string());
        }
        ids.push(repo.create::<Post>(&p).await.unwrap().id);
    }
    (repo, ids)
}

#[tokio::test]
async fn filter_eq_is_pushed_to_sql() {
    let repo = seeded_repo().await;
    let published = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(true))
        .all()
        .await
        .unwrap();
    assert_eq!(published.len(), 3);
    assert!(published.iter().all(|p| p.published));
}

#[tokio::test]
async fn filters_are_and_combined() {
    let repo = seeded_repo().await;
    let hot = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(true))
        .filter(Post::VIEWS.gt(60))
        .all()
        .await
        .unwrap();
    let titles: Vec<&str> = hot.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&"Alpha") && titles.contains(&"Alpaca"));
}

#[tokio::test]
async fn comparison_ops_on_numeric_fields() {
    let repo = seeded_repo().await;
    // i64: ge / lt.
    let mid = repo
        .query::<Post>()
        .filter(Post::VIEWS.ge(50))
        .filter(Post::VIEWS.lt(200))
        .count()
        .await
        .unwrap();
    assert_eq!(mid, 3); // 100, 50, 75
    // f64: le.
    let low_rated = repo
        .query::<Post>()
        .filter(Post::RATING.le(2.5))
        .count()
        .await
        .unwrap();
    assert_eq!(low_rated, 2); // 2.5, 1.0
}

#[tokio::test]
async fn ne_and_eq_on_text_and_option_columns() {
    let repo = seeded_repo().await;
    let not_alpha = repo
        .query::<Post>()
        .filter(Post::TITLE.ne("Alpha"))
        .count()
        .await
        .unwrap();
    assert_eq!(not_alpha, 4);
    // An Option<String> column compares against a plain &str.
    let drafts = repo
        .query::<Post>()
        .filter(Post::SUBTITLE.eq("draft"))
        .count()
        .await
        .unwrap();
    assert_eq!(drafts, 2);
}

#[tokio::test]
async fn like_matches_sql_patterns() {
    let repo = seeded_repo().await;
    let al = repo
        .query::<Post>()
        .filter(Post::TITLE.like("Al%"))
        .all()
        .await
        .unwrap();
    let titles: Vec<&str> = al.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&"Alpha") && titles.contains(&"Alpaca"));
}

/// A repo with one `Post` per title (the other columns are fillers).
async fn repo_with_titles(titles: &[&str]) -> Repo {
    let repo = Repo::builder()
        .register::<Post>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for t in titles {
        repo.create::<Post>(&params(&[
            ("title", t),
            ("published", "true"),
            ("views", "1"),
            ("rating", "1.0"),
        ]))
        .await
        .unwrap();
    }
    repo
}

async fn titles_matching(repo: &Repo, f: onrush_orm::Filter<Post>) -> Vec<String> {
    let mut titles: Vec<String> = repo
        .query::<Post>()
        .filter(f)
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.title)
        .collect();
    titles.sort();
    titles
}

#[tokio::test]
async fn contains_escapes_like_wildcards() {
    let repo =
        repo_with_titles(&["50% off", "500 off", "a_b", "axb", "back\\slash", "plain"]).await;
    assert_eq!(
        titles_matching(&repo, Post::TITLE.contains("50%")).await,
        ["50% off"]
    );
    assert_eq!(
        titles_matching(&repo, Post::TITLE.contains("a_b")).await,
        ["a_b"]
    );
    assert_eq!(
        titles_matching(&repo, Post::TITLE.contains("k\\s")).await,
        ["back\\slash"]
    );
    assert_eq!(
        titles_matching(&repo, Post::TITLE.starts_with("a_b")).await,
        ["a_b"]
    );
    assert_eq!(
        titles_matching(&repo, Post::TITLE.ends_with("% off")).await,
        ["50% off"]
    );
    // The raw `like` keeps its wildcards live.
    assert_eq!(
        titles_matching(&repo, Post::TITLE.like("a_b")).await,
        ["a_b", "axb"]
    );
    // The raw aggregate and bulk-write SQL escapes the same way (every row has views = 1).
    for (f, rows) in [
        (Post::TITLE.contains("50%"), 1),
        (Post::TITLE.starts_with("a_b"), 1),
        (Post::TITLE.contains("k\\s"), 1),
        (Post::TITLE.ends_with("% off"), 1),
        (Post::TITLE.like("a_b"), 2),
    ] {
        let sum = repo
            .query::<Post>()
            .filter(f)
            .sum(Post::VIEWS)
            .await
            .unwrap();
        assert_eq!(sum, Some(rows), "sum through the raw SQL path");
    }
    let deleted = repo
        .query::<Post>()
        .filter(Post::TITLE.contains("50%"))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(deleted, 1, "destroy_all removes only the literal `50%` row");
    assert_eq!(
        titles_matching(&repo, Post::TITLE.contains("off")).await,
        ["500 off"]
    );
}

#[tokio::test]
async fn icontains_and_ilike_fold_ascii_case_on_sqlite() {
    let repo = repo_with_titles(&["Hello World", "HELLO", "żółw", "ŻÓŁW"]).await;
    assert_eq!(
        titles_matching(&repo, Post::TITLE.icontains("hello")).await,
        ["HELLO", "Hello World"]
    );
    assert_eq!(
        titles_matching(&repo, Post::TITLE.ilike("hello%")).await,
        ["HELLO", "Hello World"]
    );
    // SQLite's LIKE folds ASCII only.
    assert_eq!(
        titles_matching(&repo, Post::TITLE.icontains("żółw")).await,
        ["żółw"]
    );
    // The rewrite reaches nested combinators and aggregates alike.
    let both = Post::TITLE
        .icontains("HELLO")
        .or(Post::TITLE.icontains("zzz"));
    assert_eq!(titles_matching(&repo, both).await.len(), 2);
    let n = repo
        .query::<Post>()
        .filter(Post::TITLE.icontains("hello"))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);
    let s = repo
        .query::<Post>()
        .filter(Post::TITLE.icontains("hello"))
        .sum(Post::VIEWS)
        .await
        .unwrap();
    assert_eq!(s, Some(2));
}

#[tokio::test]
async fn or_combines_filters_in_sql() {
    let repo = seeded_repo().await;
    // title = 'Alpha' OR views > 150 → Alpha (100 views) + Delta (200 views).
    let either = repo
        .query::<Post>()
        .filter(Post::TITLE.eq("Alpha").or(Post::VIEWS.gt(150)))
        .all()
        .await
        .unwrap();
    let titles: Vec<&str> = either.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&"Alpha") && titles.contains(&"Delta"));

    // An OR group AND-combines with further .filter(...) calls:
    // (title = 'Alpha' OR title = 'Delta') AND published.
    let published_of_those = repo
        .query::<Post>()
        .filter(Post::TITLE.eq("Alpha").or(Post::TITLE.eq("Delta")))
        .filter(Post::PUBLISHED.eq(true))
        .count()
        .await
        .unwrap();
    assert_eq!(published_of_those, 1); // only Alpha is published
}

#[tokio::test]
async fn any_of_and_all_of_combinators() {
    let repo = seeded_repo().await;
    // any_of = OR over a list (built at runtime, e.g. from user input).
    let n = repo
        .query::<Post>()
        .filter(onrush_orm::any_of([
            Post::TITLE.eq("Beta"),
            Post::TITLE.eq("Gamma"),
            Post::TITLE.eq("Nope"),
        ]))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);

    // Groups nest: (published AND views >= 75) OR title = 'Gamma'.
    let n = repo
        .query::<Post>()
        .filter(onrush_orm::any_of([
            onrush_orm::all_of([Post::PUBLISHED.eq(true), Post::VIEWS.ge(75)]),
            Post::TITLE.eq("Gamma"),
        ]))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 3); // Alpha(100, pub) + Alpaca(75, pub) + Gamma
}

#[tokio::test]
async fn empty_any_of_is_an_explicit_error() {
    let repo = seeded_repo().await;
    // An empty OR has no defined rows — loud error, not a silent match-all/none.
    let err = repo
        .query::<Post>()
        .filter(onrush_orm::any_of::<Post>([]))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(!err.is_public());
    assert!(err.to_string().contains("any_of"), "{err}");
    // all_of too, and on the count path as well.
    let err = repo
        .query::<Post>()
        .filter(onrush_orm::all_of::<Post>([]))
        .count()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("all_of"), "{err}");
}

#[tokio::test]
async fn is_null_and_is_not_null_on_nullable_columns() {
    let repo = seeded_repo().await;
    // subtitle IS NULL → Beta + Alpaca.
    let untitled = repo
        .query::<Post>()
        .filter(Post::SUBTITLE.is_null())
        .all()
        .await
        .unwrap();
    let titles: Vec<&str> = untitled.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(titles.len(), 2);
    assert!(titles.contains(&"Beta") && titles.contains(&"Alpaca"));

    // subtitle IS NOT NULL → the other three.
    let n = repo
        .query::<Post>()
        .filter(Post::SUBTITLE.is_not_null())
        .count()
        .await
        .unwrap();
    assert_eq!(n, 3);

    // NULL tests compose with OR like any other filter.
    let n = repo
        .query::<Post>()
        .filter(Post::SUBTITLE.is_null().or(Post::SUBTITLE.eq("first")))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn is_null_on_a_non_nullable_column_is_a_named_error() {
    let repo = seeded_repo().await;
    // Unreachable through the typed handles (`Post::TITLE.is_null()` doesn't
    // compile); a hand-built ref reports an explicit, named error at execution.
    let bogus: FieldRef<Post, Option<String>> = FieldRef::new("title");
    let err = repo
        .query::<Post>()
        .filter(bogus.is_null())
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(
        msg.contains("title") && msg.contains("not a nullable column"),
        "{msg}"
    );
}

#[tokio::test]
async fn in_list_matches_membership_in_sql() {
    let repo = seeded_repo().await;
    let some = repo
        .query::<Post>()
        .filter(Post::TITLE.is_in(["Alpha", "Gamma", "Nope"]))
        .all()
        .await
        .unwrap();
    assert_eq!(some.len(), 2);

    // Numeric columns too (i32 literals coerce like in `eq`).
    let n = repo
        .query::<Post>()
        .filter(Post::VIEWS.is_in([10, 50, 999]))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);

    // An Option<String> column accepts plain &str candidates.
    let n = repo
        .query::<Post>()
        .filter(Post::SUBTITLE.is_in(["draft"]))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn in_list_with_an_empty_list_matches_nothing() {
    let repo = seeded_repo().await;
    // SQL semantics (and Rails'): `IN ()` over nothing is false for every row —
    // expressed safely through Toasty's expression tree, not as invalid SQL.
    let none = repo
        .query::<Post>()
        .filter(Post::TITLE.is_in(Vec::<&str>::new()))
        .all()
        .await
        .unwrap();
    assert!(none.is_empty());
    let n = repo
        .query::<Post>()
        .filter(Post::VIEWS.is_in(Vec::<i64>::new()))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn is_in_is_an_alias_of_in_() {
    let repo = seeded_repo().await;
    let a = repo
        .query::<Post>()
        .filter(Post::TITLE.is_in(["Alpha", "Gamma", "Nope"]))
        .count()
        .await
        .unwrap();
    assert_eq!(a, 2);
    let n = repo
        .query::<Post>()
        .filter(Post::VIEWS.is_in(Vec::<i64>::new()))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 0, "empty is_in matches nothing");
}

#[tokio::test]
async fn is_not_in_is_pushed_to_sql() {
    let repo = seeded_repo().await;
    let rest = titles_matching(&repo, Post::TITLE.is_not_in(["Alpha", "Gamma", "Nope"])).await;
    assert_eq!(rest.len(), 3);
    assert!(!rest.iter().any(|t| t == "Alpha" || t == "Gamma"));

    // Numeric, and combined with other filters / combinators.
    let n = repo
        .query::<Post>()
        .filter(Post::VIEWS.is_not_in([10, 50]))
        .filter(Post::PUBLISHED.eq(true))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 2); // Alpha (100) and Alpaca (75)
    let n = repo
        .query::<Post>()
        .filter(Post::VIEWS.is_not_in([10, 50]).or(Post::TITLE.eq("Beta")))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 4);
}

#[tokio::test]
async fn is_not_in_with_an_empty_list_matches_everything() {
    let repo = seeded_repo().await;
    // Complement of `is_in([])` (nothing): everything, folded without a DB trip.
    let n = repo
        .query::<Post>()
        .filter(Post::TITLE.is_not_in(Vec::<&str>::new()))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 5);
    // Inside an OR it makes the whole group true; inside an AND it drops out.
    let n = repo
        .query::<Post>()
        .filter(
            Post::VIEWS
                .is_in(Vec::<i64>::new())
                .or(Post::TITLE.is_not_in(Vec::<&str>::new())),
        )
        .count()
        .await
        .unwrap();
    assert_eq!(n, 5);
    let n = repo
        .query::<Post>()
        .filter(
            Post::TITLE
                .is_not_in(Vec::<&str>::new())
                .and(Post::VIEWS.gt(60)),
        )
        .count()
        .await
        .unwrap();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn is_not_in_on_an_option_column_excludes_nulls_like_sql() {
    let repo = seeded_repo().await;
    // subtitle: Alpha "first", Beta NULL, Gamma "draft", Alpaca NULL, Delta "draft".
    // SQL three-valued logic: `NULL NOT IN ('draft')` is unknown, so the NULL rows
    // are NOT matched — only Alpha is.
    let rows = titles_matching(&repo, Post::SUBTITLE.is_not_in(["draft"])).await;
    assert_eq!(rows, vec!["Alpha".to_string()]);

    // Including the NULL rows is explicit.
    let mut rows = titles_matching(
        &repo,
        Post::SUBTITLE
            .is_not_in(["draft"])
            .or(Post::SUBTITLE.is_null()),
    )
    .await;
    rows.sort();
    assert_eq!(rows, vec!["Alpaca", "Alpha", "Beta"]);

    // An empty NOT IN is true for every row, NULL subtitles included.
    let n = repo
        .query::<Post>()
        .filter(Post::SUBTITLE.is_not_in(Vec::<&str>::new()))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 5);
}

#[tokio::test]
async fn order_by_with_tie_breaker() {
    let repo = seeded_repo().await;
    // published desc (true first), then views asc within each group.
    let ordered = repo
        .query::<Post>()
        .order_by(Post::PUBLISHED, SortDir::Desc)
        .order_by(Post::VIEWS, SortDir::Asc)
        .all()
        .await
        .unwrap();
    let views: Vec<i64> = ordered.iter().map(|p| p.views).collect();
    assert_eq!(views, vec![50, 75, 100, 10, 200]);
}

#[tokio::test]
async fn limit_and_offset_paginate() {
    let repo = seeded_repo().await;
    let page = |offset| {
        let repo = repo.clone();
        async move {
            repo.query::<Post>()
                .order_by(Post::VIEWS, SortDir::Desc)
                .limit(2)
                .offset(offset)
                .all()
                .await
                .unwrap()
                .iter()
                .map(|p| p.views)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(page(0).await, vec![200, 100]);
    assert_eq!(page(2).await, vec![75, 50]);
    assert_eq!(page(4).await, vec![10]);
}

#[tokio::test]
async fn first_returns_the_top_row() {
    let repo = seeded_repo().await;
    let top = repo
        .query::<Post>()
        .order_by(Post::VIEWS, SortDir::Desc)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(top.views, 200);
    // No match → None, not an error.
    let none = repo
        .query::<Post>()
        .filter(Post::VIEWS.gt(10_000))
        .first()
        .await
        .unwrap();
    assert!(none.is_none());
}

#[tokio::test]
async fn count_counts_matches_not_page_size() {
    let repo = seeded_repo().await;
    // `count` answers "how many match" — limit/offset/order don't apply.
    let n = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(true))
        .limit(1)
        .count()
        .await
        .unwrap();
    assert_eq!(n, 3);
}

#[tokio::test]
async fn offset_without_limit_is_an_explicit_error() {
    let repo = seeded_repo().await;
    // Toasty can't express OFFSET without LIMIT; the builder refuses loudly instead of
    // scanning or panicking.
    let err = repo.query::<Post>().offset(2).all().await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(!err.is_public());
    assert!(err.to_string().contains("offset"), "{err}");
    assert!(err.to_string().contains("limit"), "{err}");
}

#[tokio::test]
async fn hand_built_field_ref_with_a_typo_is_a_named_error() {
    let repo = seeded_repo().await;
    // The derived consts make this unreachable; a hand-built handle is checked at
    // execution and names both the model and the bogus column.
    let bogus: FieldRef<Post, String> = FieldRef::new("titel");
    let err = repo
        .query::<Post>()
        .filter(bogus.eq("x"))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(msg.contains("titel") && msg.contains("Post"), "{msg}");
}

#[tokio::test]
async fn models_without_a_query_bridge_report_query_unsupported() {
    let repo = seeded_repo().await;
    repo.create::<Legacy>(&params(&[("name", "old")]))
        .await
        .unwrap();
    // No silent in-memory fallback: the builder says exactly what's missing and why.
    let err = repo.query::<Legacy>().all().await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(
        msg.contains("Legacy") && msg.contains("no query bridge"),
        "{msg}"
    );
    assert!(msg.contains("derive(Resource)"), "{msg}");
    let err = repo.query::<Legacy>().count().await.unwrap_err();
    assert!(err.to_string().contains("no query bridge"));
}

// --- pagination (paginate → Page) --------------------------------------------------

#[tokio::test]
async fn paginate_windows_rows_and_reports_totals() {
    let repo = seeded_repo().await;
    // 5 posts, 2 per page → 3 pages (2, 2, 1). Order by views desc for a stable
    // window: [200, 100, 75, 50, 10].
    let p1 = repo
        .query::<Post>()
        .order_by(Post::VIEWS, SortDir::Desc)
        .paginate(1, 2)
        .await
        .unwrap();
    assert_eq!(
        p1.items.iter().map(|p| p.views).collect::<Vec<_>>(),
        vec![200, 100]
    );
    assert_eq!(p1.total, 5);
    assert_eq!((p1.page, p1.per_page), (1, 2));
    assert_eq!(p1.total_pages(), 3);
    assert!(p1.has_next() && !p1.has_prev());
    assert_eq!((p1.next_page(), p1.prev_page()), (Some(2), None));

    let p2 = repo
        .query::<Post>()
        .order_by(Post::VIEWS, SortDir::Desc)
        .paginate(2, 2)
        .await
        .unwrap();
    assert_eq!(
        p2.items.iter().map(|p| p.views).collect::<Vec<_>>(),
        vec![75, 50]
    );
    assert!(p2.has_next() && p2.has_prev());

    let p3 = repo
        .query::<Post>()
        .order_by(Post::VIEWS, SortDir::Desc)
        .paginate(3, 2)
        .await
        .unwrap();
    assert_eq!(
        p3.items.iter().map(|p| p.views).collect::<Vec<_>>(),
        vec![10]
    );
    assert!(!p3.has_next() && p3.has_prev());
    assert_eq!(p3.next_page(), None);
}

#[tokio::test]
async fn paginate_honors_filters_in_total_and_window() {
    let repo = seeded_repo().await;
    // Only published (Alpha 100, Beta 50, Alpaca 75) — the total counts the filtered
    // set, not the whole table.
    let page = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(true))
        .order_by(Post::VIEWS, SortDir::Desc)
        .paginate(1, 2)
        .await
        .unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.total_pages(), 2);
    assert_eq!(
        page.items.iter().map(|p| p.views).collect::<Vec<_>>(),
        vec![100, 75]
    );
}

#[tokio::test]
async fn paginate_past_the_end_is_empty_with_exact_total() {
    let repo = seeded_repo().await;
    let page = repo.query::<Post>().paginate(99, 2).await.unwrap();
    assert!(page.is_empty());
    assert_eq!(page.total, 5);
    assert_eq!(page.total_pages(), 3);
    assert!(!page.has_next() && page.has_prev());
}

#[tokio::test]
async fn paginate_clamps_zero_inputs_and_serializes_meta() {
    let repo = seeded_repo().await;
    // page 0 / per_page 0 are clamped to 1 (no such thing as page 0 or a 0-row page).
    let page = repo.query::<Post>().paginate(0, 0).await.unwrap();
    assert_eq!((page.page, page.per_page), (1, 1));
    assert_eq!(page.items.len(), 1);
    assert_eq!((page.total, page.total_pages()), (5, 5));

    // Serializes as `{ items: [...], meta: {...} }` with the derived flags.
    let json = serde_json::to_value(&page).unwrap();
    assert!(json["items"].is_array());
    assert_eq!(json["meta"]["total"], 5);
    assert_eq!(json["meta"]["total_pages"], 5);
    assert_eq!(json["meta"]["page"], 1);
    assert_eq!(json["meta"]["has_next"], true);
    assert_eq!(json["meta"]["has_prev"], false);
}

// --- typed field handles in the rest of the API -----------------------------------

#[tokio::test]
async fn field_refs_flow_through_changeset_and_find_by() {
    let repo = seeded_repo().await;

    // `cast` takes a tuple of handles of the model, and casts each value to its column type.
    let cs = Changeset::new()
        .cast(
            &params(&[("title", "Handle"), ("views", "7")]),
            (Post::TITLE, Post::VIEWS),
        )
        .validate_required(Post::TITLE);
    assert!(cs.is_valid());
    let post: Post = repo.create_with::<Post>(cs).await.unwrap();
    assert_eq!(post.title, "Handle");
    assert_eq!(post.views, 7);

    // `put` takes a handle and a value that fits its type.
    let cs = Changeset::new()
        .cast(&params(&[("title", "Put")]), Post::TITLE)
        .put(Post::VIEWS, 42i64);
    let post: Post = repo.create_with::<Post>(cs).await.unwrap();
    assert_eq!(post.views, 42);
}

#[derive(Clone, toasty::Model, Resource)]
struct Tagged {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    slug: String,
    #[unique]
    code: i64,
    #[unique]
    token: Uuid,
    #[unique]
    external: Option<String>,
}

#[tokio::test]
async fn find_by_accepts_a_field_ref() {
    let repo = Repo::builder()
        .register::<Tagged>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let token = Uuid::now_v7();
    let tagged = repo
        .create_with::<Tagged>(
            Changeset::new()
                .put(Tagged::SLUG, "hello")
                .put(Tagged::CODE, 7)
                .put(Tagged::TOKEN, token)
                .put(Tagged::EXTERNAL, Some("ext-1".to_string())),
        )
        .await
        .unwrap();
    // A second row with no external id: the lookup never matches `NULL`.
    repo.create_with::<Tagged>(
        Changeset::new()
            .put(Tagged::SLUG, "other")
            .put(Tagged::CODE, 8)
            .put(Tagged::TOKEN, Uuid::now_v7()),
    )
    .await
    .unwrap();

    // The typed form: the handle names the model (no turbofish), the value has the column type.
    let slug = String::from("hello");
    for found in [
        repo.find_by(Tagged::SLUG, "hello").await.unwrap(),
        repo.find_by(Tagged::SLUG, &slug).await.unwrap(),
        repo.find_by(Tagged::SLUG, slug.clone()).await.unwrap(),
        repo.find_by(Tagged::CODE, 7).await.unwrap(),
        repo.find_by(Tagged::TOKEN, token).await.unwrap(),
        // An `Option` column takes the inner type.
        repo.find_by(Tagged::EXTERNAL, "ext-1").await.unwrap(),
    ] {
        assert_eq!(found.map(|t| t.id), Some(tagged.id));
    }
    assert!(repo.find_by(Tagged::CODE, 9).await.unwrap().is_none());
    assert!(repo.find_by(Tagged::EXTERNAL, "").await.unwrap().is_none());

    // The run-time form takes a column name and text. Text that cannot be the column type
    // matches nothing; it is no error and no panic.
    assert!(
        repo.find_by_column::<Tagged>("slug", "hello")
            .await
            .unwrap()
            .is_some()
    );
    let text = token.to_string();
    assert!(
        repo.find_by_column::<Tagged>("token", &text)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        repo.find_by_column::<Tagged>("token", "not-a-uuid")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repo.find_by_column::<Tagged>("code", "seven")
            .await
            .unwrap()
            .is_none()
    );
    // The scoped and transactional forms take the same typed arguments.
    let in_tx = repo
        .transaction(async |tx| tx.find_by(Tagged::CODE, 7).await)
        .await
        .unwrap();
    assert_eq!(in_tx.map(|t| t.id), Some(tagged.id));
}

#[test]
fn field_refs_deref_into_validation_errors_get() {
    let mut errors = onrush_orm::ValidationErrors::new();
    errors.add("title", "can't be blank");
    // `ValidationErrors::get` keeps its `&str` signature (it lives in onrush-core);
    // the handle derefs into it.
    assert_eq!(
        errors.get(&Post::TITLE),
        Some(&["can't be blank".to_string()][..])
    );
    assert!(errors.get(&Post::VIEWS).is_none());
}

// --- deterministic windows: the primary key breaks ties ------------------------------

#[test]
fn derive_exposes_the_primary_key_columns() {
    assert_eq!(Post::primary_key_fields(), &["id"]);
    // A hand-written resource has no query bridge, hence no key to order by.
    assert!(Legacy::primary_key_fields().is_empty());
}

#[tokio::test]
async fn paginate_breaks_sort_ties_by_primary_key() {
    let (repo, seeded) = seeded_repo_with_ids().await;
    // `published` has only two distinct values, so the sort alone leaves ties; walking
    // one row per page must still visit every row once, ties in ascending id order.
    let mut ids = Vec::new();
    for page in 1..=5 {
        let p = repo
            .query::<Post>()
            .order_by(Post::PUBLISHED, SortDir::Desc)
            .paginate(page, 1)
            .await
            .unwrap();
        ids.extend(p.items.iter().map(|post| post.id));
    }
    assert_eq!(
        ids,
        vec![seeded[0], seeded[1], seeded[3], seeded[2], seeded[4]]
    );
}

#[tokio::test]
async fn unordered_paginate_and_first_follow_the_primary_key() {
    let (repo, seeded) = seeded_repo_with_ids().await;
    let page = repo.query::<Post>().paginate(1, 3).await.unwrap();
    assert_eq!(
        page.items.iter().map(|p| p.id).collect::<Vec<_>>(),
        vec![seeded[0], seeded[1], seeded[2]]
    );
    let first = repo
        .query::<Post>()
        .order_by(Post::PUBLISHED, SortDir::Desc)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.id, seeded[0]);
}

/// The sort column is indexed, so SQLite walks the index (backwards for DESC) and
/// returns ties in reverse rowid order unless the primary key breaks them explicitly.
#[derive(Clone, toasty::Model, Resource)]
struct Flag {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    on: bool,
}

#[tokio::test]
async fn indexed_sort_ties_and_unordered_pages_follow_the_primary_key() {
    let repo = Repo::builder()
        .register::<Flag>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut seeded = Vec::new();
    for n in 0..8 {
        let on = if n % 2 == 0 { "true" } else { "false" };
        seeded.push(
            repo.create::<Flag>(&params(&[("on", on)]))
                .await
                .unwrap()
                .id,
        );
    }
    let ids = |p: onrush_orm::Page<Flag>| p.items.into_iter().map(|f| f.id).collect::<Vec<_>>();
    let desc = repo
        .query::<Flag>()
        .order_by(Flag::ON, SortDir::Desc)
        .paginate(1, 8)
        .await
        .unwrap();
    assert_eq!(
        ids(desc),
        vec![
            seeded[0], seeded[2], seeded[4], seeded[6], seeded[1], seeded[3], seeded[5], seeded[7]
        ]
    );
    let first = repo
        .query::<Flag>()
        .order_by(Flag::ON, SortDir::Desc)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.id, seeded[0]);
}

#[tokio::test]
async fn raw_like_keeps_backslash_literal() {
    // Raw `like` has no ESCAPE clause: `\` is an ordinary character, not an escape.
    let repo = repo_with_titles(&["back\\slash", "a_b", "axb"]).await;
    assert_eq!(
        titles_matching(&repo, Post::TITLE.like("back\\slash")).await,
        ["back\\slash"]
    );
    assert!(
        titles_matching(&repo, Post::TITLE.like("a\\_b"))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn like_ops_are_refused_on_non_text_columns() {
    use onrush_orm::{FilterNode, FilterOp, FilterSpec, Value};
    let repo = seeded_repo().await;
    let ops = [
        FilterOp::Like,
        FilterOp::ILike,
        FilterOp::LikeEscaped,
        FilterOp::ILikeEscaped,
    ];
    for field in ["views", "published"] {
        for op in ops {
            let node = || {
                FilterNode::Cmp(FilterSpec {
                    field: if field == "views" {
                        "views"
                    } else {
                        "published"
                    },
                    op,
                    value: if field == "views" {
                        Value::Int(1)
                    } else {
                        Value::Bool(true)
                    },
                })
            };
            let ctx = format!("{field} {op:?}");
            let err = |e: onrush_orm::Error| e.to_string();
            let e = repo.query::<Post>().filter_dyn(node()).all().await;
            assert!(
                err(e.unwrap_err()).contains("not a text column"),
                "all {ctx}"
            );
            let e = repo.query::<Post>().filter_dyn(node()).count().await;
            assert!(
                err(e.unwrap_err()).contains("not a text column"),
                "count {ctx}"
            );
            let e = repo
                .query::<Post>()
                .filter_dyn(node())
                .sum(Post::VIEWS)
                .await;
            assert!(
                err(e.unwrap_err()).contains("not a text column"),
                "sum {ctx}"
            );
            let e = repo
                .query::<Post>()
                .filter_dyn(node())
                .update_all(Changeset::new().put(Post::VIEWS, 1))
                .await;
            assert!(
                err(e.unwrap_err()).contains("not a text column"),
                "update_all {ctx}"
            );
        }
    }
}
