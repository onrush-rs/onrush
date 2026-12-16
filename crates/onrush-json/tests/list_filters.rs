//! Operator filters on the client list (`filter[field][gt|ge|lt|le|ne|in]`) over every column
//! kind that has an order: integer, float, exact decimal, minor units and date-time. Runs on
//! `TEST_DATABASE_URL` (CI's `postgres` job) or in-memory SQLite. ADR 0012.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Decimal, Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::Value;
use tower::ServiceExt;

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_filter_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    qty: i64,
    weight: f64,
    price: Decimal,
    #[rush(decimal)]
    fee: i64,
    #[rush(datetime)]
    shipped_at: i64,
    live: bool,
    // A secret column: no operator may name it, or a range would be an oracle on it.
    #[rush(private)]
    cost: Option<Decimal>,
}

async fn setup() -> (tokio::sync::MutexGuard<'static, ()>, axum::Router) {
    setup_in(Config::for_test()).await
}

async fn setup_in(config: Config) -> (tokio::sync::MutexGuard<'static, ()>, axum::Router) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Item>()
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("could not connect to {url}: {e}"));
    let mut conn = repo.db().connection().await.unwrap();
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS json_filter_items")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&config, repo, PubSub::new());
    let app = JsonApi::new()
        .resource::<Item>("/api/items")
        .into_router()
        .layer(axum::Extension(shared(AllowAll)))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state);
    (guard, app)
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn names(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect()
}

/// JSON is a machine edge: the app zone changes nothing there. A zone-less date-time is UTC,
/// on a write and in a filter, and the output is epoch seconds (ADR 0030).
#[tokio::test]
async fn json_reads_a_zone_less_date_time_as_utc_whatever_the_app_zone() {
    let config = Config::for_test().with_time_zone("Europe/Warsaw").unwrap();
    let (_guard, app) = setup_in(config).await;
    let body = r#"{"name":"z","qty":1,"weight":0.5,"price":"1","fee":"1","shipped_at":"2026-07-04T14:00","live":true}"#;
    let (status, out) = send(&app, "POST", "/api/items", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert_eq!(
        out["shipped_at"], 1_783_173_600,
        "14:00 UTC, not 14:00 in Warsaw: {out}"
    );
    let (status, out) = send(
        &app,
        "GET",
        "/api/items?filter[shipped_at][ge]=2026-07-04T14:00",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(names(&out), ["z"]);
}

#[tokio::test]
async fn range_and_set_filters_on_every_ordered_column() {
    let (_guard, app) = setup().await;
    // a, b, c, d in every column's own order.
    for body in [
        r#"{"name":"a","qty":1,"weight":0.5,"price":"1.5","fee":"0.10","shipped_at":"2026-01-01","live":true}"#,
        r#"{"name":"b","qty":5,"weight":1.5,"price":"10","fee":"2.50","shipped_at":"2026-03-15T12:00","live":false}"#,
        r#"{"name":"c","qty":10,"weight":2.5,"price":"2","fee":"10","shipped_at":"2026-06-30","live":true}"#,
        r#"{"name":"d","qty":-3,"weight":-1.0,"price":"-4.25","fee":"-1.00","shipped_at":"2025-12-31T23:59:59","live":false}"#,
    ] {
        let (status, out) = send(&app, "POST", "/api/items", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{out}");
    }
    let q = |query: &'static str| {
        let app = app.clone();
        async move {
            let (status, body) =
                send(&app, "GET", &format!("/api/items?{query}&sort=name"), None).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            names(&body)
        }
    };
    // Integer.
    assert_eq!(q("filter[qty][gt]=1").await, ["b", "c"]);
    assert_eq!(q("filter[qty][ge]=1").await, ["a", "b", "c"]);
    assert_eq!(q("filter[qty][lt]=5").await, ["a", "d"]);
    assert_eq!(q("filter[qty][le]=5&filter[qty][gt]=-3").await, ["a", "b"]);
    assert_eq!(q("filter[qty][ne]=5").await, ["a", "c", "d"]);
    assert_eq!(q("filter[qty][in]=1,10,99").await, ["a", "c"]);
    // Float.
    assert_eq!(
        q("filter[weight][ge]=0.5&filter[weight][lt]=2.5").await,
        ["a", "b"]
    );
    // Exact decimal: numeric order, not text order ("10" after "2").
    assert_eq!(q("filter[price][gt]=2").await, ["b"]);
    assert_eq!(q("filter[price][le]=2.00").await, ["a", "c", "d"]);
    assert_eq!(q("filter[price][lt]=0").await, ["d"]);
    assert_eq!(q("filter[price][gt]=1.5&filter[price][lt]=10").await, ["c"]);
    // Minor units: the value is major units.
    assert_eq!(q("filter[fee][ge]=2.5").await, ["b", "c"]);
    assert_eq!(q("filter[fee]=0.1").await, ["a"]);
    assert_eq!(q("filter[fee][lt]=0").await, ["d"]);
    // Date-time: a date, a date-time or epoch seconds.
    assert_eq!(
        q("filter[shipped_at][ge]=2026-01-01").await,
        ["a", "b", "c"]
    );
    assert_eq!(
        q("filter[shipped_at][lt]=2026-03-15T12:00").await,
        ["a", "d"]
    );
    assert_eq!(q("filter[shipped_at][gt]=1782777600").await.len(), 0); // 2026-06-30T00:00Z
    assert_eq!(q("filter[shipped_at][ge]=1782777600").await, ["c"]);
    assert_eq!(q("filter[shipped_at]=2026-06-30").await, ["c"]);
    // Bool: only equality, negation and a list.
    assert_eq!(q("filter[live]=true").await, ["a", "c"]);
    assert_eq!(q("filter[live][ne]=true").await, ["b", "d"]);

    // Errors name the filter.
    for (uri, needle) in [
        ("/api/items?filter[qty][gt]=abc", "filter[qty][gt]"),
        ("/api/items?filter[weight][gt]=NaN", "filter[weight][gt]"),
        ("/api/items?filter[fee][gt]=1.234", "filter[fee][gt]"),
        (
            "/api/items?filter[shipped_at][lt]=yesterday",
            "filter[shipped_at][lt]",
        ),
        ("/api/items?filter[live][gt]=true", "filter[live][gt]"),
        ("/api/items?filter[qty][in]=", "filter[qty][in]"),
        (
            "/api/items?filter[nope][gt]=1",
            "not a sortable/filterable field",
        ),
        (
            "/api/items?filter[cost][gt]=0",
            "not a sortable/filterable field",
        ),
        (
            "/api/items?filter[cost][in]=1,2",
            "not a sortable/filterable field",
        ),
        (
            "/api/items?filter[cost][ne]=1",
            "not a sortable/filterable field",
        ),
    ] {
        let (status, body) = send(&app, "GET", uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert!(body.to_string().contains(needle), "{uri}: {body}");
    }
    let many: Vec<String> = (0..101).map(|n| n.to_string()).collect();
    let (status, body) = send(
        &app,
        "GET",
        &format!("/api/items?filter[qty][in]={}", many.join(",")),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("at most 100"));
}
