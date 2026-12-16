//! `#[rush(attachment)]` is mutually exclusive with the other ownership/typed markers
//! on the same field — an attachment column is a plain server-managed storage key, not
//! also a secret, an owner column, or a timestamp/decimal.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Bad {
    #[key]
    #[auto]
    id: i64,
    #[rush(attachment, private)]
    cover: Option<String>,
}

fn main() {}
