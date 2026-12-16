//! A struct variant is data too.
use onrush_orm::prelude::*;

#[derive(InputEnum)]
enum Choice {
    Plain,
    Named { reason: String },
}

fn main() {}
