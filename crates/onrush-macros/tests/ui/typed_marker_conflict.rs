//! A column holds epoch seconds *or* a money amount — `#[rush(datetime)]` and
//! `#[rush(decimal)]` on the same field contradict each other.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Ledger {
    #[key]
    #[auto]
    id: i64,
    #[rush(datetime, decimal)]
    amount: i64,
}

fn main() {}
