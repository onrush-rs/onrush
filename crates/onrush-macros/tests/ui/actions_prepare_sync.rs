//! `prepare` on a sync action is a compile error: the body could not read the value.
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

async fn prep(_ctx: &PrepareContext<'_>) -> Result<String> {
    Ok(String::new())
}

#[actions]
impl Post {
    #[action(prepare = prep)]
    fn retire(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
