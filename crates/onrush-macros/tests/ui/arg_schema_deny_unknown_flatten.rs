//! `#[serde(deny_unknown_fields)]` + `#[serde(flatten)]` is rejected: serde documents the
//! combination as unsupported (the flattened field consumes the "unknown" keys), so there is
//! no behaviour for `additionalProperties: false` to describe.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Extra {
    note: String,
}

#[derive(ArgSchema)]
#[serde(deny_unknown_fields)]
struct Wrapper {
    name: String,
    #[serde(flatten)]
    extra: Extra,
}

fn main() {}
