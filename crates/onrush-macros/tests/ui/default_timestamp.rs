//! A timestamp column is stamped by the server.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(created_at, default = 0)]
    created_at: i64,
}

fn main() {}
