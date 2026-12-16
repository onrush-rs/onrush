//! The input type needs the ActionInput derive.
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

struct Reason {
    reason: String,
}

#[actions]
impl Post {
    #[action]
    fn why(&self, input: &Reason) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new())
    }
}

fn main() {}
