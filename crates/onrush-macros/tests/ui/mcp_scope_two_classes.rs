//! A tool has one scope class.
use onrush_mcp::mcp_tool;

/// Greet.
#[mcp_tool(read, write)]
async fn greet(name: String) -> onrush_core::Result<String> {
    Ok(name)
}

fn main() {}
