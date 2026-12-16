//! Only `description` is understood inside a parameter's `#[arg(...)]`.
use onrush_mcp::mcp_tool;

/// Greet.
#[mcp_tool]
async fn greet(#[arg(example = "bob")] name: String) -> onrush_core::Result<String> {
    Ok(name)
}

fn main() {}
