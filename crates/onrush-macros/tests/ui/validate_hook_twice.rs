//! A resource has one validation hook; two is an error rather than a silent last-wins.
use onrush_orm::{Changeset, Resource, toasty};

fn a(cs: Changeset<Post>) -> Changeset<Post> {
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = a, validate = a)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    title: String,
}

fn main() {}
