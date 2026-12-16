//! A `readonly` field takes the value rules: they check the server `put`.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, one_of = ["open", "paid"], max_length = 8)]
    status: String,
    #[rush(readonly, datetime, min = 0)]
    paid_at: i64,
    #[rush(readonly, min_length = 2)]
    note: String,
    #[rush(readonly, email)]
    contact: String,
    #[rush(readonly, url)]
    site: String,
    #[rush(readonly, min = 0, max = 9)]
    rank: i64,
    #[rush(readonly, min = 0, max = 9)]
    ratio: f64,
    #[rush(readonly, min = 0.01, max = "99.99", scale = 2)]
    fee: Decimal,
}

#[derive(onrush_orm::InputEnum)]
enum Level {
    Low,
    #[rush(rename = "urgent")]
    High,
}

fn main() {
    assert_eq!(Level::High.as_str(), "urgent");
    assert_eq!(Level::Low.to_string(), "low");
}
