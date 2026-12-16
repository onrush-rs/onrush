use onrush_orm::prelude::*;

fn managers(_: &Actor) -> bool {
    true
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private, read_if = managers)]
    secret: Option<String>,
}

fn main() {}
