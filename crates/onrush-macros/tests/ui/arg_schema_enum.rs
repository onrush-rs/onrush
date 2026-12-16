//! A flat `properties`/`required` object schema can't express a tagged union — rejected rather
//! than emitting a schema that describes only one variant (or none).
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
enum Shape {
    Circle { radius: f64 },
    Square { side: f64 },
}

fn main() {}
