//! `title` takes a string literal.
use onrush_mcp::mcp_tool;

/// Greet.
#[mcp_tool(title = 5)]
async fn greet(name: String) -> onrush_core::Result<String> {
    Ok(name)
}

fn main() {}
