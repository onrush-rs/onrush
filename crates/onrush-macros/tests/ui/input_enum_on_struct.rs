//! `InputEnum` derives on an enum, not on a struct.
use onrush_orm::prelude::*;

#[derive(InputEnum)]
struct Choice {
    reason: String,
}

fn main() {}
