use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
#[rush(title = "A", title = "B")]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

fn main() {}
