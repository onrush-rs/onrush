//! An input type is a scalar that a form can render.
use onrush_orm::prelude::*;

#[derive(ActionInput)]
struct Odd {
    when: std::time::Duration,
}

fn main() {}
