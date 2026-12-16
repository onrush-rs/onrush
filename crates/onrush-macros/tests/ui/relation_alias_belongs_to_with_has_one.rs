//! `HasOne<T>` is the alias for a `#[has_one]` field; under `#[belongs_to]` it would
//! misname the relationship. The error lands on the type.
use onrush_orm::uuid::Uuid;
use onrush_orm::{HasMany, HasOne, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[has_many]
    items: HasMany<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    bin: HasOne<Bin>,
}

fn main() {}
