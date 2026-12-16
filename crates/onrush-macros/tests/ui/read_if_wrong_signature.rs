use onrush_orm::prelude::*;

// A rule takes the viewer and answers a bool: this one answers a filter.
fn managers(_: &Actor) -> Filter<Item> {
    Filter::always()
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(read_if = managers)]
    note: String,
}

fn main() {}
