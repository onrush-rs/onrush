//! `ACTION_PUBLISH` is a field's handle here (`action_publish`), so the action `publish`
//! would define the same const. The error names both sides.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Todo {
    #[key]
    #[auto]
    id: Uuid,
    action_publish: bool,
}

#[actions]
impl Todo {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
