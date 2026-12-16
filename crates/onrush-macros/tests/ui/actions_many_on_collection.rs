//! `many` is for a member action: a collection action creates one record and takes no ids.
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
    #[action(args(Post::TITLE), many)]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
