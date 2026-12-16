//! `is_null()` exists only on `Option`-typed field handles: a non-nullable column
//! can never be NULL, so the test would be dead weight — rejected at compile time.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
}

fn main() {
    let _ = Post::TITLE.is_null();
}
