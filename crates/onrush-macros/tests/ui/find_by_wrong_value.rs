//! The typed `find_by` ties the value to the column type and the model to the handle.
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: i64,
    #[unique]
    sku: String,
}

async fn lookups(repo: &Repo) {
    // An integer is not text: a compile error, not a lookup that matches nothing.
    let _ = repo.find_by(Item::SKU, 42).await;
}

fn main() {
    let _ = lookups;
}
