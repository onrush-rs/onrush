//! `args(..)` takes this resource's own field handles: another resource's handle of a field
//! with the same name is a type error, not that field read off this resource.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Draft {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

#[actions]
impl Post {
    #[action(args(Draft::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
