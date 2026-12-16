use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Owner {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(choices = items_filter)]
    #[index]
    owner_id: Option<Uuid>,
    #[belongs_to(key = owner_id, references = id)]
    owner: BelongsTo<Option<Owner>>,
}

// A filter of `Item`, not of the target `Owner`.
fn items_filter(_: &Actor) -> Filter<Item> {
    Filter::always()
}

fn main() {}
