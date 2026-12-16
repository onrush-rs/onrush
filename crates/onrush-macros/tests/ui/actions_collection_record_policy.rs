//! A collection action has no record, so a `fn(&Actor, &Post) -> Access` policy is refused.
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
    fn may_draft(actor: &Actor, post: &Post) -> Access {
        Access::allow()
    }
}

fn main() {}
