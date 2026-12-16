use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label, private)]
    name: Option<String>,
}

fn main() {}
