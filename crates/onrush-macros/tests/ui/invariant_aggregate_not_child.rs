//! `touched_by` names a child of the subject: a resource with a `#[rush(parent)]` on it.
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
impl Shop {
    #[invariant(aggregate, touched_by(Payment))]
    async fn add(_shop: &Shop, _ctx: &mut onrush_orm::InvariantCtx<'_>) -> onrush_orm::Result<()> {
        Ok(())
    }
}

fn main() {}
