//! A `{var}` in the uri template with no same-named function parameter fails at the
//! uri value — it used to compile clean and fail every read at runtime with -32602.
//! The leading `McpCtx` parameter is excluded from the cross-check.
use onrush_mcp::mcp_resource;

/// A single note by id.
#[mcp_resource(uri = "note://{id}")]
async fn one_note(ctx: onrush_mcp::McpCtx) -> onrush_core::Result<String> {
    let _ = ctx;
    Ok("note".to_string())
}

fn main() {}
