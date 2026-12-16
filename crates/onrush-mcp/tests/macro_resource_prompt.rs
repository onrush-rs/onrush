//! End-to-end tests for `#[mcp_resource]` and `#[mcp_prompt]`: a readable resource and a
//! prompt authored as functions list and resolve through the dispatcher.

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Result;
use onrush_mcp::{
    CacheScope, Mcp, McpCtx, McpResourceDef, PromptMessage, ResourceContents, mcp_prompt,
    mcp_resource,
};
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

// --- authored resources and a prompt ----------------------------------------

/// The most recent notes (a fixed-URI resource; uses the context).
#[mcp_resource(uri = "notes://recent")]
async fn recent_notes(ctx: McpCtx) -> Result<String> {
    Ok(format!("recent (dev={})", ctx.is_dev()))
}

/// A single note by id (a templated resource).
#[mcp_resource(uri = "note://{id}", mime = "text/plain")]
async fn one_note(id: i64) -> Result<String> {
    Ok(format!("note #{id}"))
}

/// A single note fetched from the repo — the "matches a template, but the underlying row is
/// gone" case: `fetch_or_404` propagates `onrush_core::Error::NotFound`, which
/// `resource_contents_from` (the `#[mcp_resource]`-generated glue) MUST turn into `-32602`, not
/// `-32603`.
#[mcp_resource(uri = "note-record://{id}")]
async fn note_record(ctx: McpCtx, id: onrush_orm::uuid::Uuid) -> Result<String> {
    let note = ctx.repo().fetch_or_404::<Note>(id).await?;
    Ok(note.body)
}

/// A resource whose handler always fails for a reason that has nothing to do with the URI
/// naming something absent — a genuine internal failure, which MUST stay `-32603`.
#[mcp_resource(uri = "boom://always")]
async fn boom() -> Result<String> {
    Err(onrush_core::Error::internal("simulated backend failure"))
}

/// Draft a summary of a note.
#[mcp_prompt]
fn summarize(title: String, tone: Option<String>) -> Vec<PromptMessage> {
    let tone = tone.unwrap_or_else(|| "neutral".to_string());
    vec![PromptMessage::user(format!(
        "Summarize {title} in a {tone} tone"
    ))]
}

/// A hand-built resource whose author knows the content is static reference data, safe to
/// cache publicly for an hour — opts out of the crate's private/`ttlMs: 0` default via
/// [`McpResourceDef::cache`].
fn static_docs_resource() -> McpResourceDef {
    McpResourceDef::from_handler("docs://static", "static_docs", |_ctx, _m| async {
        Ok(ResourceContents::text(
            "docs://static",
            "static reference content",
        ))
    })
    .cache(3_600_000, CacheScope::Public)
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
    Mcp::new("rp-test")
        .mcp_resource(recent_notes)
        .mcp_resource(one_note)
        .mcp_resource(note_record)
        .mcp_resource(boom)
        .add_mcp_resource(static_docs_resource())
        .prompt(summarize)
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

fn req(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": with_meta(params) })
}

// --- tests ------------------------------------------------------------------

#[tokio::test]
async fn discover_advertises_resources_and_prompts() {
    let app = app(test_state().await);
    let r = rpc(&app, req("server/discover", json!({}))).await;
    let caps = &r["result"]["capabilities"];
    assert_eq!(caps["resources"]["listChanged"], false);
    assert_eq!(caps["prompts"]["listChanged"], false);
    // No tools were registered, so that capability is omitted.
    assert!(caps.get("tools").is_none() || caps["tools"].is_null());
}

#[tokio::test]
async fn resources_list_splits_static_from_templates() {
    let app = app(test_state().await);

    let list = rpc(&app, req("resources/list", json!({}))).await;
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    // Static URIs only — `note://{id}` and `note-record://{id}` (templates) are not here.
    assert_eq!(uris, ["notes://recent", "boom://always", "docs://static"]);

    let templates = rpc(&app, req("resources/templates/list", json!({}))).await;
    let t = &templates["result"]["resourceTemplates"][0];
    assert_eq!(t["uriTemplate"], "note://{id}");
    assert_eq!(t["mimeType"], "text/plain");

    // Both listings are CacheableResults (spec: server/utilities/caching): static registries,
    // identical for every caller, so "public" with a positive TTL.
    assert_eq!(list["result"]["cacheScope"], "public");
    assert!(list["result"]["ttlMs"].as_u64().unwrap() > 0);
    assert_eq!(templates["result"]["cacheScope"], "public");
    assert!(templates["result"]["ttlMs"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn resources_read_static_and_templated() {
    let app = app(test_state().await);

    let r = rpc(
        &app,
        req("resources/read", json!({ "uri": "notes://recent" })),
    )
    .await;
    let c = &r["result"]["contents"][0];
    assert_eq!(c["uri"], "notes://recent");
    assert_eq!(c["text"], "recent (dev=false)");
    // `resources/read` is a CacheableResult too, but "private": the handler runs with the
    // caller's context and may return caller-specific content.
    assert_eq!(r["result"]["cacheScope"], "private");
    assert_eq!(r["result"]["ttlMs"], 0);

    // The template captures `id` from the URI.
    let r = rpc(&app, req("resources/read", json!({ "uri": "note://7" }))).await;
    let c = &r["result"]["contents"][0];
    assert_eq!(c["uri"], "note://7");
    assert_eq!(c["text"], "note #7");
    assert_eq!(c["mimeType"], "text/plain");
}

#[tokio::test]
async fn resources_read_honors_a_per_resource_cache_override() {
    let app = app(test_state().await);

    let r = rpc(
        &app,
        req("resources/read", json!({ "uri": "docs://static" })),
    )
    .await;
    let c = &r["result"]["contents"][0];
    assert_eq!(c["uri"], "docs://static");
    assert_eq!(c["text"], "static reference content");
    // `McpResourceDef::cache(3_600_000, CacheScope::Public)` widens this resource's read past
    // the crate's private/`ttlMs: 0` default (asserted for `notes://recent` above) — the actual
    // wire values, not just "some override exists".
    assert_eq!(r["result"]["cacheScope"], "public");
    assert_eq!(r["result"]["ttlMs"], 3_600_000);
}

#[tokio::test]
async fn resources_read_unknown_uri_is_a_minus_32602() {
    let app = app(test_state().await);
    let (status, r) = rpc_status(&app, req("resources/read", json!({ "uri": "nope://x" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(r["error"]["code"], -32602);
}

/// The gap this batch closes: a URI that *matches* a registered template but whose underlying
/// row doesn't exist is `-32602` (spec: server/resources#error-handling), exactly like an
/// unmatched URI — while a handler failure that has nothing to do with "not found" stays
/// `-32603`. Collapsing both onto one code either way would be wrong; this asserts both
/// directions on the actual wire response, not just the constructor in isolation.
#[tokio::test]
async fn resources_read_missing_row_is_32602_but_genuine_failure_stays_32603() {
    let state = test_state().await;

    // A record that does exist reads fine through the same handler.
    let note = state
        .repo()
        .create::<Note>(&note_params("hi"))
        .await
        .unwrap();
    let app = app(state);
    let ok = rpc(
        &app,
        req(
            "resources/read",
            json!({ "uri": format!("note-record://{}", note.id) }),
        ),
    )
    .await;
    assert_eq!(ok["result"]["contents"][0]["text"], "hi");

    // The template matches `note-record://{ABSENT_NOTE}`, but no such row exists.
    let (status, r) = rpc_status(
        &app,
        req(
            "resources/read",
            json!({ "uri": format!("note-record://{ABSENT_NOTE}") }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {r}");
    assert_eq!(r["error"]["code"], -32602);
    assert_ne!(r["error"]["code"], -32603);

    // A handler failure unrelated to "not found" is still -32603, and its detail is redacted
    // (public/internal split unaffected by this fix). Per `http_status_for`, -32603 keeps the
    // transport's default `200` (only `-32602`-and-friends map to `400`).
    let (status, r) = rpc_status(
        &app,
        req("resources/read", json!({ "uri": "boom://always" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {r}");
    assert_eq!(r["error"]["code"], -32603);
    assert_eq!(r["error"]["message"], "internal error");
}

/// A well-formed id no test ever creates.
const ABSENT_NOTE: &str = "0190aaaa-0000-7000-8000-000000000999";

fn note_params(body: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("body".to_string(), body.to_string())])
}

#[tokio::test]
async fn prompts_list_and_get() {
    let app = app(test_state().await);

    let list = rpc(&app, req("prompts/list", json!({}))).await;
    let p = &list["result"]["prompts"][0];
    assert_eq!(p["name"], "summarize");
    assert_eq!(p["description"], "Draft a summary of a note.");
    let args = p["arguments"].as_array().unwrap();
    let title = args.iter().find(|a| a["name"] == "title").unwrap();
    let tone = args.iter().find(|a| a["name"] == "tone").unwrap();
    assert_eq!(title["required"], true);
    assert_eq!(tone["required"], false);
    // `prompts/list` is a CacheableResult (spec: server/utilities/caching): a static registry,
    // identical for every caller.
    assert_eq!(list["result"]["cacheScope"], "public");
    assert!(list["result"]["ttlMs"].as_u64().unwrap() > 0);

    // Render with the required argument; the optional one defaults inside the function.
    let got = rpc(
        &app,
        req(
            "prompts/get",
            json!({ "name": "summarize", "arguments": { "title": "X" } }),
        ),
    )
    .await;
    let msg = &got["result"]["messages"][0];
    assert_eq!(msg["role"], "user");
    assert_eq!(msg["content"]["text"], "Summarize X in a neutral tone");
}

#[tokio::test]
async fn prompts_get_missing_required_argument_is_a_minus_32602() {
    let app = app(test_state().await);
    let (status, r) = rpc_status(
        &app,
        req(
            "prompts/get",
            json!({ "name": "summarize", "arguments": {} }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(r["error"]["code"], -32602);
}
