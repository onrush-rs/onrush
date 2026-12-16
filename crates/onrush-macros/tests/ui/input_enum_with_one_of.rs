//! An enum field already has its choices: `one_of` does not apply to it.
use onrush_orm::prelude::*;

#[derive(InputEnum)]
enum Level {
    Low,
    High,
}

#[derive(ActionInput)]
struct Triage {
    #[rush(one_of = ["low"])]
    level: Level,
}

fn main() {}
