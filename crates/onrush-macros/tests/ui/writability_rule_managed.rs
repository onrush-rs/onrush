//! A rule on a managed column is a compile error (ADR 0006, A5).
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: Uuid,
    #[rush(created_at)]
    created_at: i64,
    #[rush(skip)]
    note: Option<String>,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

fn main() {
    let _ = Changeset::<Post>::new().validate_required(Post::CREATED_AT);
    let _ = Changeset::<Post>::new().validate_length(Post::NOTE, Some(1), None);
}
