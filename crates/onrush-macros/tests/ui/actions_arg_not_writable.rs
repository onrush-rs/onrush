//! An argument is cast from client input, so it must be a writable field: the actor column
//! (like a private, readonly, managed or key field) is refused at compile time, not with a
//! 500 on every call.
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
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Post {
    #[action(args(Post::AUTHOR_ID))]
    async fn reassign(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = ctx;
        Ok(Changeset::new())
    }
}

fn main() {}
