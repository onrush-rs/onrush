//! A changeset never reads a `Secret` field.
use onrush_orm::prelude::*;

#[derive(ActionInput)]
pub struct NewPassword {
    password: Secret,
}

fn rules(cs: Changeset<NewPassword>) -> Changeset<NewPassword> {
    let _ = cs.get(NewPassword::PASSWORD);
    cs
}

fn main() {}
