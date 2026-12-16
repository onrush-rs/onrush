//! `done` is a string literal.
use onrush_orm::prelude::*;
use onrush_orm::actions;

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
    #[action(done = 5)]
    fn publish(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
