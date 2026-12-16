//! `readonly` combines with `datetime` and `decimal` (0.30): the marker picks how the column
//! reads and shows, and only server code writes it. `scale` also fits a `readonly` decimal.
use onrush_orm::{Decimal, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Payment {
    #[key]
    #[auto]
    id: i64,
    #[rush(readonly, datetime)]
    paid_at: Option<i64>,
    #[rush(readonly, decimal)]
    fee: i64,
    #[rush(readonly, scale = 2)]
    total: Decimal,
}

fn main() {
    let _ = Payment::PAID_AT;
    let _ = Payment::FEE;
    let _ = Payment::TOTAL;
}
