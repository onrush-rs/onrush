//! A second `id = ..` is an error, not a silent last-wins.
#[onrush_orm::resource(id = uuid, id = i64)]
struct Post {
    title: String,
}

fn main() {}
