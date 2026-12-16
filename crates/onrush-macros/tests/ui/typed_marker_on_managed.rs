//! `#[rush(datetime)]`/`#[rush(decimal)]` on a framework-managed column is redundant
//! at best (the managed timestamps are already epoch seconds) and contradictory at
//! worst — the server stamps these columns; they are never cast client input.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(created_at, datetime)]
    created_at: i64,
    #[rush(updated_at, decimal)]
    updated_at: i64,
    #[rush(soft_delete, datetime)]
    deleted_at: Option<i64>,
}

fn main() {}
