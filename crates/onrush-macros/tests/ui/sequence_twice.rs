use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(sequence)]
    #[unique]
    number: i64,
    #[rush(sequence)]
    #[unique]
    other: i64,
}

fn main() {}
