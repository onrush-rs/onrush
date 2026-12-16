//! A uuid has no default: the engine mints it.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(default = "x")]
    ext: onrush_orm::uuid::Uuid,
}

fn main() {}
