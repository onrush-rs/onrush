//! A policy for an action the resource does not declare.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::{Access, Filter, Result};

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
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    #[policy(action = unpublish)]
    fn may_unpublish(actor: &Actor) -> Filter<Post> {
        Filter::always()
    }
}

fn main() {}
