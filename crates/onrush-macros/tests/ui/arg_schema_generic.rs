//! A generic struct has nowhere for the generated `impl ArgSchema for Wrapper<T>` to carry the
//! type parameter — rejected up front, same guard as `#[derive(Resource)]` and `#[mcp_tool]`.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Wrapper<T> {
    value: T,
}

fn main() {}
