//! `run_with` is for an action that takes an input struct.
use onrush_orm::prelude::*;
use onrush_orm::{Repo, Result, actions};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[derive(ActionInput)]
struct Snooze {
    days: i64,
}

#[actions]
impl Post {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

async fn run(repo: &Repo, id: Uuid) {
    let _ = repo.run_with(Post::ACTION_PUBLISH, id, &Snooze { days: 1 }).await;
}

fn main() {}
