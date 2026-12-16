//! `///` and `#[arg(description)]` on parameters, `title`, `output_schema`, and a hand-written
//! `ArgSchema` impl that defines only the original required method.
use onrush_mcp::schema::Value;
use onrush_mcp::{ArgSchema, mcp_tool};

struct Hand;

impl ArgSchema for Hand {
    fn arg_schema() -> Value {
        onrush_mcp::schema::Value::Null
    }
}

#[derive(ArgSchema)]
#[allow(dead_code)]
struct Out {
    /// A documented field.
    n: u32,
}

/// Do it.
#[mcp_tool(title = "Do it", output_schema)]
async fn go(
    /// Documented.
    a: String,
    #[arg(description = "Explicit.")] b: Option<u32>,
) -> onrush_core::Result<Vec<String>> {
    let _ = b;
    Ok(vec![a])
}

fn main() {
    let _ = go();
}
