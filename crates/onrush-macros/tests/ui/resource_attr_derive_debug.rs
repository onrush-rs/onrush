//! `#[onrush::resource]` provides `Debug` (redacting private fields): deriving it again
//! is reported at the user's own `Debug`, not as a bare conflicting-impl error.
#[onrush_orm::resource]
#[derive(Debug)]
struct Post {
    title: String,
}

fn main() {}
