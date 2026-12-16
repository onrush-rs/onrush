//! `sum`/`avg` are constrained to numeric fields at compile time: summing a text
//! column would be silent garbage on SQLite (SUM over text is 0.0), so it must not
//! typecheck.
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    views: i64,
}

async fn demo(repo: &Repo) {
    let _ = repo.query::<Post>().sum(Post::TITLE).await;
}

fn main() {
    let _ = demo;
}
