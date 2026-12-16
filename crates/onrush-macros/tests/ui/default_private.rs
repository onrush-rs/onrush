//! A private column has no default.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(private, default = "x")]
    secret: Option<String>,
}

fn main() {}
