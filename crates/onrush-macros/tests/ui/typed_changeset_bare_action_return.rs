//! An action returns the changeset of its own resource: a bare `Changeset` is refused.
use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    views: i64,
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
    fn publish(&self) -> onrush_orm::Result<Changeset> {
        Ok(Changeset::new())
    }
}

fn main() {}
