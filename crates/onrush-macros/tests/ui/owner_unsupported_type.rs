//! The `#[rush(actor)]` owner column must be `i64`, `Uuid` or a `#[onrush::id]` newtype.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(actor)]
    owner: String,
}

fn main() {}
