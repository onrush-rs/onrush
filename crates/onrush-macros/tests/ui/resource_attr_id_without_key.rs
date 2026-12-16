//! An `id` field without `#[key]` would collide with the inserted key: one pointed
//! error at the user's field instead of E0124 plus a cascade of Toasty type errors.
#[onrush_orm::resource]
struct Post {
    id: i64,
    title: String,
}

fn main() {}
