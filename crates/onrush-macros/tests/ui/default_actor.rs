//! The owner column is stamped by the server.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(actor, default = 1)]
    owner_id: i64,
}

fn main() {}
