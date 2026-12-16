//! A repeated flag attribute is rejected at the second occurrence — including a
//! repeat across two separate #[rush(...)] attributes on the same field.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct User {
    #[key]
    #[auto]
    id: i64,
    name: String,
    #[rush(private)]
    #[rush(private)]
    token: String,
}

fn main() {}
