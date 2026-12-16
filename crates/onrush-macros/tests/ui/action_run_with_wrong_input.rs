//! `run_with` checks the input type against the action at compile time.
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

#[derive(ActionInput)]
struct Other {
    days: i64,
}

#[actions]
impl Post {
    #[action]
    fn snooze(&self, input: &Snooze) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new())
    }
}

async fn run(repo: &Repo, id: Uuid) {
    let _ = repo.run_with(Post::ACTION_SNOOZE, id, &Other { days: 1 }).await;
}

fn main() {}
