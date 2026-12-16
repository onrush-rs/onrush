//! A collection action that the resource does not declare is a compile error at its own name
//! (`Post::ACTION_DRAFF` does not exist), as for a member action.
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
    resources "/posts" => derived Post { actions collection draff; };
}

fn main() {}
