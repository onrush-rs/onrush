//! Two variants cannot share a wire name.
use onrush_orm::prelude::*;

#[derive(InputEnum)]
enum Choice {
    HighPriority,
    #[rush(rename = "high_priority")]
    Urgent,
}

fn main() {}
