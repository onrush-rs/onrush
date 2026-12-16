//! `group_count` keys must be discrete (i64/String/bool): grouping by a float column
//! is a classic footgun (NaN, -0.0, rounding), so it must not typecheck.
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    rating: f64,
}

async fn demo(repo: &Repo) {
    let _ = repo.query::<Post>().group_count(Post::RATING).await;
}

fn main() {
    let _ = demo;
}
