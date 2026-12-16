//! A read policy scopes lists in SQL; a function of the parent row cannot.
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
    #[policy(read)]
    fn visible(actor: &Actor, payment: &Payment, order: &Order) -> Access {
        Access::allow()
    }
}

fn main() {}
