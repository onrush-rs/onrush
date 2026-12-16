//! Plain `private`/`actor`/`skip`/managed fields — *without* validation constraints —
//! still compile: the constraint-on-a-non-validated-field rejection only fires when a
//! constraint is actually declared on such a field.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Account {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min_length = 1)]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(skip)]
    cached: Option<String>,
    #[rush(actor)]
    owner_id: i64,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

fn main() {
    // The public (mass-assignable, validated) input surface excludes all of them.
    assert_eq!(<Account as Resource>::permitted(), &["email"]);
}
