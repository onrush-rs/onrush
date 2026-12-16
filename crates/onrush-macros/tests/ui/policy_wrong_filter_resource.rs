//! A policy filter is over this resource, not another.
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

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Post {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Comment> {
        Filter::never()
    }
}

fn main() {}
