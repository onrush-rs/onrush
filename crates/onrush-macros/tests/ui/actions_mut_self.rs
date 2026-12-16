//! An action returns the changeset to apply; it never mutates the record, so
//! `&mut self` is refused with the fix.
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
    fn publish(&mut self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
