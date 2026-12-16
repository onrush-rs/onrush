//! Old code: a field name as a string. Write the handle (`Post::TITLE`).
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

fn main() {
    let _ = Changeset::<Post>::new().put("title", "x");
}
