//! A validation constraint on a #[rush(private)] field used to compile silently and
//! validate nothing — `private` takes the field off the validated input surface.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct User {
    #[key]
    #[auto]
    id: i64,
    #[rush(required, min_length = 3)]
    name: String,
    #[rush(private, required, min_length = 8)]
    password_hash: String,
}

fn main() {}
