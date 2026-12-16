//! An input field cannot share a name with a column of the resource.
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

#[derive(ActionInput)]
struct Retitle {
    title: String,
}

#[actions]
impl Post {
    #[action]
    fn retitle(&self, input: &Retitle) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new())
    }
}

fn main() {}
