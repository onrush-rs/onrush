//! Two `#[key]` fields: the derive supports one key only.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Composite {
    #[key]
    id: i64,
    #[key]
    other: i64,
    title: String,
}

fn main() {}
