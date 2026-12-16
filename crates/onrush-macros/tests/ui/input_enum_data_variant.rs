//! An input enum is fieldless: a variant that carries data is refused.
use onrush_orm::prelude::*;

#[derive(InputEnum)]
enum Choice {
    Plain,
    WithData(String),
}

fn main() {}
