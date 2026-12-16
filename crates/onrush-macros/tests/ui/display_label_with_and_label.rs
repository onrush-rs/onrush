use onrush_orm::prelude::*;

fn name_of(i: &Item) -> String {
    i.name.clone()
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(label_with = name_of)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label)]
    name: String,
}

fn main() {}
