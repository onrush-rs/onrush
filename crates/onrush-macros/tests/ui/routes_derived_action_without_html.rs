//! An action whose `#[action(edges(..))]` leaves out `html` cannot be mounted by a derived
//! resource: refused at compile time, naming the action.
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
    resources "/posts" => derived Post { actions publish, export; };
}

fn main() {}
