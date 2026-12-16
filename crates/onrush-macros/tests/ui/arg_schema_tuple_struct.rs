//! A tuple struct has no field names to become `properties` keys — rejected with a message
//! that says so, not broken generated code.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Point(f64, f64);

fn main() {}
