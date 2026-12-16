//! `avg` on a bool column is rejected at compile time (the average of a flag is a
//! rate — compute it from `count`s explicitly if that's what you mean).
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    published: bool,
}

async fn demo(repo: &Repo) {
    let _ = repo.query::<Post>().avg(Post::PUBLISHED).await;
}

fn main() {
    let _ = demo;
}
