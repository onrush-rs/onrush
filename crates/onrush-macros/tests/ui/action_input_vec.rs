//! An action input cannot hold a list.
use onrush_orm::prelude::*;

#[derive(ActionInput)]
struct Tags {
    tags: Vec<String>,
}

fn main() {}
