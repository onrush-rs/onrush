//! A changeset that nothing names has no model.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    views: i64,
}

async fn run(repo: &Repo) {
    let _ = repo.create_with(Changeset::new()).await;
}

fn main() {}
