use onrush_orm::prelude::*;

fn managers(_: &Actor) -> bool {
    true
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label, read_if = managers)]
    name: String,
}

fn main() {}
