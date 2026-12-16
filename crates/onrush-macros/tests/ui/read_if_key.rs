use onrush_orm::prelude::*;

fn managers(_: &Actor) -> bool {
    true
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    #[rush(read_if = managers)]
    id: Uuid,
}

fn main() {}
