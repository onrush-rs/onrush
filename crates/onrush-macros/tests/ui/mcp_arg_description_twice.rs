//! A parameter is described once.
use onrush_mcp::mcp_tool;

/// Greet.
#[mcp_tool]
async fn greet(#[arg(description = "a", description = "b")] name: String) -> onrush_core::Result<String> {
    Ok(name)
}

fn main() {}
