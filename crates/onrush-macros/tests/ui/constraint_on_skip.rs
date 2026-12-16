//! A validation constraint on a #[rush(skip)] field is dead: `skip` removes the
//! field from the writable surface, so it is never cast or validated.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Page {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(skip, max_length = 100)]
    cached_html: Option<String>,
}

fn main() {}
