use onrush_orm::prelude::*;

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(read_if = managers)]
    note: String,
    #[rush(readonly, read_if = managers)]
    margin: i64,
}

fn main() {
    let schema = Item::resource_schema();
    assert!(schema.read_restricted("note"));
    assert!(!schema.read_restricted("id"));
    assert_eq!(schema.hidden_for(&Actor::Anonymous), ["note", "margin"]);
    assert!(schema.hidden_for(&Actor::System).is_empty());
}
