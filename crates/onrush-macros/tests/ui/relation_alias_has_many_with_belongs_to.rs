//! `BelongsTo<T>` is the alias for a `#[belongs_to]` field; under `#[has_many]` it would
//! misname the relationship. The error lands on the type.
use onrush_orm::uuid::Uuid;
use onrush_orm::{BelongsTo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[has_many]
    items: BelongsTo<Vec<Item>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    bin: toasty::Deferred<Bin>,
}

fn main() {}
