//! `BelongsTo<T>` is the alias for a `#[belongs_to]` field; under `#[has_one]` it would
//! misname the relationship. The error lands on the type.
use onrush_orm::uuid::Uuid;
use onrush_orm::{BelongsTo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[has_one]
    profile: BelongsTo<Profile>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Profile {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    user_id: Uuid,
    #[belongs_to(key = user_id, references = id)]
    user: toasty::Deferred<User>,
}

fn main() {}
