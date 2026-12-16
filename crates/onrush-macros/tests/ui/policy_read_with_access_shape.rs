//! A read policy scopes lists in SQL; a per-record `Access` fn cannot.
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
    #[policy(read)]
    fn visible(actor: &Actor, post: &Post) -> Access {
        Access::allow()
    }
}

fn main() {}
