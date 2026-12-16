//! The legacy `min_len`/`max_len` keys were removed in 0.23: each is an error at the key the
//! user wrote, naming the replacement. The canonical spellings stay clean.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(min_len = 2, max_len = 80)]
    title: String,
    #[rush(min_length = 2, max_length = 80)]
    slug: String,
}

fn main() {}
