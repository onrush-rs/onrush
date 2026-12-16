//! A `readonly` field takes the value rules (ADR 0019). Client input never reaches the column,
//! but a server `put` is checked on every write path.

use onrush_orm::{Changeset, Error, Repo, Resource, toasty, uuid::Uuid};

#[derive(Clone, toasty::Model, Resource)]
#[table = "readonly_rule_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(readonly, one_of = ["open", "paid"])]
    status: String,
    #[rush(readonly, max_length = 4)]
    code: Option<String>,
    #[rush(readonly, min = 0)]
    cents: i64,
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Order>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn field_error(result: onrush_orm::Result<Order>, field: &str) -> bool {
    match result {
        Err(Error::Validation(errors)) => errors.get(field).is_some(),
        _ => false,
    }
}

#[tokio::test]
async fn a_server_put_is_held_to_one_of_length_and_min() {
    let repo = repo().await;
    let ok = repo
        .create_with::<Order>(
            Changeset::new()
                .put(Order::NOTE, "n")
                .put(Order::STATUS, "open")
                .put(Order::CODE, Some("ab".to_string()))
                .put(Order::CENTS, 5),
        )
        .await
        .unwrap();
    assert_eq!(ok.status, "open");

    let bad_status = repo
        .create_with::<Order>(
            Changeset::new()
                .put(Order::NOTE, "n")
                .put(Order::STATUS, "bogus"),
        )
        .await;
    assert!(field_error(bad_status, "status"));
    let long = repo
        .create_with::<Order>(
            Changeset::new()
                .put(Order::NOTE, "n")
                .put(Order::STATUS, "open")
                .put(Order::CODE, Some("abcde".to_string())),
        )
        .await;
    assert!(field_error(long, "code"));
    let negative = repo
        .create_with::<Order>(
            Changeset::new()
                .put(Order::NOTE, "n")
                .put(Order::STATUS, "open")
                .put(Order::CENTS, -1),
        )
        .await;
    assert!(field_error(negative, "cents"));

    // An update checks the put value; an update that does not touch the field leaves it alone.
    let paid = repo
        .update_with::<Order>(ok.id, Changeset::new().put(Order::STATUS, "paid"))
        .await
        .unwrap();
    assert_eq!(paid.status, "paid");
    let refused = repo
        .update_with::<Order>(ok.id, Changeset::new().put(Order::STATUS, "gone"))
        .await;
    assert!(field_error(refused, "status"));
    let renamed = repo
        .update_with::<Order>(ok.id, Changeset::new().put(Order::NOTE, "m"))
        .await
        .unwrap();
    assert_eq!(renamed.status, "paid");
}

#[tokio::test]
async fn client_input_cannot_reach_a_readonly_field() {
    let repo = repo().await;
    let params = [("note", "n"), ("status", "paid")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    // `status` is dropped (not writable), so the create stores the type default, the empty
    // string. `one_of` skips a blank value, as it does on a writable field.
    let order = repo.create::<Order>(&params).await.unwrap();
    assert_eq!(order.status, "");
}

/// A hook that `put`s a readonly field is held to its rule.
fn stamp_status(cs: Changeset<Stamped>) -> Changeset<Stamped> {
    match cs.get(Stamped::NOTE).as_deref() {
        Some("bad") => cs.put(Stamped::STATUS, "bogus"),
        _ => cs.put(Stamped::STATUS, "open"),
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "readonly_rule_stamped"]
#[rush(validate = stamp_status)]
struct Stamped {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(readonly, one_of = ["open", "paid"])]
    status: String,
}

#[onrush_orm::actions]
impl Order {
    /// Return a changeset that breaks the rule of a readonly field.
    #[action]
    fn spoil(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "spoiled"))
    }

    /// Nothing to do: no write, so no check.
    #[action]
    fn noop(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::unchanged())
    }
}

async fn full_repo() -> Repo {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Stamped>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn open_order(repo: &Repo) -> Order {
    repo.create_with::<Order>(
        Changeset::new()
            .put(Order::NOTE, "n")
            .put(Order::STATUS, "open")
            .put(Order::CENTS, 1),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn every_write_path_checks_a_readonly_rule() {
    let repo = full_repo().await;
    let order = open_order(&repo).await;

    // A bulk write checks the put value.
    let bulk = repo
        .query::<Order>()
        .update_all(Changeset::new().put(Order::STATUS, "bogus"))
        .await;
    assert!(
        matches!(bulk, Err(Error::Validation(ref e)) if e.get("status").is_some()),
        "{bulk:?}"
    );
    // A transaction checks it.
    let in_tx = repo
        .transaction(async |tx| {
            tx.update_with::<Order>(order.id, Changeset::new().put(Order::STATUS, "bogus"))
                .await
        })
        .await;
    assert!(field_error(in_tx, "status"));
    // A typed action's changeset is checked; `unchanged()` writes nothing and checks nothing.
    let spoiled = repo.run(Order::ACTION_SPOIL, order.id).await;
    assert!(field_error(spoiled, "status"));
    let same = repo.run(Order::ACTION_NOOP, order.id).await.unwrap();
    assert_eq!(same.status, "open");
    // A hook `put` is checked after the hook.
    let ok = repo
        .create_with::<Stamped>(Changeset::new().put(Stamped::NOTE, "fine"))
        .await
        .unwrap();
    assert_eq!(ok.status, "open");
    let hooked = repo
        .create_with::<Stamped>(Changeset::new().put(Stamped::NOTE, "bad"))
        .await;
    assert!(matches!(hooked, Err(Error::Validation(ref e)) if e.get("status").is_some()));
    // The stored row is unchanged.
    let stored = repo.fetch::<Order>(order.id).await.unwrap().unwrap();
    assert_eq!(stored.status, "open");
}

#[tokio::test]
async fn a_create_that_does_not_put_the_field_stores_the_type_default() {
    let repo = full_repo().await;
    // `one_of` skips a blank value, and `min = 0` holds for 0, so the type default passes.
    let order = repo
        .create_with::<Order>(Changeset::new().put(Order::NOTE, "n"))
        .await
        .unwrap();
    assert_eq!(
        (order.status.as_str(), order.cents, order.code.clone()),
        ("", 0, None)
    );
}

#[tokio::test]
async fn a_stored_row_that_breaks_a_new_rule_does_not_block_other_updates() {
    let repo = full_repo().await;
    let order = open_order(&repo).await;
    // A row written before the rule existed (raw SQL stands in for the old code).
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::query("UPDATE readonly_rule_orders SET status = 'legacy' WHERE id = ?")
        .bind(onrush_orm::sql::id_value(&repo, order.id))
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    // An update that does not put the field leaves it alone and passes.
    let renamed = repo
        .update_with::<Order>(order.id, Changeset::new().put(Order::NOTE, "m"))
        .await
        .unwrap();
    assert_eq!(
        (renamed.note.as_str(), renamed.status.as_str()),
        ("m", "legacy")
    );
    // A put of the field must satisfy the rule.
    let fixed = repo
        .update_with::<Order>(order.id, Changeset::new().put(Order::STATUS, "paid"))
        .await
        .unwrap();
    assert_eq!(fixed.status, "paid");
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "readonly_rule_tills"]
struct Till {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly, min = 1)]
    lane: i64,
}

#[tokio::test]
async fn a_rule_checks_a_put_never_the_type_default() {
    let repo = Repo::builder()
        .register::<Till>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // As on a writable field, a rule judges a value that a write sends or puts. A create that
    // does not put the field stores the type default unchecked, so put it on every create.
    let unset = repo
        .create_with::<Till>(Changeset::new().put(Till::NAME, "t"))
        .await
        .unwrap();
    assert_eq!(unset.lane, 0);
    let zero = repo
        .create_with::<Till>(Changeset::new().put(Till::NAME, "t").put(Till::LANE, 0))
        .await;
    assert!(matches!(zero, Err(Error::Validation(ref e)) if e.get("lane").is_some()));
}

/// A readonly field with a rule takes a `default` that the derive checks against the rule at
/// compile time, so a create that does not put the field stores a valid value.
#[derive(Clone, toasty::Model, Resource)]
#[table = "readonly_rule_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly, one_of = ["open", "closed"], default = "open")]
    status: String,
    #[rush(readonly, min = 1, default = 1)]
    lane: i64,
}

#[tokio::test]
async fn a_readonly_default_is_a_valid_start_value() {
    let repo = Repo::builder()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let params = [("title", "t"), ("status", "closed"), ("lane", "9")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    // The client cannot set a readonly field: the defaults apply.
    let ticket = repo.create::<Ticket>(&params).await.unwrap();
    assert_eq!((ticket.status.as_str(), ticket.lane), ("open", 1));
    // A server put is still held to the rule.
    let bad = repo
        .update_with::<Ticket>(ticket.id, Changeset::new().put(Ticket::STATUS, "gone"))
        .await;
    assert!(matches!(bad, Err(Error::Validation(ref e)) if e.get("status").is_some()));
}
