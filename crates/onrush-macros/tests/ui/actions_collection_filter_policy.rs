//! A collection action's policy decides from the actor alone: `fn(&Actor) -> Access`, not a filter.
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
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    #[policy(action = draft)]
    fn may_draft(actor: &Actor) -> Filter<Post> {
        Filter::owned_by(actor)
    }
}

fn main() {}
