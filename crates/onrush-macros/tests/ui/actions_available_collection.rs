//! `available` tests a row, so a collection action cannot declare it.
use onrush_orm::prelude::*;
use onrush_orm::actions;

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

impl Post {
    fn is_draft(&self) -> bool {
        !self.published
    }
}

#[actions]
impl Post {
    #[action(available = Self::is_draft)]
    fn draft() -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
