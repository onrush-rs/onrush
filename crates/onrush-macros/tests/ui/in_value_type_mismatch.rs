//! `is_in` values are typed like `eq`: integers against a text column don't compile
//! (the `IntoFieldValue` bound carries the diagnostic naming the column type).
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
    let _ = Post::TITLE.is_in([1, 2, 3]);
}
