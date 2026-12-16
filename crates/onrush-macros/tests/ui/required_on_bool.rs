//! `required` on a bare bool can never mean "must be checked": a checkbox submits
//! `false` when unchecked (never blank). This used to make every unchecked-create
//! fail validation with no visible error.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    published: bool,
}

fn main() {}
