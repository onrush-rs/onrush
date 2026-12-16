//! End-to-end tests for the `#[mcp_tool]` authoring macro: a tool authored as an `async fn`
//! lists with the right schema and runs through the dispatcher.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Result;
use onrush_mcp::{ArgSchema, Mcp, McpCtx, mcp_tool};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

// --- tools authored with the macro ------------------------------------------

/// Greet someone by name.
#[mcp_tool]
async fn greet(name: String) -> Result<String> {
    Ok(format!("Hello {name}"))
}

/// Add two integers.
#[mcp_tool(read_only)]
async fn add(a: i64, b: i64) -> Result<i64> {
    Ok(a + b)
}

/// Echo an optional prefix, defaulting when absent.
#[mcp_tool]
async fn maybe(prefix: Option<String>) -> Result<String> {
    Ok(format!("{}!", prefix.unwrap_or_else(|| "none".to_string())))
}

/// Report whether the app is running in development — exercises the McpCtx parameter.
#[mcp_tool]
async fn in_dev(ctx: McpCtx) -> Result<bool> {
    Ok(ctx.is_dev())
}

// Issue #172: without `#[derive(ArgSchema)]`, an object parameter's only realistic options were
// hand-writing `impl ArgSchema` or declaring it `Value` and shipping `{}` — a schema that gives
// a client no signal a structured argument is wanted, so it serializes one as a string and every
// call fails before reaching the handler. `set_product` below is that report's own repro shape:
// a struct parameter, not `Value`, with a nested field and an optional one.
#[derive(Deserialize, ArgSchema)]
struct Dimensions {
    width_cm: f64,
    height_cm: f64,
}

#[derive(Deserialize, ArgSchema)]
struct SetProductInput {
    name: String,
    price_cents: i64,
    dimensions: Dimensions,
    notes: Option<String>,
}

/// Replace a product's catalog entry. Exercises a `#[derive(ArgSchema)]`'d struct parameter,
/// nested one level, with a required field and an optional one.
#[mcp_tool]
async fn set_product(input: SetProductInput) -> Result<String> {
    Ok(format!(
        "{} @ {}c ({}x{}) — {}",
        input.name,
        input.price_cents,
        input.dimensions.width_cm,
        input.dimensions.height_cm,
        input.notes.unwrap_or_else(|| "no notes".to_string())
    ))
}

// --- harness ----------------------------------------------------------------

#[derive(toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
}

async fn test_state() -> AppState {
    onrush_test::app_state().register::<Note>().build().await
}

fn app(state: AppState) -> axum::Router {
    Mcp::new("macro-test")
        .tool(greet)
        .tool(add)
        .tool(maybe)
        .tool(in_dev)
        .tool(set_product)
        .routes("/mcp")
        .with_state(state)
}

/// Send a JSON-RPC request and return its HTTP status alongside the parsed body — a JSON-RPC
/// error whose code the 2026-07-28 transport pins to a non-`200` status (e.g. `-32602`, `400`)
/// means this isn't always `OK`; see `transport::mod::http_status_for` in `onrush-mcp`.
async fn rpc_status(app: &axum::Router, body: Value) -> (StatusCode, Value) {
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
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn rpc(app: &axum::Router, body: Value) -> Value {
    let (status, value) = rpc_status(app, body).await;
    assert_eq!(status, StatusCode::OK);
    value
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

// --- tests ------------------------------------------------------------------

#[tokio::test]
async fn list_derives_schema_required_and_annotations() {
    let app = app(test_state().await);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();

    // Required vs optional flows from `Option<T>`.
    let greet = by_name("greet");
    assert_eq!(greet["inputSchema"]["properties"]["name"]["type"], "string");
    assert_eq!(greet["inputSchema"]["required"], json!(["name"]));
    assert_eq!(greet["description"], "Greet someone by name.");

    let maybe = by_name("maybe");
    assert_eq!(maybe["inputSchema"]["required"], json!([]));
    assert_eq!(
        maybe["inputSchema"]["properties"]["prefix"]["type"],
        "string"
    );

    // Two integer args, both required, plus the read-only annotation.
    let add = by_name("add");
    assert_eq!(add["inputSchema"]["properties"]["a"]["type"], "integer");
    let mut req: Vec<&str> = add["inputSchema"]["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    req.sort_unstable();
    assert_eq!(req, ["a", "b"]);
    assert_eq!(add["annotations"]["readOnlyHint"], true);

    // The context-only tool has an empty input schema.
    let in_dev = by_name("in_dev");
    assert_eq!(in_dev["inputSchema"]["properties"], json!({}));
    assert_eq!(in_dev["inputSchema"]["required"], json!([]));

    // A `#[derive(ArgSchema)]`'d struct parameter is a real object schema, not `{}` —
    // issue #172's whole point. `set_product`'s one parameter (`input: SetProductInput`) is
    // itself required at the top level; one level in, `dimensions` nests further (its own type
    // also derives `ArgSchema`), and `notes: Option<String>` stays out of the inner `required`.
    let set_product = by_name("set_product");
    let outer = &set_product["inputSchema"];
    assert_eq!(outer["required"], json!(["input"]));
    let input = &outer["properties"]["input"];
    assert_eq!(input["type"], "object");
    assert_eq!(input["properties"]["name"]["type"], "string");
    assert_eq!(input["properties"]["price_cents"]["type"], "integer");
    assert_eq!(input["properties"]["dimensions"]["type"], "object");
    assert_eq!(
        input["properties"]["dimensions"]["properties"]["width_cm"]["type"],
        "number"
    );
    let mut required: Vec<&str> = input["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    required.sort_unstable();
    assert_eq!(required, ["dimensions", "name", "price_cents"]);
}

#[tokio::test]
async fn calls_run_the_function_body() {
    let app = app(test_state().await);

    let r = rpc(&app, call("greet", json!({ "name": "Ada" }))).await;
    assert_eq!(r["result"]["structuredContent"], "Hello Ada");

    let r = rpc(&app, call("add", json!({ "a": 2, "b": 3 }))).await;
    assert_eq!(r["result"]["structuredContent"], 5);

    // Optional argument: absent → default, present → used.
    let r = rpc(&app, call("maybe", json!({}))).await;
    assert_eq!(r["result"]["structuredContent"], "none!");
    let r = rpc(&app, call("maybe", json!({ "prefix": "hi" }))).await;
    assert_eq!(r["result"]["structuredContent"], "hi!");

    // The McpCtx parameter is wired: Config::for_test() is not development.
    let r = rpc(&app, call("in_dev", json!({}))).await;
    assert_eq!(r["result"]["structuredContent"], false);
}

/// Issue #172, end to end: a `#[mcp_tool]` parameter typed as a `#[derive(ArgSchema)]`'d
/// struct, called with a real JSON object — the shape that used to be the only reasonable
/// choice not to make (declare `Value` and hope) once an author needed *some* schema.
#[tokio::test]
async fn tool_taking_a_derived_struct_round_trips_a_real_object() {
    let app = app(test_state().await);

    let r = rpc(
        &app,
        call(
            "set_product",
            json!({ "input": {
                "name": "Widget",
                "price_cents": 1299,
                "dimensions": { "width_cm": 4.0, "height_cm": 2.5 },
                "notes": "fragile",
            } }),
        ),
    )
    .await;
    assert_eq!(
        r["result"]["structuredContent"],
        "Widget @ 1299c (4x2.5) — fragile"
    );

    // `notes` is `Option<String>` — absent still deserializes.
    let r = rpc(
        &app,
        call(
            "set_product",
            json!({ "input": {
                "name": "Gadget",
                "price_cents": 599,
                "dimensions": { "width_cm": 1.0, "height_cm": 1.0 },
            } }),
        ),
    )
    .await;
    assert_eq!(
        r["result"]["structuredContent"],
        "Gadget @ 599c (1x1) — no notes"
    );
}

/// A bad tool argument is a tool execution error (`isError`, HTTP 200) so the model can
/// self-correct; only an unknown tool / malformed envelope stays a JSON-RPC error.
#[tokio::test]
async fn missing_required_argument_is_a_tool_error() {
    let app = app(test_state().await);
    let (status, r) = rpc_status(&app, call("greet", json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(r["result"]["isError"], json!(true));
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("missing required argument"), "{text}");

    // An explicit null is "missing" for a required argument too.
    let (status, r) = rpc_status(&app, call("add", json!({ "a": null, "b": 1 }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r["result"]["isError"], json!(true));
}

#[tokio::test]
async fn wrong_typed_argument_is_a_tool_error() {
    let app = app(test_state().await);
    // `a` should be an integer; a string is an argument error naming it.
    let (status, r) = rpc_status(&app, call("add", json!({ "a": "nope", "b": 1 }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r["result"]["isError"], json!(true));
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("invalid argument `a`"), "{text}");
}

#[tokio::test]
async fn unknown_tool_stays_a_minus_32602() {
    let app = app(test_state().await);
    let (status, r) = rpc_status(&app, call("no_such_tool", json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(r["error"]["code"], -32602);
}
