//! `required` and `textarea` describe client input, so they stay errors on a `readonly` field.
//! The value rules (`one_of`, length, `min`, `max`) are allowed: they check the server `put`.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, required, one_of = ["open", "paid"])]
    status: String,
}

fn main() {}
