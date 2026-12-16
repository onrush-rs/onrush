use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
#[unique(shop_id, number)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    shop_id: Uuid,
    #[rush(sequence(scope = shop_id))]
    number: i64,
}

fn main() {}
