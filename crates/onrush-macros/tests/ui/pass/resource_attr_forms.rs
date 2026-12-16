//! Spellings `#[onrush_orm::resource]` accepts: `id = Uuid`, an inert `///` above the
//! attribute, and the struct-level `describe = false`.
use onrush_orm::Resource;

/// Inert attributes (docs) above the macro are fine.
#[onrush_orm::resource(id = Uuid)]
pub struct Tag {
    label: String,
}

#[onrush_orm::resource]
#[rush(describe = false)]
struct Quiet {
    /// Not published.
    note: String,
}

fn main() {
    let _ = Tag::resource_schema();
    assert!(Quiet::resource_schema().description.is_none());
    assert!(Quiet::resource_schema().field_description("note").is_none());
}
