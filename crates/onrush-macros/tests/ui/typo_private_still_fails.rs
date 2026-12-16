//! A typo in a security attribute (`private`) is still a compile error. The error recovery
//! emits the model's items from a copy without field attributes, but the error stays, so the
//! build never succeeds with the hash serialized.
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(privte)]
    password_hash: String,
}

fn main() {
    let _ = User::PASSWORD_HASH;
}
