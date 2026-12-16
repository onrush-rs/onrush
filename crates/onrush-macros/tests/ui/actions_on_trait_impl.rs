//! The attribute goes on an inherent impl.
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

trait Named {
    fn name(&self) -> String;
}

#[actions]
impl Named for Post {
    #[action]
    fn name(&self) -> String {
        String::new()
    }
}

fn main() {}
