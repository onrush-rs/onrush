//! `min`/`max` accept numeric and text fields; a bool has no useful extreme, so the
//! call must not typecheck.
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
    let _ = repo.query::<Post>().min(Post::PUBLISHED).await;
}

fn main() {
    let _ = demo;
}
