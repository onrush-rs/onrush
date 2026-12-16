//! An input field cannot share a name with a relation of the resource. The error names the
//! field and says "relation".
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

#[derive(ActionInput)]
struct Move {
    note: String,
    thread: String,
}

#[actions]
impl Comment {
    #[action]
    fn relocate(&self, input: &Move) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new())
    }
}

fn main() {}
