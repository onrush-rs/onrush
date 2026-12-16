//! A `#[rush(validate = ..)]` hook of another model does not fit the resource.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
}

fn comment_rules(cs: Changeset<Comment>) -> Changeset<Comment> {
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = comment_rules)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

fn main() {}
