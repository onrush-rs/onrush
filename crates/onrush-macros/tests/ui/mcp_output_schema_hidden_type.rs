//! `output_schema` must find `T` in the written-out return type; a bare alias hides it.
use onrush_mcp::mcp_tool;

type Result = std::result::Result<String, onrush_core::Error>;

/// Greet.
#[mcp_tool(output_schema)]
async fn greet(name: String) -> Result {
    Ok(name)
}

fn main() {}
