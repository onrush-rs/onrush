//! `run_many` takes a member action's handle: a collection action's `CollectionActionRef`
//! creates one record and takes no ids, so it does not type-check (nor does `may_run_many`).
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

#[actions]
impl Post {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

async fn bulk(repo: &Repo, ids: &[Uuid], rows: &[Post]) {
    let _ = repo.run_many(Post::ACTION_DRAFT, ids).await;
    let _ = repo.as_actor(Actor::System).may_run_many(Post::ACTION_DRAFT, rows).await;
}

fn main() {}
