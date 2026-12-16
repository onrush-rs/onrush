//! `id = ..` next to an explicit `#[key]` has nothing to insert.
use onrush_orm::uuid::Uuid;

#[onrush_orm::resource(id = uuid)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

fn main() {}
