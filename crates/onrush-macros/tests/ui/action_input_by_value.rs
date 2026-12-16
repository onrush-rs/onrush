//! An input parameter is a shared reference.
use onrush_orm::prelude::*;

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

#[derive(ActionInput)]
struct Reason {
    reason: String,
}

#[onrush_orm::actions]
impl Post {
    #[action]
    fn why(&self, input: Reason) -> onrush_orm::Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new())
    }
}

fn main() {}
