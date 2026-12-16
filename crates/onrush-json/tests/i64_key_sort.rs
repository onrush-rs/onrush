//! i64-subject test (U1b): "newest first" orders by the INTEGER primary key, so the
//! fixture stays `#[key] #[auto] id: i64` (a uuid key would make the order rest on
//! the minting scheme). The body runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and
//! the crate is built with `--features onrush-orm/postgres` (CI's `postgres` job). The URL is
//! only ever read here.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "u1b_json_sort_posts"]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
}

async fn app() -> Option<axum::Router> {
    // A blank TEST_DATABASE_URL means SQLite, like the onrush-mcp and onrush-auth harnesses.
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| "sqlite::memory:".into());
    let repo = match Repo::builder().register::<Post>().connect(&url).await {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return None;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement("DROP TABLE IF EXISTS u1b_json_sort_posts".to_string())
            .exec(&mut conn)
            .await
            .unwrap();
    }
    repo.sync_schema().await.unwrap();
    for title in ["a", "b", "c"] {
        let params = [("title".to_string(), title.to_string())]
            .into_iter()
            .collect();
        repo.create::<Post>(&params).await.unwrap();
    }
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    Some(
        JsonApi::new()
            .resource::<Post>("/posts")
            .into_router()
            .layer(axum::Extension(shared(AllowAll)))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                onrush_web::middleware::api_pipeline,
            ))
            .with_state(state),
    )
}

/// The most common ordering a paginated list needs — "newest first" — sorts by the
/// primary key, which is not a *writable* field. `queryable_fields` (a superset of the
/// writable `fields` schema entries) is what makes this work; `find_field` searching
/// only `fields` would 400 on `sort=-id`.
#[tokio::test]
async fn sort_by_the_key_column_works_even_though_it_is_not_writable() {
    let Some(app) = app().await else { return };
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/posts?sort=-id")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    assert_eq!(status, StatusCode::OK);
    let titles: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["c", "b", "a"]); // insertion order c,b,a reversed by id desc
}
