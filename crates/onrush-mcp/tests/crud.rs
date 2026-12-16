//! End-to-end tests for the Resource-CRUD bridge (`Mcp::resource::<R>()`): an onrush
//! Resource's actions exposed as MCP tools, including the secure-by-default authorization.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min_length = 3)]
    title: String,
    body: String,
    published: bool,
}

#[derive(Clone, toasty::Model, Resource)]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(decimal)]
    price: i64,
    #[rush(datetime)]
    starts_at: i64,
}

async fn test_state() -> AppState {
    onrush_test::app_state()
        .register::<Post>()
        .register::<Product>()
        .build()
        .await
}

/// An MCP endpoint exposing `Post`, with `AllowAll` installed (a deliberately open policy).
fn open_app(state: AppState) -> Router {
    Mcp::new("crud-test")
        .resource::<Post>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state)
}

/// The same endpoint with **no** policy installed (secure by default → denies).
fn no_policy_app(state: AppState) -> Router {
    Mcp::new("crud-test")
        .resource::<Post>()
        .routes("/mcp")
        .with_state(state)
}

async fn rpc(app: &Router, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Merge the required per-request `_meta` into `params` — every request needs this now that
/// MCP has no `initialize` handshake (2026-07-28 statelessness).
fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

fn call(name: &str, args: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": with_meta(json!({ "name": name, "arguments": args })) })
}

#[tokio::test]
async fn lists_one_tool_per_action_with_schema_and_hints() {
    let app = open_app(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for expected in [
        "post_create",
        "post_list",
        "post_show",
        "post_update",
        "post_destroy",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }

    let create = tools.iter().find(|t| t["name"] == "post_create").unwrap();
    assert_eq!(create["inputSchema"]["properties"]["title"]["minLength"], 3);
    assert_eq!(create["inputSchema"]["required"], json!(["title"]));
    assert_eq!(create["annotations"]["readOnlyHint"], false);

    let update = tools.iter().find(|t| t["name"] == "post_update").unwrap();
    assert_eq!(update["inputSchema"]["required"], json!(["id"]));
    assert_eq!(update["inputSchema"]["properties"]["title"]["minLength"], 3);

    let list = tools.iter().find(|t| t["name"] == "post_list").unwrap();
    assert_eq!(list["annotations"]["readOnlyHint"], true);

    let destroy = tools.iter().find(|t| t["name"] == "post_destroy").unwrap();
    assert_eq!(destroy["annotations"]["destructiveHint"], true);
}

#[tokio::test]
async fn create_list_show_round_trip() {
    let app = open_app(test_state().await);

    let created = rpc(
        &app,
        call(
            "post_create",
            json!({ "title": "Hello", "body": "world", "published": true }),
        ),
    )
    .await;
    assert_eq!(created["result"]["isError"], false);
    let id = created["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(created["result"]["structuredContent"]["title"], "Hello");

    let listed = rpc(&app, call("post_list", json!({}))).await;
    assert_eq!(
        listed["result"]["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let shown = rpc(&app, call("post_show", json!({ "id": id }))).await;
    assert_eq!(shown["result"]["structuredContent"]["title"], "Hello");
}

#[tokio::test]
async fn validation_failure_is_a_tool_error() {
    let app = open_app(test_state().await);
    // `title` has min_length = 3; a shorter one fails validation as a tool error (not a crash).
    let r = rpc(
        &app,
        call("post_create", json!({ "title": "ab", "body": "x" })),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
}

#[tokio::test]
async fn no_policy_denies_every_call() {
    let app = no_policy_app(test_state().await);
    // With no Policy installed, the edge authorization denies — secure by default.
    let r = rpc(
        &app,
        call("post_create", json!({ "title": "Hello", "body": "x" })),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);

    // …and a read is denied too.
    let r = rpc(&app, call("post_list", json!({}))).await;
    assert_eq!(r["result"]["isError"], true);
}

#[tokio::test]
async fn list_pages_are_bounded_and_reject_unrepresentable_offsets() {
    let state = test_state().await;
    for n in 0..105 {
        let params = [("title".to_string(), format!("Post {n}"))].into();
        state.repo().create::<Post>(&params).await.unwrap();
    }
    let app = open_app(state);
    let first = rpc(&app, call("post_list", json!({}))).await;
    let content = &first["result"]["structuredContent"];
    assert_eq!(content["items"].as_array().unwrap().len(), 50);
    assert_eq!(content["meta"]["total"], 105);
    let second = rpc(&app, call("post_list", json!({"page": 2, "per_page": 100}))).await;
    assert_eq!(
        second["result"]["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    let bad = rpc(&app, call("post_list", json!({"page": usize::MAX}))).await;
    assert_eq!(bad["result"]["isError"], true);
}

/// Decimals and datetimes read back in the shape the input accepts, so an agent that reads a
/// record and writes the value back leaves the stored integers untouched (no 100x drift).
#[tokio::test]
async fn decimal_and_datetime_round_trip_without_drift() {
    let state = test_state().await;
    let app = Mcp::new("crud-test")
        .resource::<Product>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());

    let created = rpc(
        &app,
        call(
            "product_create",
            json!({ "name": "Mug", "price": "19.99", "starts_at": "2026-07-04T12:00:05" }),
        ),
    )
    .await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    let out = &created["result"]["structuredContent"];
    assert_eq!(out["price"], "19.99");
    assert_eq!(out["starts_at"], "2026-07-04T12:00:05Z");
    let id: Uuid = out["id"].as_str().unwrap().parse().unwrap();

    // Read, then write the same values straight back.
    let shown = rpc(&app, call("product_show", json!({ "id": id.to_string() }))).await;
    let read = &shown["result"]["structuredContent"];
    let updated = rpc(
        &app,
        call(
            "product_update",
            json!({ "id": id.to_string(), "price": read["price"], "starts_at": read["starts_at"] }),
        ),
    )
    .await;
    assert_eq!(updated["result"]["isError"], false, "{updated}");

    let stored = state.repo().fetch::<Product>(id).await.unwrap().unwrap();
    assert_eq!(stored.price, 1999);
    assert_eq!(stored.starts_at, 1_783_166_405);

    let listed = rpc(&app, call("product_list", json!({}))).await;
    assert_eq!(
        listed["result"]["structuredContent"]["items"][0]["price"],
        "19.99"
    );

    let tools = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let create = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "product_create")
        .unwrap();
    let price = &create["inputSchema"]["properties"]["price"];
    assert_eq!(price["pattern"], r"^-?\d+(\.\d{1,2})?$");
    assert!(price["description"].as_str().unwrap().contains("19.99"));
}

/// The `i64`-keyed fixtures whose schemas are the subject of a test below (`Post`'s whole
/// `tools/list` pinned byte-for-byte, `Ticket`'s `{"type":"integer"}` key filter). They run on
/// the `TEST_DATABASE_URL` backend (see `common::backend_state`), and have their own tables so
/// they never collide with another fixture on a shared PostgreSQL database.
mod i64_fixtures {
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "u1b_mcp_i64_posts"]
    pub struct Post {
        #[key]
        #[auto]
        id: i64,
        #[rush(required, min_length = 3)]
        title: String,
        body: String,
        published: bool,
    }

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "u1b_mcp_i64_tickets"]
    pub struct Ticket {
        #[key]
        #[auto]
        id: i64,
        #[rush(required)]
        label: String,
        #[unique]
        external_id: onrush_orm::uuid::Uuid,
        parent_ref: Option<onrush_orm::uuid::Uuid>,
    }
}

/// The `i64` fixtures' state: `None` = skip (PostgreSQL requested without its driver).
async fn i64_state() -> Option<AppState> {
    common::backend_state(
        onrush_orm::Repo::builder()
            .register::<i64_fixtures::Post>()
            .register::<i64_fixtures::Ticket>(),
        &["u1b_mcp_i64_posts", "u1b_mcp_i64_tickets"],
    )
    .await
}

/// The whole `tools/list` result of the i64 `Post` fixture, pinned byte-for-byte (compact
/// JSON). Captured before K2 changed the schema code: an i64 app's tool schemas must not move,
/// except by a CHANGELOG "Behaviour change" (B1 added `contains` to the list filter schema).
const POST_TOOLS_GOLDEN: &str = r##"[{"annotations":{"destructiveHint":false,"readOnlyHint":false},"description":"Create a Post","inputSchema":{"properties":{"body":{"type":"string"},"published":{"type":"boolean"},"title":{"minLength":3,"type":"string"}},"required":["title"],"type":"object"},"name":"post_create"},{"annotations":{"destructiveHint":false,"readOnlyHint":true},"description":"List Post records","inputSchema":{"properties":{"filter":{"additionalProperties":false,"description":"Filters, ANDed together: {field: value} is an exact match; {field: {op: value}} applies an operator: ne, in (a list), gt, ge, lt, le on number, decimal and date-time fields (a range is {gt: 5, lt: 10}), contains on text fields (case-insensitive substring).","properties":{"body":{"anyOf":[{"type":"string"},{"additionalProperties":false,"description":"Operators, ANDed: ne, in, gt, ge, lt, le (number, decimal and date-time fields), contains (text fields).","minProperties":1,"properties":{"contains":{"description":"Case-insensitive substring match (ASCII-only case folding on SQLite).","type":"string"},"in":{"description":"Matches any of the values.","items":{"type":"string"},"maxItems":100,"minItems":1,"type":"array"},"ne":{"type":"string"}},"type":"object"}]},"id":{"anyOf":[{"type":"integer"},{"additionalProperties":false,"description":"Operators, ANDed: ne, in, gt, ge, lt, le (number, decimal and date-time fields), contains (text fields).","minProperties":1,"properties":{"ge":{"type":"integer"},"gt":{"type":"integer"},"in":{"description":"Matches any of the values.","items":{"type":"integer"},"maxItems":100,"minItems":1,"type":"array"},"le":{"type":"integer"},"lt":{"type":"integer"},"ne":{"type":"integer"}},"type":"object"}]},"published":{"anyOf":[{"type":"boolean"},{"additionalProperties":false,"description":"Operators, ANDed: ne, in, gt, ge, lt, le (number, decimal and date-time fields), contains (text fields).","minProperties":1,"properties":{"in":{"description":"Matches any of the values.","items":{"type":"boolean"},"maxItems":100,"minItems":1,"type":"array"},"ne":{"type":"boolean"}},"type":"object"}]},"title":{"anyOf":[{"type":"string"},{"additionalProperties":false,"description":"Operators, ANDed: ne, in, gt, ge, lt, le (number, decimal and date-time fields), contains (text fields).","minProperties":1,"properties":{"contains":{"description":"Case-insensitive substring match (ASCII-only case folding on SQLite).","type":"string"},"in":{"description":"Matches any of the values.","items":{"type":"string"},"maxItems":100,"minItems":1,"type":"array"},"ne":{"type":"string"}},"type":"object"}]}},"type":"object"},"page":{"default":1,"minimum":1,"type":"integer"},"per_page":{"default":50,"maximum":100,"minimum":1,"type":"integer"},"sort":{"description":"Field to sort by; prefix with `-` for descending. Ties break by primary key, so paging is stable.","enum":["id","-id","title","-title","body","-body","published","-published"],"type":"string"}},"required":[],"type":"object"},"name":"post_list"},{"annotations":{"destructiveHint":false,"readOnlyHint":true},"description":"Fetch a Post by id","inputSchema":{"properties":{"id":{"description":"The record id","type":"integer"}},"required":["id"],"type":"object"},"name":"post_show"},{"annotations":{"destructiveHint":false,"readOnlyHint":false},"description":"Update a Post by id (partial update: fields you leave out keep their stored value)","inputSchema":{"properties":{"body":{"type":"string"},"id":{"description":"The record id","type":"integer"},"published":{"type":"boolean"},"title":{"minLength":3,"type":"string"}},"required":["id"],"type":"object"},"name":"post_update"},{"annotations":{"destructiveHint":true,"readOnlyHint":false},"description":"Delete a Post by id","inputSchema":{"properties":{"id":{"description":"The record id","type":"integer"}},"required":["id"],"type":"object"},"name":"post_destroy"}]"##;

#[tokio::test]
async fn i64_fixture_tools_list_is_frozen() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(state) = i64_state().await else {
        return;
    };
    let app = Mcp::new("crud-test")
        .resource::<i64_fixtures::Post>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(
        serde_json::to_string(&resp["result"]["tools"]).unwrap(),
        POST_TOOLS_GOLDEN
    );
}

/// A uuid-keyed twin of `i64_fixtures::Ticket` (same columns, same tool names), so the uuid
/// columns' schemas are pinned for a uuid key too.
mod uuid_fixtures {
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "u1c_mcp_uuid_tickets"]
    pub struct Ticket {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        #[rush(required)]
        label: String,
        #[unique]
        external_id: onrush_orm::uuid::Uuid,
        parent_ref: Option<onrush_orm::uuid::Uuid>,
    }
}

/// The uuid-column assertions, over a `Ticket` whose key filter is `id_filter`.
async fn uuid_columns_case<T>(state: AppState, id_filter: Value)
where
    T: onrush_orm::Actions + onrush_orm::Resource + serde::Serialize,
{
    let app = Mcp::new("uuid-test")
        .resource::<T>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    let create = &tool("ticket_create")["inputSchema"]["properties"];
    assert_eq!(
        create["external_id"],
        json!({"type": "string", "format": "uuid"})
    );
    assert_eq!(
        create["parent_ref"],
        json!({"type": "string", "format": "uuid"})
    );
    let filter = &tool("ticket_list")["inputSchema"]["properties"]["filter"]["properties"];
    // The first branch of `anyOf` is the exact value; the second takes operators.
    assert_eq!(
        filter["external_id"]["anyOf"][0],
        json!({"type": "string", "format": "uuid"})
    );
    assert_eq!(
        filter["external_id"]["anyOf"][1]["properties"]["in"]["items"],
        json!({"type": "string", "format": "uuid"})
    );
    assert_eq!(filter["id"]["anyOf"][0], id_filter);

    // End to end: a uuid argument is stored, comes back as a string, and filters.
    let a = "0190aaaa-0000-7000-8000-000000000001";
    let b = "0190aaaa-0000-7000-8000-000000000002";
    for (label, ext) in [("a", a), ("b", b)] {
        let created = rpc(
            &app,
            call("ticket_create", json!({"label": label, "external_id": ext})),
        )
        .await;
        assert_eq!(
            created["result"]["structuredContent"]["external_id"], ext,
            "{created}"
        );
    }
    let listed = rpc(
        &app,
        call("ticket_list", json!({"filter": {"external_id": b}})),
    )
    .await;
    let items = listed["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 1, "{listed}");
    assert_eq!(items[0]["label"], "b");
    assert_eq!(items[0]["parent_ref"], Value::Null);
}

#[tokio::test]
async fn uuid_columns_are_uuid_strings_in_tool_schemas_and_filters() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(state) = common::backend_state_uuid(
        onrush_orm::Repo::builder().register::<uuid_fixtures::Ticket>(),
        &["u1c_mcp_uuid_tickets"],
    )
    .await
    else {
        return;
    };
    uuid_columns_case::<uuid_fixtures::Ticket>(state, json!({"type": "string", "format": "uuid"}))
        .await;
}

/// The same on the `i64`-keyed `Ticket`, on the `TEST_DATABASE_URL` backend (SQLite when unset).
#[tokio::test]
async fn uuid_columns_beside_an_i64_key_are_uuid_strings_in_tool_schemas_and_filters() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(state) = i64_state().await else {
        return;
    };
    uuid_columns_case::<i64_fixtures::Ticket>(state, json!({"type": "integer"})).await;
}

struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl onrush_web::authz::Policy for Recorder {
    async fn authorize(
        &self,
        _ctx: &onrush_web::authz::AuthzContext<'_>,
        resource: onrush_web::authz::ResourceRef,
        action: onrush_web::authz::Action,
        _id: Option<onrush_core::AnyId>,
    ) -> onrush_orm::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push(format!("{resource}:{action:?}"));
        Ok(())
    }
}

#[tokio::test]
async fn a_member_tool_without_an_id_never_reaches_the_policy() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Mcp::new("t")
        .resource::<Post>()
        .routes("/mcp")
        .layer(Extension(shared(Recorder(seen.clone()))))
        .with_state(test_state().await);
    for tool in ["post_show", "post_update", "post_destroy"] {
        let r = rpc(&app, call(tool, json!({ "title": "abc" }))).await;
        assert_eq!(r["result"]["isError"], true, "{tool}: {r}");
        assert!(r.to_string().contains("`id` is required"), "{tool}: {r}");
    }
    assert!(seen.lock().unwrap().is_empty());
}
