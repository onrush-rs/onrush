use onrush_orm::prelude::*;

fn picker(i: &Item) -> String {
    i.name.clone()
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(picker_label_with = picker)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

fn main() {}
