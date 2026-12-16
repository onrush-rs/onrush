//! Two policies for one operation: the second is refused.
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
    #[policy(update)]
    fn first(actor: &Actor) -> Filter<Post> {
        Filter::always()
    }

    #[policy(update)]
    fn second(actor: &Actor) -> Filter<Post> {
        Filter::never()
    }
}

fn main() {}
