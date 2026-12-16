//! `available` names a `fn(&Self) -> bool`.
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

impl Post {
    fn wrong(&self) -> i64 {
        1
    }
}

#[actions]
impl Post {
    #[action(available = Self::wrong)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
