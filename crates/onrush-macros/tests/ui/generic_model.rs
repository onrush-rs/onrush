//! #[derive(Resource)] can't support a generic model — the generated code
//! (FieldRef consts, Changeset, ownership impls) has nowhere to carry the type
//! parameter, and a resource is meant to be a concrete, 'static row type.
//!
//! The pinned .stderr has TWO errors, not one: toasty::Model's own derive
//! already rejects generics independently ("model generics are not
//! supported") before Resource's own guard ever runs. Both errors are
//! intentional — this is the common case (the two derives stacked), so both
//! their diagnostics matter, and neither obscures the other. Don't "fix" this
//! down to one error via TRYBUILD=overwrite without checking first.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Wrapper<T> {
    #[key]
    #[auto]
    id: i64,
    value: T,
}

fn main() {}
