//! A hand-written `impl Actions` without the legacy flag conflicts with the derive's own
//! impl. This pins what rustc says (it is the coherence error; the derive's note names the
//! impl it conflicts with).
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

impl Actions for Doc {}

#[actions]
impl Doc {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
