//! `scope` is one OAuth scope: a space would never match a granted scope.
use onrush_mcp::mcp_tool;

/// Greet.
#[mcp_tool(scope = "orders:read orders:write")]
async fn greet(name: String) -> onrush_core::Result<String> {
    Ok(name)
}

fn main() {}
