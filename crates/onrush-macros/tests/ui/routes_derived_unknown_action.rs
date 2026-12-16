//! A listed action that the resource does not declare is a compile error at the action's own
//! name (`Post::ACTION_PUBLSH` does not exist), not a 404 at runtime.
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

#[actions]
impl Post {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    #[action(edges(json, mcp))]
    fn export(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

onrush_web::routes! {
    resources "/posts" => derived Post { actions publsh; };
}

fn main() {}
