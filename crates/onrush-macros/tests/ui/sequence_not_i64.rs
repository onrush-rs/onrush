use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(sequence)]
    #[unique]
    number: String,
}

fn main() {}
