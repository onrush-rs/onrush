use onrush_orm::prelude::*;

fn name_of(i: &Item) -> usize {
    i.name.len()
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(label_with = name_of)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

fn main() {}
