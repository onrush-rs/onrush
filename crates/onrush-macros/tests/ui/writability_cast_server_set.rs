//! A `cast` of a `readonly` column is a compile error (ADR 0006, A3).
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
    let params = std::collections::BTreeMap::new();
    let _ = Changeset::<Post>::new().cast(&params, Post::PUBLISHED);
}
