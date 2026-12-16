//! An action named like a relation field shadows the relation's accessor method.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[index]
    thread_id: Uuid,
    #[belongs_to(key = thread_id, references = id)]
    thread: BelongsTo<Thread>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Thread {
    #[key]
    #[auto]
    id: Uuid,
    #[has_many]
    comments: HasMany<Comment>,
}

#[actions]
impl Thread {
    #[action]
    fn comments(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn main() {}
