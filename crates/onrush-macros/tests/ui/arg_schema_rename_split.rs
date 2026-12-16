//! serde's split `rename(serialize = ..., deserialize = ...)` form gets a real error naming
//! this derive and the fix — not the bare "expected `=`" the plain-string parse would report.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Split {
    #[serde(rename(deserialize = "wireName"))]
    value: String,
}

fn main() {}
