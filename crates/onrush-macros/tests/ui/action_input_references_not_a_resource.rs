use onrush_orm::prelude::*;

struct Nothing;

#[derive(ActionInput)]
struct Pick {
    #[rush(references = Nothing)]
    product_id: Uuid,
}

fn main() {}
