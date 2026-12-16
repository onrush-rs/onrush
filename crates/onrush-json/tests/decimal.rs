//! An exact `Decimal` field on the JSON edge: it travels as a string (never a JSON float),
//! the OpenAPI schema says so, a JSON float is refused by name, and a typed action takes a
//! decimal argument. Runs on `TEST_DATABASE_URL` (CI's `postgres` job) or in-memory SQLite.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionInput, Changeset, Decimal, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Take an amount off the price.
#[derive(ActionInput)]
struct Discount {
    /// The amount to subtract.
    #[rush(min = 0.01)]
    amount: Decimal,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_dec_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    /// The unit price.
    #[rush(required, min = 0.01, max = "99999.99")]
    price: Decimal,
    rate: Option<Decimal>,
}

#[actions]
impl Item {
    /// Subtract a discount.
    #[action]
    fn discount(&self, input: &Discount) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::PRICE, self.price - input.amount))
    }
}

async fn setup() -> (tokio::sync::MutexGuard<'static, ()>, axum::Router) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Item>()
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("could not connect to {url}: {e}"));
    let mut conn = repo.db().connection().await.unwrap();
    let _ = toasty::sql::statement("DROP TABLE IF EXISTS json_dec_items")
        .exec(&mut conn)
        .await;
    drop(conn);
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let app = JsonApi::new()
        .resource::<Item>("/api/items")
        .openapi("/api/openapi.json")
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
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn a_decimal_is_a_json_string_both_ways() {
    let (_guard, app) = setup().await;
    let (status, created) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"mug","price":"19.90","rate":"0.0725"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    // A string out, scale kept; never a JSON number.
    assert_eq!(created["price"], json!("19.90"));
    assert_eq!(created["rate"], json!("0.0725"));
    let id = created["id"].as_str().unwrap().to_string();

    let (_, shown) = send(&app, "GET", &format!("/api/items/{id}"), None).await;
    assert_eq!(shown["price"], json!("19.90"));
    let (_, listed) = send(&app, "GET", "/api/items", None).await;
    assert_eq!(listed["items"][0]["price"], json!("19.90"));

    // An integer JSON number is exact and accepted.
    let (status, updated) = send(
        &app,
        "PATCH",
        &format!("/api/items/{id}"),
        Some(r#"{"price":20}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["price"], json!("20"));

    // Read back and write back the same string: no drift.
    let (status, again) = send(
        &app,
        "PUT",
        &format!("/api/items/{id}"),
        Some(r#"{"name":"mug","price":"20","rate":"0.0725"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["rate"], json!("0.0725"));
}

#[tokio::test]
async fn a_json_float_is_refused_by_name_and_junk_is_a_422() {
    let (_guard, app) = setup().await;
    let (status, body) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"mug","price":19.99}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let text = body.to_string();
    assert!(
        text.contains("price") && text.contains("JSON string"),
        "{text}"
    );
    // A float for the nullable field is refused too.
    let (status, _) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"mug","price":"1","rate":0.5}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A bad string is the usual 422 with a keyed field error.
    let (status, body) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"mug","price":"abc"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("not a valid decimal"), "{body}");
    let (status, body) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"mug","price":"-1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn a_decimal_action_argument_is_a_string_and_refuses_a_float() {
    let (_guard, app) = setup().await;
    let (_, created) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"mug","price":"19.99"}"#),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let (status, done) = send(
        &app,
        "POST",
        &format!("/api/items/{id}/discount"),
        Some(r#"{"amount":"0.01"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["price"], json!("19.98"));
    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/items/{id}/discount"),
        Some(r#"{"amount":0.01}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_schema_and_openapi_describe_a_decimal_string() {
    let (_guard, app) = setup().await;
    let (status, doc) = send(&app, "GET", "/api/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    let text = doc.to_string();
    assert!(text.contains(r#""format":"decimal""#), "{text}");
    let schemas = &doc["components"]["schemas"];
    // What a client sends: a pattern-checked string, the bound in words (a string has no
    // `minimum`), the author's doc first.
    let input = &schemas["ItemCreate"]["properties"]["price"];
    assert_eq!(input["type"], "string", "{input}");
    assert_eq!(input["format"], "decimal");
    assert!(input["pattern"].as_str().unwrap().contains(r"\d"));
    assert!(input.get("minimum").is_none(), "{input}");
    // The exact bounds, machine-readable, as OpenAPI extensions.
    assert_eq!(input["x-minimum"], "0.01", "{input}");
    assert_eq!(input["x-maximum"], "99999.99", "{input}");
    let words = input["description"].as_str().unwrap();
    assert!(words.starts_with("The unit price."), "{words}");
    assert!(words.contains("at least 0.01"), "{words}");
    assert!(words.contains("at most 99999.99"), "{words}");
    // What a client reads: a decimal string, nullable for an `Option` field.
    let output = &schemas["ItemOutput"]["properties"];
    assert_eq!(output["price"]["type"], "string");
    assert_eq!(output["price"]["format"], "decimal");
    assert_eq!(output["rate"]["type"], json!(["string", "null"]));
    let (_, schema) = send(&app, "GET", "/api/items/schema", None).await;
    let fields = schema["fields"].as_array().unwrap();
    let price = fields.iter().find(|f| f["name"] == "price").unwrap();
    assert_eq!(price["type"], "numeric", "{price}");
    // A bound is a string in `/schema`, like the value that it bounds.
    let bounds = price["constraints"].to_string();
    assert!(bounds.contains(r#"{"min":"0.01"}"#), "{bounds}");
    assert!(bounds.contains(r#"{"max":"99999.99"}"#), "{bounds}");
}

/// A fractional bound is enforced exactly on the JSON edge, and the action input too.
#[tokio::test]
async fn a_fractional_bound_is_a_422_below_and_above() {
    let (_guard, app) = setup().await;
    for (price, ok) in [
        ("0.01", true),
        ("0.009", false),
        ("0.0099999999999999999999999999", false),
        ("99999.99", true),
        ("99999.990", true),
        ("99999.991", false),
    ] {
        let body = format!(r#"{{"name":"mug","price":"{price}"}}"#);
        let (status, out) = send(&app, "POST", "/api/items", Some(&body)).await;
        if ok {
            assert_eq!(status, StatusCode::CREATED, "{price}: {out}");
        } else {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{price}: {out}");
            assert!(out.to_string().contains("must be"), "{price}: {out}");
        }
    }
    let (_, created) = send(
        &app,
        "POST",
        "/api/items",
        Some(r#"{"name":"cup","price":"5"}"#),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let (status, out) = send(
        &app,
        "POST",
        &format!("/api/items/{id}/discount"),
        Some(r#"{"amount":"0.009"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
}

/// `filter[price]` and `sort=price` from a client: the same exact answer on SQLite (text) and
/// PostgreSQL (`numeric`). `1.5` finds `1.50`, and the sort is numeric.
#[tokio::test]
async fn a_client_filter_or_sort_on_a_decimal_is_exact() {
    let (_guard, app) = setup().await;
    for (name, price) in [("ten", "10"), ("two", "2"), ("half", "1.50")] {
        let body = format!(r#"{{"name":"{name}","price":"{price}"}}"#);
        let (status, _) = send(&app, "POST", "/api/items", Some(&body)).await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let names = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"))
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect()
    };
    let get = |uri: &'static str| {
        let app = app.clone();
        async move { send(&app, "GET", uri, None).await }
    };
    let (status, filtered) = get("/api/items?filter[price]=1.5").await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(names(&filtered), ["half"]);
    assert_eq!(filtered["items"][0]["price"], json!("1.50"));
    let (_, sorted) = get("/api/items?sort=price").await;
    assert_eq!(names(&sorted), ["half", "two", "ten"]);
    let (_, sorted) = get("/api/items?sort=-price").await;
    assert_eq!(names(&sorted), ["ten", "two", "half"]);
    // A decimal beside a text filter.
    let (status, both) = get("/api/items?filter[name]=two&filter[price]=2").await;
    assert_eq!(status, StatusCode::OK, "{both}");
    assert_eq!(names(&both), ["two"]);
    // Operators: a range, a negation and a list.
    let (_, range) = get("/api/items?filter[price][gt]=1.5&filter[price][lt]=10&sort=price").await;
    assert_eq!(names(&range), ["two"], "{range}");
    let (_, ge) = get("/api/items?filter[price][ge]=2&sort=price").await;
    assert_eq!(names(&ge), ["two", "ten"]);
    let (_, ne) = get("/api/items?filter[price][ne]=2.00&sort=price").await;
    assert_eq!(names(&ne), ["half", "ten"]);
    let (_, many) = get("/api/items?filter[price][in]=10,1.500&sort=price").await;
    assert_eq!(names(&many), ["half", "ten"]);
    // The paginated total follows the filter.
    let (_, page) = get("/api/items?filter[price][ge]=2&per_page=1").await;
    assert_eq!(page["meta"]["total"], 2, "{page}");
    // A bad value and an operator the type lacks are a 400 that names the filter.
    for (uri, needle) in [
        ("/api/items?filter[price][gt]=abc", "filter[price][gt]"),
        ("/api/items?filter[name][gt]=a", "filter[name][gt]"),
        ("/api/items?filter[price][in]=1,x", "filter[price][in]"),
        (
            "/api/items?filter[price][like]=1",
            "not a supported operator",
        ),
    ] {
        let (status, body) = get(uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert!(body.to_string().contains(needle), "{uri}: {body}");
    }
}

/// The OpenAPI list operation documents the filters: one query parameter per field and operator.
#[tokio::test]
async fn the_openapi_list_operation_documents_the_filter_operators() {
    let (_guard, app) = setup().await;
    let (_, doc) = send(&app, "GET", "/api/openapi.json", None).await;
    let params = doc["paths"]["/api/items"]["get"]["parameters"]
        .as_array()
        .unwrap();
    let find = |name: &str| params.iter().find(|p| p["name"] == name);
    for name in [
        "filter[price]",
        "filter[price][gt]",
        "filter[price][ge]",
        "filter[price][lt]",
        "filter[price][le]",
        "filter[price][ne]",
        "filter[price][in]",
        "filter[name][contains]",
    ] {
        let param = find(name).unwrap_or_else(|| panic!("{name} is not documented"));
        assert_eq!(param["in"], "query");
    }
    assert_eq!(
        find("filter[price][gt]").unwrap()["schema"]["format"],
        "decimal"
    );
    // A text field has no range.
    assert!(find("filter[name][gt]").is_none());
}
