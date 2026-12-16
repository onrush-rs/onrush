//! `IsDeferred` is sealed: the derive's "this relation really is `toasty::Deferred`"
//! assertion cannot be satisfied by an impl on a type of your own.
use onrush_orm::rel_probe::IsDeferred;

struct Mine;

impl IsDeferred for Mine {}

fn main() {}
