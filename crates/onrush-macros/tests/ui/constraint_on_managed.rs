//! Validation constraints on framework-managed columns (created_at / updated_at /
//! soft_delete) are dead: the server stamps them; they are never validated client
//! input. Every dead constraint is reported at once, each at its attribute.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(created_at, min = 0)]
    created_at: i64,
    #[rush(updated_at, required)]
    updated_at: i64,
    #[rush(soft_delete, required)]
    deleted_at: Option<i64>,
}

fn main() {}
