//! A field-level `#[unique]` on a `Decimal` has no `find_by` key: SQLite would compare the text,
//! so `1.5` and `1.50` would be two values. The error says why.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Rate {
    #[key]
    #[auto]
    id: i64,
    #[unique]
    value: Decimal,
}

fn main() {}
