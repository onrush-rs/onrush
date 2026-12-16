//! `ctx.arg(..)` of a field that the action does not declare would always read `None`.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    body: String,
}

#[actions]
impl Post {
    #[action(args(Post::TITLE))]
    async fn retitle(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = ctx.arg(Post::BODY)?;
        Ok(Changeset::new())
    }
}

fn main() {}
