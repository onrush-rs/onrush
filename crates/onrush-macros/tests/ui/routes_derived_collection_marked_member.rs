//! A member action listed as `collection publish` would be mounted at `POST /posts/publish`, with
//! no id to run it on: refused at compile time, naming the fix.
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

    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::TITLE, "draft"))
    }
}

onrush_web::routes! {
    resources "/posts" => derived Post { actions collection publish; };
}

fn main() {}
