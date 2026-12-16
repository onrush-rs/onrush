//! `describe` is a bool switch.
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[rush(describe = "no")]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

fn main() {}
