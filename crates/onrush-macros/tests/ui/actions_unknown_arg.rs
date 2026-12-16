//! `args(..)` names the resource's own fields; a misspelled one is a rustc error at the
//! argument, not a runtime surprise.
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
    #[action(args(Post::TITEL))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
