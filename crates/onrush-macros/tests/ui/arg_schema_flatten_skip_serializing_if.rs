//! `#[serde(skip_serializing_if)]` on a `#[serde(flatten)]` field is rejected: whether the
//! flattened group's keys appear in a serialized value depends on the runtime value, so no
//! `outputSchema` can describe it honestly.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Extra {
    note: String,
}

#[derive(ArgSchema)]
struct Wrapper {
    id: u32,
    #[serde(flatten, skip_serializing_if = "skip")]
    extra: Extra,
}

fn skip(_: &Extra) -> bool {
    true
}

fn main() {}
