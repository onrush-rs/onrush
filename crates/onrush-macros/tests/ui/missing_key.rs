//! A model without a #[key] field: the primary key is what keeps the id out of the
//! mass-assignable set, so the derive refuses to guess.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct NoKey {
    title: String,
}

fn main() {}
