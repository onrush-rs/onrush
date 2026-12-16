//! `email` is a text constraint; on an i64 it is a compile error with the text-constraint note.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(email)]
    count: i64,
}

fn main() {}
