//! A validation constraint on the #[rush(actor)] owner column is dead: the server
//! stamps the owner from the signed-in actor; it is never validated client input.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(actor, required)]
    author_id: i64,
}

fn main() {}
