//! The derive classifies a relation field as deferred by its *written* name, and a
//! deferred field is skipped by the eager-exposure check that keeps `ActorRepo` reads
//! owner-scoped. A user type merely named `HasMany` that Toasty loads eagerly must
//! therefore fail the build (fail closed), never count as deferred.
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};

type HasMany<T> = Vec<T>;

#[derive(Clone, toasty::Model, Resource)]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    items: HasMany<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    bin: toasty::Deferred<Bin>,
}

fn main() {}
