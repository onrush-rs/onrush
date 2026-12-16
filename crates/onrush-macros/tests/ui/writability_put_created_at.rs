//! A `put` on a `created_at` column is a compile error (ADR 0006, A2).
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
    let _ = Changeset::<Post>::new().put(Post::CREATED_AT, 5);
}
