//! #[rush(min = N, max = M)] where min > max can never pass validation for any
//! input — reject it at compile time, at the attribute, rather than let every
//! submission fail validation with no clue why.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Product {
    #[key]
    #[auto]
    id: i64,
    #[rush(min = 10, max = 5)]
    quantity: i64,
}

fn main() {}
