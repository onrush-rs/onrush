//! A text rule needs a text field.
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
    let _ = Changeset::<Post>::new().validate_length(Post::VIEWS, None, Some(3));
}
