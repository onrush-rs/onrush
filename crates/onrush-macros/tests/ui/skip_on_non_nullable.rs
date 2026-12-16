//! `skip` excludes the field from the generated INSERT — on a non-nullable,
//! non-#[auto] column that makes every plain `create` a database error (500).
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Page {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    #[rush(skip)]
    internal_note: String,
}

fn main() {}
