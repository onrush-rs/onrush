//! `min_length` is a text-length constraint; on an i64 it used to "validate" the digit
//! count of the textual param.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Counter {
    #[key]
    #[auto]
    id: i64,
    #[rush(min_length = 2)]
    count: i64,
}

fn main() {}
