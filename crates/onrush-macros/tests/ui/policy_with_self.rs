//! A policy is an associated fn without a receiver.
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
    fn may_update(&self, actor: &Actor) -> Access {
        Access::allow()
    }
}

fn main() {}
