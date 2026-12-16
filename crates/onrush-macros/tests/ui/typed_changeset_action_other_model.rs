//! An action returns the changeset of its own resource: a changeset of another model is a
//! mismatch at the return type.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
}

#[onrush_orm::actions]
impl Post {
    #[action]
    fn publish(&self) -> onrush_orm::Result<Changeset<Comment>> {
        Ok(Changeset::new().put(Comment::BODY, "x"))
    }
}

fn main() {}
