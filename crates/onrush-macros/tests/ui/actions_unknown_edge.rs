//! An unknown edge name is a compile error naming the three edges.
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
    #[action(edges(json, rss))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
