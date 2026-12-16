//! Every kind of `#[rush(default = ..)]` compiles, with the rules it must satisfy.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[rush(default = true)]
    active: bool,
    #[rush(default = -3, min = -5, max = 0)]
    delta: i64,
    #[rush(default = 1.5)]
    ratio: f64,
    #[rush(default = 2)]
    ratio2: f64,
    #[rush(required, default = "draft", one_of = ["draft", "live"], max_length = 10)]
    status: String,
    #[rush(default = "n/a")]
    note: Option<String>,
    #[rush(default = "19.99", scale = 2, min = 0.01, max = 999.99)]
    price: Decimal,
    #[rush(default = 0.5)]
    rate: Option<Decimal>,
    #[rush(readonly, default = "open")]
    state: String,
    #[rush(datetime, default = 86400)]
    due: i64,
    #[rush(decimal, default = 500)]
    cents: i64,
}

fn main() {
    assert_eq!(<Item as Resource>::rush_defaults().len(), 11);
}
