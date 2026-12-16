//! The action must return `Result<Changeset<Self>>`; the mismatch points at its return type.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    published: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Post {
    #[action]
    fn publish(&self) -> Result<bool> {
        Ok(true)
    }
}

fn main() {}
