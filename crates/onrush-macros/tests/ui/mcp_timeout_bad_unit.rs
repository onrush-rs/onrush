//! `timeout` takes a positive duration with a unit (`ms`, `s`, `m`, `h`).
use onrush_mcp::mcp_tool;

/// Greet.
#[mcp_tool(timeout = "30 fortnights")]
async fn greet(name: String) -> onrush_core::Result<String> {
    Ok(name)
}

fn main() {}
