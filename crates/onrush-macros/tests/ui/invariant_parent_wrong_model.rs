//! The second parameter of a parent-aware invariant must be the parent of the `#[rush(parent)]`
//! column.
use onrush_orm::prelude::*;
use onrush_orm::actions;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[has_many]
    payments: HasMany<Payment>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Shop {
    #[key]
    #[auto]
    id: Uuid,
}

#[derive(Clone, toasty::Model, Resource)]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

#[actions]
impl Payment {
    #[invariant(create)]
    fn add(_payment: &Payment, _shop: &Shop) -> onrush_orm::Result<()> {
        Ok(())
    }
}

fn main() {}
