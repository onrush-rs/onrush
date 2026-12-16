//! A unit struct has no fields to describe — rejected, not silently given `{}`.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Empty;

fn main() {}
