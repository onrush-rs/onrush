use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(sequence, default = 1)]
    #[unique]
    number: i64,
}

fn main() {}
