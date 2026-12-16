//! A tool parameter type without `ArgSchema` hits the trait's on_unimplemented
//! diagnostic — naming the built-in types and the impl recipe — not a bare E0277.
use onrush_mcp::mcp_tool;

struct Point {
    x: f64,
    y: f64,
}

/// Describe a point.
#[mcp_tool]
async fn locate(p: Point) -> onrush_core::Result<String> {
    Ok(format!("{}/{}", p.x, p.y))
}

fn main() {}
