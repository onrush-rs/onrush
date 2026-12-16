//! A `soft_delete` column must be `Option<i64>`. The error names the marker, and the derived
//! `Serialize` (which writes the column only when it is set) adds no second error.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(soft_delete)]
    deleted_at: i64,
}

fn main() {}
