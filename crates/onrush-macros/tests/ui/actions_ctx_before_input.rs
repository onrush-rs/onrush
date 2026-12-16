//! The context comes last: `(&self, input, ctx)`, not `(&self, ctx, input)`.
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
struct Reason {
    why: String,
}

#[actions]
impl Post {
    #[action]
    async fn retire(&self, ctx: &ActionContext, input: &Reason) -> Result<Changeset<Self>> {
        let _ = (ctx, input);
        Ok(Changeset::new())
    }
}

fn main() {}
