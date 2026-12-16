//! A `prepare` function takes `&PrepareContext` and returns `Result<T>`: another shape is a type error at the path.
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
    #[rush(readonly)]
    published: bool,
}

fn prep(_n: u32) -> u32 {
    0
}

#[actions]
impl Post {
    #[action(prepare = prep)]
    async fn retire(&self, _ctx: &ActionContext) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
