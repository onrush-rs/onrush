//! `#[serde(flatten)]` on an `Option<T>` is rejected — not because serde can't do it (it can),
//! but because serde's semantics there are all-or-nothing with silent data loss: a payload
//! carrying only some of the inner type's keys deserializes to `None` and drops the keys it
//! did carry. No flat `required` list can describe that, and the honest merge would advertise
//! exactly the partial payload that silently loses data.
use onrush_mcp::ArgSchema;

#[derive(ArgSchema)]
struct Extra {
    note: String,
}

#[derive(ArgSchema)]
struct Wrapper {
    #[serde(flatten)]
    extra: Option<Extra>,
}

fn main() {}
