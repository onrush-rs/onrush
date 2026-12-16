//! The string-form `#[rush(actions(..))]` flag was removed in 0.26: a targeted error names
//! `#[onrush::actions]`.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[rush(actions(archive))]
struct Doc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    title: String,
}

fn main() {}
