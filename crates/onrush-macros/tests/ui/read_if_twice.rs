use onrush_orm::prelude::*;

fn managers(_: &Actor) -> bool {
    true
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(read_if = managers, read_if = managers)]
    note: String,
}

fn main() {}
