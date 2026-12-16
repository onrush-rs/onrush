//! All three MCP authoring macros expand together for a representative surface —
//! ctx-first parameters (by value and by reference), a templated and a fixed URI,
//! optional arguments — and the generated factories carry the authored metadata.
use onrush_core::Result;
use onrush_mcp::{McpCtx, PromptMessage, mcp_prompt, mcp_resource, mcp_tool};

/// Search notes by a query, with an optional limit.
#[mcp_tool(read_only)]
async fn search(ctx: McpCtx, query: String, limit: Option<u32>) -> Result<Vec<String>> {
    let _ = (ctx, limit);
    Ok(vec![query])
}

/// A single note by id.
#[mcp_resource(uri = "note://{id}", mime = "text/plain")]
async fn one_note(ctx: &McpCtx, id: i64) -> Result<String> {
    let _ = ctx;
    Ok(format!("note #{id}"))
}

/// The most recent notes.
#[mcp_resource(uri = "notes://recent")]
async fn recent_notes() -> Result<String> {
    Ok("recent".to_string())
}

/// Draft a summary of a note.
#[mcp_prompt]
fn summarize(title: String, tone: Option<String>) -> Vec<PromptMessage> {
    let tone = tone.unwrap_or_else(|| "neutral".to_string());
    vec![PromptMessage::user(format!(
        "Summarize {title} in a {tone} tone"
    ))]
}

fn main() {
    // The tool factory carries the name, doc description, schema, and annotations;
    // the ctx parameter is not part of the input schema.
    let tool = search();
    assert_eq!(tool.name, "search");
    assert_eq!(tool.description, "Search notes by a query, with an optional limit.");
    assert_eq!(tool.input_schema["properties"]["query"]["type"], "string");
    assert_eq!(tool.input_schema["properties"]["limit"]["type"], "integer");
    assert_eq!(tool.input_schema["required"][0], "query");
    assert!(tool.input_schema["properties"]["ctx"].is_null());

    // Templated and fixed resources keep their URI, mime, and template-ness.
    let templated = one_note();
    assert_eq!(templated.uri, "note://{id}");
    assert_eq!(templated.mime_type.as_deref(), Some("text/plain"));
    assert!(templated.is_template());
    let fixed = recent_notes();
    assert_eq!(fixed.uri, "notes://recent");
    assert!(!fixed.is_template());

    // The prompt declares its arguments with the Option-derived required flags.
    let prompt = summarize();
    assert_eq!(prompt.name, "summarize");
    assert_eq!(prompt.arguments.len(), 2);
    assert!(prompt.arguments[0].required);
    assert!(!prompt.arguments[1].required);
}
