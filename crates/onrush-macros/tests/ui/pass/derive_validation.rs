//! Every resource-validation attribute together: the declarative text rules, a
//! struct-level hook, and a read-only column.
use onrush_orm::{Changeset, Resource, toasty};

fn rules(cs: Changeset<Account>) -> Changeset<Account> {
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = rules)]
struct Account {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, email, min_length = 3, max_length = 80)]
    contact: String,
    #[rush(url)]
    site: Option<String>,
    #[rush(one_of = ["free", "pro"])]
    plan: String,
    #[rush(readonly)]
    verified: bool,
}

fn main() {
    let _ = Account::resource_schema();
}
