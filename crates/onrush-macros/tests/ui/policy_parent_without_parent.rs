//! A parent-aware policy needs a resource with a `#[rush(parent)]` column.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Access;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
}

#[derive(Clone, toasty::Model, Resource)]
struct Payment {
    #[key]
    #[auto]
    id: Uuid,
}

#[actions]
impl Payment {
    #[policy(create)]
    fn add(actor: &Actor, payment: &Payment, order: &Order) -> Access {
        Access::allow()
    }
}

fn main() {}
