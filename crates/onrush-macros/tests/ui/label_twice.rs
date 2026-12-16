use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label)]
    name: String,
    #[rush(label)]
    title: String,
}

fn main() {}
