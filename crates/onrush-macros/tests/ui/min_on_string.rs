//! `min` is a numeric range constraint; on a String it used to compile and then
//! reject every submit with "is not a valid integer".
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min = 3)]
    title: String,
}

fn main() {}
