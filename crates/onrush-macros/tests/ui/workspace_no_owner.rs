use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[rush(workspace)]
struct Office {
    #[key]
    #[auto]
    id: i64,
    name: String,
}

fn main() {}
