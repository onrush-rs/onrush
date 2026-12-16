//! An input field says required with its type.
use onrush_orm::prelude::*;

#[derive(ActionInput)]
struct Reason {
    #[rush(required)]
    reason: String,
}

fn main() {}
