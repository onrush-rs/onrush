use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label)]
    views: i64,
}

fn main() {}
