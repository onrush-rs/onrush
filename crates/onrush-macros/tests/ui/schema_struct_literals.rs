//! The relationship/identity/output schema types are `#[non_exhaustive]`: outside
//! `onrush-orm` they are built with their `new` constructors, never a struct literal, so
//! new metadata can be added without breaking callers.
use onrush_orm::{FieldType, IdentitySpec, OutputFieldSpec, RelKind, RelationshipSpec};

fn main() {
    let _ = RelationshipSpec {
        name: "author",
        kind: RelKind::BelongsTo,
        target: "User",
        foreign_key: None,
    };
    let _ = IdentitySpec {
        name: "email",
        fields: &["email"],
    };
    let _ = OutputFieldSpec {
        name: "title",
        field_type: FieldType::Text,
        nullable: false,
    };
}
