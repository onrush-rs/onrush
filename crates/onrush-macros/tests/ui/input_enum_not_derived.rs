//! An enum field needs the `InputEnum` derive.
use onrush_orm::prelude::*;

enum Level {
    Low,
    High,
}

#[derive(ActionInput)]
struct Triage {
    level: Level,
}

fn main() {}
