//! B2: per-argument descriptions, `title` and `outputSchema` on MCP tools.
//!
//! Field/parameter docs become `description`s, `#[mcp_tool(title, output_schema)]` reaches
//! `tools/list`, the advertised `outputSchema` is the same schema the derive produces (and
//! agrees with what the tool actually returns), and a legacy client never sees `outputSchema`.
//! A hand-written `ArgSchema` impl must keep compiling.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use onrush_core::Result;
use onrush_mcp::schema::Value as SchemaValue;
use onrush_mcp::{ArgSchema, Mcp, mcp_tool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A search request.
#[derive(Deserialize, Serialize, ArgSchema)]
struct SearchInput {
    /// Full-text query.
    /// Matched against title and body.
    query: String,
    /// Max rows.
    limit: Option<u32>,
    undocumented: Option<bool>,
}

/// One page of hits.
#[derive(Serialize, ArgSchema)]
struct Page {
    /// Hits on this page.
    hits: Vec<String>,
    /// Total hits.
    total: u64,
}

/// A hand-written impl, exactly as a downstream crate wrote one before B2: only the required
/// method. Must keep compiling and keep working as a parameter and an output type.
#[derive(Deserialize, Serialize)]
struct Legacy(String);

impl ArgSchema for Legacy {
    fn arg_schema() -> SchemaValue {
        json!({ "type": "string", "maxLength": 8 })
    }
}

/// Search things.
#[mcp_tool(title = "Search things", output_schema, read_only)]
async fn search(
    /// The query struct.
    input: SearchInput,
    #[arg(description = "Explicit wins over the doc.")]
    /// Ignored doc.
    page: Option<u32>,
    plain: Option<String>,
) -> Result<Page> {
    let _ = (page, plain);
    Ok(Page {
        hits: vec![input.query],
        total: 1,
    })
}

/// Hand-written types in and out.
#[mcp_tool(output_schema)]
async fn legacy_tool(tag: Legacy) -> Result<Legacy> {
    Ok(tag)
}

/// No metadata at all.
#[mcp_tool]
async fn bare(name: String) -> Result<String> {
    Ok(name)
}

async fn list(legacy: bool) -> Vec<Value> {
    let state = onrush_test::app_state().build().await;
    let app = Mcp::new("meta")
        .tool(search)
        .tool(legacy_tool)
        .tool(bare)
        .routes("/mcp")
        .with_state(state);
    let (params, version) = if legacy {
        (json!({}), "2025-11-25")
    } else {
        (json!({ "_meta": onrush_mcp::request_meta() }), "2026-07-28")
    };
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", version)
        .header("accept", "application/json, text/event-stream");
    let mut req = req;
    if !legacy {
        for (n, v) in onrush_mcp::standard_headers(&body) {
            req = req.header(n, v);
        }
    }
    let resp = app
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["result"]["tools"].as_array().cloned().unwrap_or_default()
}

fn by_name<'a>(tools: &'a [Value], n: &str) -> &'a Value {
    tools.iter().find(|t| t["name"] == n).unwrap()
}

#[test]
fn derive_turns_field_docs_into_descriptions() {
    let s = SearchInput::arg_schema();
    assert_eq!(
        s["properties"]["query"]["description"],
        "Full-text query. Matched against title and body."
    );
    assert_eq!(s["properties"]["limit"]["description"], "Max rows.");
    assert!(s["properties"]["undocumented"].get("description").is_none());
    // Types are untouched by the description.
    assert_eq!(s["properties"]["query"]["type"], "string");
    assert_eq!(s["required"], json!(["query"]));
}

#[tokio::test]
async fn tools_list_carries_param_descriptions_title_and_output_schema() {
    let tools = list(false).await;
    let t = by_name(&tools, "search");
    assert_eq!(t["title"], "Search things");
    let props = &t["inputSchema"]["properties"];
    assert_eq!(props["input"]["description"], "The query struct.");
    assert_eq!(props["page"]["description"], "Explicit wins over the doc.");
    assert!(props["plain"].get("description").is_none());
    // Schema agreement: the advertised outputSchema IS the derived schema.
    assert_eq!(t["outputSchema"], Page::output_schema());
    assert_eq!(
        t["outputSchema"]["properties"]["total"]["description"],
        "Total hits."
    );
    // The advertised schema agrees with the real return value.
    let out = serde_json::to_value(Page {
        hits: vec!["a".into()],
        total: 1,
    })
    .unwrap();
    for key in t["outputSchema"]["properties"].as_object().unwrap().keys() {
        assert!(out.get(key).is_some(), "{key} missing from a real Page");
    }

    let bare = by_name(&tools, "bare");
    assert!(bare.get("title").is_none());
    assert!(bare.get("outputSchema").is_none());
}

#[tokio::test]
async fn a_hand_written_arg_schema_still_works_in_and_out() {
    let tools = list(false).await;
    let t = by_name(&tools, "legacy_tool");
    assert_eq!(t["inputSchema"]["properties"]["tag"]["maxLength"], 8);
    // `output_schema()` defaults to `arg_schema()`.
    assert_eq!(
        t["outputSchema"],
        json!({ "type": "string", "maxLength": 8 })
    );
}

#[tokio::test]
async fn a_legacy_client_gets_no_output_schema_but_keeps_title_and_descriptions() {
    let tools = list(true).await;
    assert!(!tools.is_empty());
    for t in &tools {
        assert!(t.get("outputSchema").is_none(), "{t}");
    }
    let t = by_name(&tools, "search");
    assert_eq!(t["title"], "Search things");
    assert_eq!(
        t["inputSchema"]["properties"]["input"]["description"],
        "The query struct."
    );
}
