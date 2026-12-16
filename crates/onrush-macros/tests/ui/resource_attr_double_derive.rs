//! Deriving what the attribute already derives is reported at the derive entry (the
//! attribute only sees the attributes written *below* it, so it goes first).
use onrush_orm::prelude::*;

#[onrush_orm::resource]
#[derive(Clone, toasty::Model)]
struct Post {
    title: String,
}

fn main() {}
