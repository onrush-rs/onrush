use onrush_orm::prelude::*;

#[derive(Clone, toasty::Model, Resource)]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(label)]
    name: String,
}

#[derive(ActionInput)]
struct Pick {
    #[rush(references = Product)]
    name: String,
}

fn main() {}
