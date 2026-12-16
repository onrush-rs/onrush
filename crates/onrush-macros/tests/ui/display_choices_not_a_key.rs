use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(choices = some_filter)]
    name: String,
}

fn some_filter(_: &Actor) -> Filter<Item> {
    Filter::always()
}

fn main() {}
