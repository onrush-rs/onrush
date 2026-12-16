//! An action that declares `edges(none)` cannot be listed by a derived resource: refused at compile time.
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
    #[action(edges(none))]
    fn retire(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

onrush_web::routes! {
    resources "/posts" => derived Post { actions retire; };
}

fn main() {}
