//! `ctx.arg(..)` with a handle of another model does not compile: an action reads the
//! arguments of its own resource.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

#[actions]
impl Post {
    #[action(args(Post::TITLE))]
    async fn retitle(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = ctx.arg(Comment::BODY)?;
        Ok(Changeset::new())
    }
}

fn main() {}
