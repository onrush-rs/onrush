//! The **runtime-validated** query escape hatch (`Query::filter_dyn`/`order_by_dyn`,
//! `ActorRepo::owner_filter_node`) — the compile-time `FieldRef` API can't be used by
//! a caller building a query from request data (an HTTP query string) whose field
//! name isn't known until runtime. This mirrors `Repo::find_by`'s existing
//! runtime-string pattern, extended to the full `Query` builder (filters, sort,
//! pagination), and is what `onrush-json`'s `list` endpoint is built on
//! (PRODUCT-GAPS-2026-07.md G-5).

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, FilterNode, FilterOp, FilterSpec, Repo, Resource, SortDir, Value, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    views: i64,
    published: bool,
}

#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    author_id: i64,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup_posts() -> Repo {
    let repo = Repo::builder()
        .register::<Post>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for (title, views, published) in [
        ("a", "10", "true"),
        ("b", "30", "false"),
        ("c", "20", "true"),
    ] {
        repo.create::<Post>(&params(&[
            ("title", title),
            ("views", views),
            ("published", published),
        ]))
        .await
        .unwrap();
    }
    repo
}

fn eq_filter(field: &'static str, value: Value) -> FilterNode {
    FilterNode::Cmp(FilterSpec {
        field,
        op: FilterOp::Eq,
        value,
    })
}

#[tokio::test]
async fn filter_dyn_matches_the_typed_filter_it_mirrors() {
    let repo = setup_posts().await;
    let dynamic = repo
        .query::<Post>()
        .filter_dyn(eq_filter("published", Value::Bool(true)))
        .all()
        .await
        .unwrap();
    let typed = repo
        .query::<Post>()
        .filter(Post::PUBLISHED.eq(true))
        .all()
        .await
        .unwrap();
    assert_eq!(dynamic.len(), 2);
    assert_eq!(
        dynamic.iter().map(|p| p.id).collect::<Vec<_>>(),
        typed.iter().map(|p| p.id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn order_by_dyn_matches_the_typed_order_it_mirrors() {
    let repo = setup_posts().await;
    let dynamic = repo
        .query::<Post>()
        .order_by_dyn("views", SortDir::Desc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        dynamic.iter().map(|p| p.views).collect::<Vec<_>>(),
        vec![30, 20, 10]
    );
}

#[tokio::test]
async fn filter_dyn_and_order_by_dyn_compose_with_pagination() {
    let repo = setup_posts().await;
    let page = repo
        .query::<Post>()
        .filter_dyn(eq_filter("published", Value::Bool(true)))
        .order_by_dyn("views", SortDir::Asc)
        .paginate(1, 1)
        .await
        .unwrap();
    assert_eq!(page.total, 2); // "a" (10) and "c" (20) are published
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].title, "a"); // lowest views first
    assert_eq!(page.total_pages(), 2);
}

#[tokio::test]
async fn an_unknown_dynamic_field_is_a_named_error_not_a_panic() {
    let repo = setup_posts().await;
    // `filter_dyn` skips the compile-time FieldRef check by design — the runtime
    // `rush_query` bridge must still reject a nonexistent column, not panic or
    // silently ignore it.
    let err = repo
        .query::<Post>()
        .filter_dyn(eq_filter("no_such_field", Value::Bool(true)))
        .all()
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("no_such_field"), "{msg}");
}

#[tokio::test]
async fn owner_filter_node_scopes_a_query_to_the_actor() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.as_actor(Actor::user(1))
        .create::<Note>(&params(&[("title", "mine")]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "theirs")]))
        .await
        .unwrap();

    let node = repo
        .as_actor(Actor::user(1))
        .owner_filter_node::<Note>()
        .unwrap();
    let mine = repo.query::<Note>().filter_dyn(node).all().await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].title, "mine");
}

#[tokio::test]
async fn owner_filter_node_composes_with_a_request_filter_and_pagination() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for title in ["a", "b", "c"] {
        repo.as_actor(Actor::user(1))
            .create::<Note>(&params(&[("title", title)]))
            .await
            .unwrap();
    }
    repo.as_actor(Actor::user(2))
        .create::<Note>(&params(&[("title", "a")])) // same title, different owner
        .await
        .unwrap();

    let owner_filter = repo
        .as_actor(Actor::user(1))
        .owner_filter_node::<Note>()
        .unwrap();
    let page = repo
        .query::<Note>()
        .filter_dyn(owner_filter)
        .filter_dyn(eq_filter("title", Value::Text("a".to_string())))
        .paginate(1, 10)
        .await
        .unwrap();
    // Only user 1's "a", not user 2's — the owner filter and the request filter
    // both applied, AND-combined, entirely in SQL.
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].title, "a");
}

#[tokio::test]
async fn owner_filter_node_is_refused_for_the_system_actor() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let err = repo
        .as_actor(Actor::System)
        .owner_filter_node::<Note>()
        .unwrap_err();
    assert!(err.to_string().contains("System"), "{err}");
}

#[tokio::test]
async fn owner_filter_node_denies_a_resource_with_no_owner_column() {
    #[derive(Clone, toasty::Model, Resource)]
    struct Public {
        #[key]
        #[auto]
        id: Uuid,
        #[rush(required)]
        name: String,
    }
    let repo = Repo::builder()
        .register::<Public>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // Not actor-aware at all — `admit` denies before `owner_field` is even checked.
    assert!(
        repo.as_actor(Actor::user(1))
            .owner_filter_node::<Public>()
            .is_err()
    );
}

#[tokio::test]
async fn list_query_contains_is_a_case_insensitive_escaped_substring() {
    use onrush_orm::ListQuery;
    let repo = setup_posts().await;
    repo.create::<Post>(&params(&[
        ("title", "50% Off"),
        ("views", "1"),
        ("published", "true"),
    ]))
    .await
    .unwrap();
    let titles = |q: ListQuery| {
        let repo = repo.clone();
        async move {
            let page = q.apply(repo.query::<Post>()).all().await.unwrap();
            page.into_iter().map(|p| p.title).collect::<Vec<_>>()
        }
    };
    let parse = |k: &str, v: &str| {
        ListQuery::parse::<Post>(&params(&[(k, v)]), 25, 100).map_err(|e| e.to_string())
    };
    assert_eq!(
        titles(parse("filter[title][contains]", "OFF").unwrap()).await,
        ["50% Off"]
    );
    assert_eq!(
        titles(parse("filter[title][contains]", "50%").unwrap()).await,
        ["50% Off"]
    );
    // `%` is literal: no title contains "a%c".
    assert!(
        titles(parse("filter[title][contains]", "a%c").unwrap())
            .await
            .is_empty()
    );
    // Refusals.
    let err = parse("filter[views][contains]", "1").unwrap_err();
    assert!(err.contains("text field"), "{err}");
    // A text field has no order for a client (ADR 0012), and an unknown operator is named.
    let err = parse("filter[title][gt]", "a").unwrap_err();
    assert!(
        err.contains("needs a number, decimal or date-time field"),
        "{err}"
    );
    let err = parse("filter[title][like]", "a").unwrap_err();
    assert!(err.contains("not a supported operator"), "{err}");
    assert!(parse("filter[nope][contains]", "a").is_err());
}
