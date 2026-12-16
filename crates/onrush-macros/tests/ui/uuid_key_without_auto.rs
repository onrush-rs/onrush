//! A `Uuid` `#[key]` needs `#[auto]`: onrush never writes the key.
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    id: Uuid,
    title: String,
}

fn main() {}
