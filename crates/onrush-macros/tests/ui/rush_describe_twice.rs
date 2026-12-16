//! `describe` may be given only once.
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[rush(describe = false, describe = true)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

fn main() {}
