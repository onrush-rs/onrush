//! An exact `Decimal` field through the MCP tools: a string in and out, a float refused by name
//! (a model that writes `19.99` as a JSON number is told to send a string), the tool schema
//! carries the pattern, and a decimal action argument works. Runs on `TEST_DATABASE_URL` or
//! in-memory SQLite.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionInput, Changeset, Decimal, Resource, Result, actions, toasty};
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

/// Take an amount off the price.
#[derive(ActionInput)]
struct Discount {
    /// The amount to subtract.
    #[rush(min = 0.01)]
    amount: Decimal,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_dec_items"]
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

async fn app() -> Option<(tokio::sync::MutexGuard<'static, ()>, Router)> {
    let guard = common::BACKEND_LOCK.lock().await;
    let state = common::backend_state_uuid(
        onrush_orm::Repo::builder().register::<Item>(),
        &["mcp_dec_items"],
    )
    .await?;
    let app = Mcp::new("decimal-test")
        .resource::<Item>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    Some((guard, app))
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

fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

fn call(name: &str, args: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": with_meta(json!({ "name": name, "arguments": args })) })
}

#[tokio::test]
async fn a_decimal_is_a_string_and_a_float_is_refused() {
    let Some((_guard, app)) = app().await else {
        return;
    };
    let created = rpc(
        &app,
        call(
            "item_create",
            json!({ "name": "mug", "price": "19.90", "rate": "0.0725" }),
        ),
    )
    .await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    let out = &created["result"]["structuredContent"];
    assert_eq!(out["price"], "19.90", "scale is kept");
    assert_eq!(out["rate"], "0.0725");
    let id = out["id"].as_str().unwrap().to_string();

    // Read it, write the same values back: no drift.
    let shown = rpc(&app, call("item_show", json!({ "id": id }))).await;
    let read = &shown["result"]["structuredContent"];
    let updated = rpc(
        &app,
        call(
            "item_update",
            json!({ "id": id, "price": read["price"], "rate": read["rate"] }),
        ),
    )
    .await;
    assert_eq!(updated["result"]["isError"], false, "{updated}");
    assert_eq!(updated["result"]["structuredContent"]["price"], "19.90");

    let listed = rpc(&app, call("item_list", json!({}))).await;
    assert_eq!(
        listed["result"]["structuredContent"]["items"][0]["price"],
        "19.90"
    );

    // A float number is refused with a message the model can act on.
    let float = rpc(
        &app,
        call("item_create", json!({ "name": "x", "price": 19.99 })),
    )
    .await;
    assert_eq!(float["result"]["isError"], true, "{float}");
    let text = float.to_string();
    assert!(
        text.contains("price") && text.contains("JSON string"),
        "{text}"
    );
    // An integer number is exact.
    let whole = rpc(
        &app,
        call("item_create", json!({ "name": "x", "price": 20 })),
    )
    .await;
    assert_eq!(whole["result"]["isError"], false, "{whole}");
    assert_eq!(whole["result"]["structuredContent"]["price"], "20");

    // Junk and a bound are tool errors, not stored values.
    for bad in [
        json!("abc"),
        json!("-1"),
        json!("0.009"),
        json!("99999.991"),
    ] {
        let r = rpc(
            &app,
            call("item_create", json!({ "name": "x", "price": bad })),
        )
        .await;
        assert_eq!(r["result"]["isError"], true, "{r}");
    }
}

#[tokio::test]
async fn the_tool_schemas_describe_a_decimal_string() {
    let Some((_guard, app)) = app().await else {
        return;
    };
    let tools = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let tools = tools["result"]["tools"].as_array().unwrap();
    let tool = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap();
    let price = &tool("item_create")["inputSchema"]["properties"]["price"];
    assert_eq!(price["type"], "string");
    assert_eq!(price["format"], "decimal");
    assert!(
        price["pattern"].as_str().unwrap().contains(r"\d"),
        "{price}"
    );
    assert!(price.get("minimum").is_none(), "{price}");
    // No vendor keyword: a model API can refuse one.
    assert!(price.get("x-minimum").is_none(), "{price}");
    let desc = price["description"].as_str().unwrap();
    assert!(desc.starts_with("The unit price."), "{desc}");
    assert!(desc.contains("at least 0.01"), "{desc}");
    assert!(desc.contains("at most 99999.99"), "{desc}");
    let rate = &tool("item_create")["inputSchema"]["properties"]["rate"];
    assert_eq!(rate["type"], "string");
    assert_eq!(rate["format"], "decimal");
    // The action argument is the same decimal string.
    let amount = &tool("item_discount")["inputSchema"]["properties"]["amount"];
    assert_eq!(amount["type"], "string");
    assert_eq!(amount["format"], "decimal");
}

#[tokio::test]
async fn a_decimal_action_argument_is_exact() {
    let Some((_guard, app)) = app().await else {
        return;
    };
    let created = rpc(
        &app,
        call("item_create", json!({ "name": "mug", "price": "19.99" })),
    )
    .await;
    let id = created["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = rpc(
        &app,
        call("item_discount", json!({ "id": id, "amount": "0.01" })),
    )
    .await;
    assert_eq!(done["result"]["isError"], false, "{done}");
    assert_eq!(done["result"]["structuredContent"]["price"], "19.98");
    let float = rpc(
        &app,
        call("item_discount", json!({ "id": id, "amount": 0.01 })),
    )
    .await;
    assert_eq!(float["result"]["isError"], true, "{float}");
}

/// The list tool with a `filter` or a `sort` on a decimal: the same exact answer on SQLite
/// (text) and PostgreSQL (`numeric`), ranges and a list of values included.
#[tokio::test]
async fn a_list_filter_or_sort_on_a_decimal_is_exact() {
    let Some((_guard, app)) = app().await else {
        return;
    };
    for (name, price) in [("ten", "10"), ("two", "2"), ("half", "1.50")] {
        let r = rpc(
            &app,
            call("item_create", json!({ "name": name, "price": price })),
        )
        .await;
        assert_eq!(r["result"]["isError"], false, "{r}");
    }
    let names = |r: &Value| -> Vec<String> {
        r["result"]["structuredContent"]["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{r}"))
            .iter()
            .map(|i| i["name"].as_str().unwrap().to_string())
            .collect()
    };
    let list = |args: Value| {
        let app = app.clone();
        async move { rpc(&app, call("item_list", args)).await }
    };
    let filtered = list(json!({ "filter": { "price": "1.5" } })).await;
    assert_eq!(names(&filtered), ["half"], "{filtered}");
    assert_eq!(
        filtered["result"]["structuredContent"]["items"][0]["price"],
        "1.50"
    );
    let sorted = list(json!({ "sort": "price" })).await;
    assert_eq!(names(&sorted), ["half", "two", "ten"]);
    let sorted = list(json!({ "sort": "-price" })).await;
    assert_eq!(names(&sorted), ["ten", "two", "half"]);
    // A range: `{gt, lt}` are two operators on one field.
    let range =
        list(json!({ "filter": { "price": { "gt": "1.5", "lt": "10" } }, "sort": "price" })).await;
    assert_eq!(names(&range), ["two"], "{range}");
    let ge = list(json!({ "filter": { "price": { "ge": "2" } }, "sort": "price" })).await;
    assert_eq!(names(&ge), ["two", "ten"]);
    let ne = list(json!({ "filter": { "price": { "ne": "2.0" } }, "sort": "price" })).await;
    assert_eq!(names(&ne), ["half", "ten"]);
    let many =
        list(json!({ "filter": { "price": { "in": ["10", "1.500"] } }, "sort": "price" })).await;
    assert_eq!(names(&many), ["half", "ten"], "{many}");
    // A bad value or an operator the type lacks is a tool error that names the filter.
    for (args, needle) in [
        (
            json!({ "filter": { "price": { "gt": "x" } } }),
            "filter[price][gt]",
        ),
        (
            json!({ "filter": { "name": { "gt": "a" } } }),
            "filter[name][gt]",
        ),
    ] {
        let r = list(args).await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(r.to_string().contains(needle), "{r}");
    }
}
