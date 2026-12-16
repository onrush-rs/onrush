//! A key that an actor sends must name a row the actor can read (ADR 0015). Shared by the SQLite
//! test (`references.rs`, one `#[tokio::test]` per case) and the PostgreSQL lane (`postgres.rs`,
//! every case on one database).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionInput, Actor, Changeset, Error, Filter, Repo, Resource, Result, actions, toasty,
};

/// Owner-scoped, soft-deleted: the typical tenant row.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfCustomer {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(label)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// Not actor-aware: a trusted target. The row only has to exist.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfNote {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// A declared read policy: published cards are public, drafts are the owner's.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfCard {
    #[key]
    #[auto]
    pub id: Uuid,
    pub title: String,
    #[rush(readonly)]
    pub published: bool,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl RfCard {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<RfCard> {
        Filter::owned_by(actor).or(RfCard::PUBLISHED.eq(true))
    }
}

/// An owner-scoped parent of a parent-scoped target.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfBin {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub slots: onrush_orm::HasMany<RfSlot>,
    #[has_many]
    pub lines: onrush_orm::HasMany<RfLine>,
}

/// Parent-scoped and not actor-aware, with a key of its own: written trusted under its bin.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfLine {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(parent)]
    #[index]
    pub bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    pub rf_bin: onrush_orm::BelongsTo<RfBin>,
    #[index]
    pub customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    pub customer: onrush_orm::BelongsTo<Option<RfCustomer>>,
}

#[actions]
impl RfLine {
    /// Assign a customer.
    #[action(args(RfLine::CUSTOMER_ID), many)]
    fn assign(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfLine::STATUS, "assigned"))
    }

    /// A line for a customer.
    #[action(args(RfLine::NAME, RfLine::CUSTOMER_ID))]
    fn add() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfLine::STATUS, "added"))
    }
}

/// Two owner-scoped models with one name, in two modules: two tables, `i64` keys.
pub mod twin_a {
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "rf_twins_a"]
    #[rush(describe = false)]
    pub struct RfTwin {
        #[key]
        #[auto]
        pub id: i64,
        pub name: String,
        #[rush(actor)]
        pub owner_id: i64,
    }
}

pub mod twin_b {
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "rf_twins_b"]
    #[rush(describe = false)]
    pub struct RfTwin {
        #[key]
        #[auto]
        pub id: i64,
        pub name: String,
        #[rush(actor)]
        pub owner_id: i64,
    }
}

/// One key to each twin.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfPair {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(actor)]
    pub owner_id: i64,
    #[index]
    pub a_id: Option<i64>,
    #[belongs_to(key = a_id, references = id)]
    pub a: onrush_orm::BelongsTo<Option<twin_a::RfTwin>>,
    #[index]
    pub b_id: Option<i64>,
    #[belongs_to(key = b_id, references = id)]
    pub b: onrush_orm::BelongsTo<Option<twin_b::RfTwin>>,
}

/// Not actor-aware and not parent-scoped: the edges write it trusted, as its caller.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfTicket {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[rush(readonly)]
    pub status: String,
    #[index]
    pub customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    pub customer: onrush_orm::BelongsTo<Option<RfCustomer>>,
}

#[actions]
impl RfTicket {
    /// Route to a customer.
    #[action(args(RfTicket::CUSTOMER_ID), many)]
    fn route(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfTicket::STATUS, "routed"))
    }

    /// Open a ticket for a customer.
    #[action(args(RfTicket::LABEL, RfTicket::CUSTOMER_ID))]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfTicket::STATUS, "open"))
    }
}

/// Parent-scoped, not actor-aware: readable only under a readable bin.
#[derive(Clone, toasty::Model, Resource)]
pub struct RfSlot {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[rush(parent)]
    #[index]
    pub bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    pub rf_bin: onrush_orm::BelongsTo<RfBin>,
}

/// An integer key, trusted.
#[derive(Clone, toasty::Model, Resource)]
#[rush(describe = false)]
pub struct RfCounter {
    #[key]
    #[auto]
    pub id: i64,
    pub name: String,
}

/// What `ship` takes: a customer that the actor can read.
#[derive(ActionInput)]
pub struct Ship {
    #[rush(references = RfCustomer)]
    buyer: Uuid,
    #[rush(references = RfCustomer)]
    second: Option<Uuid>,
}

/// What `rebuy` takes: a plain key, no check (the body `put`s it).
#[derive(ActionInput)]
pub struct Rebuy {
    target: Uuid,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct RfOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[index]
    pub customer_id: Option<Uuid>,
    #[belongs_to(key = customer_id, references = id)]
    pub customer: onrush_orm::BelongsTo<Option<RfCustomer>>,
    #[index]
    pub note_id: Option<Uuid>,
    #[belongs_to(key = note_id, references = id)]
    pub note: onrush_orm::BelongsTo<Option<RfNote>>,
    #[index]
    pub card_id: Option<Uuid>,
    #[belongs_to(key = card_id, references = id)]
    pub card: onrush_orm::BelongsTo<Option<RfCard>>,
    #[index]
    pub slot_id: Option<Uuid>,
    #[belongs_to(key = slot_id, references = id)]
    pub slot: onrush_orm::BelongsTo<Option<RfSlot>>,
    #[index]
    pub counter_id: Option<i64>,
    #[belongs_to(key = counter_id, references = id)]
    pub counter: onrush_orm::BelongsTo<Option<RfCounter>>,
    /// A reference that an app chose not to check.
    #[rush(references_unchecked)]
    #[index]
    pub shared_id: Option<Uuid>,
    #[belongs_to(key = shared_id, references = id)]
    pub shared: onrush_orm::BelongsTo<Option<RfCustomer>>,
}

#[actions]
impl RfOrder {
    /// Assign a customer.
    #[action(args(RfOrder::CUSTOMER_ID), many)]
    fn assign(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfOrder::STATUS, "assigned"))
    }

    /// Ship to a customer.
    #[action]
    fn ship(&self, input: &Ship) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new().put(RfOrder::STATUS, "shipped"))
    }

    /// Ship many orders to one customer.
    #[action(many)]
    fn ship_all(&self, input: &Ship) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new().put(RfOrder::STATUS, "shipped"))
    }

    /// The server sets the key: trusted code.
    #[action]
    fn rebuy(&self, input: &Rebuy) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfOrder::CUSTOMER_ID, input.target))
    }

    /// A collection action that creates an order for a customer.
    #[action(args(RfOrder::LABEL, RfOrder::CUSTOMER_ID))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RfOrder::STATUS, "draft"))
    }

    /// A collection action that takes an input.
    #[action]
    fn quick(input: &Ship) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(Changeset::new()
            .put(RfOrder::LABEL, "quick")
            .put(RfOrder::STATUS, "quick"))
    }
}

pub const TABLES: [&str; 12] = [
    "rf_pairs",
    "rf_twins_a",
    "rf_twins_b",
    "rf_orders",
    "rf_tickets",
    "rf_lines",
    "rf_slots",
    "rf_bins",
    "rf_cards",
    "rf_notes",
    "rf_counters",
    "rf_customers",
];

pub fn builder() -> onrush_orm::RepoBuilder {
    Repo::builder()
        .register::<RfCustomer>()
        .register::<RfNote>()
        .register::<RfCard>()
        .register::<RfBin>()
        .register::<RfSlot>()
        .register::<RfCounter>()
        .register::<RfOrder>()
        .register::<RfLine>()
        .register::<RfTicket>()
        .register::<twin_a::RfTwin>()
        .register::<twin_b::RfTwin>()
        .register::<RfPair>()
}

pub async fn sqlite_repo() -> Repo {
    let repo = builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

const ALICE: i64 = 1;
const BOB: i64 = 2;

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A customer of `owner`, made by the server.
async fn customer(repo: &Repo, owner: i64, name: &str) -> RfCustomer {
    repo.create_with::<RfCustomer>(
        Changeset::new()
            .put(RfCustomer::NAME, name)
            .put(RfCustomer::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn note(repo: &Repo, title: &str) -> RfNote {
    repo.create_with::<RfNote>(Changeset::new().put(RfNote::TITLE, title))
        .await
        .unwrap()
}

async fn order(repo: &Repo, owner: i64, label: &str) -> RfOrder {
    repo.create_with::<RfOrder>(
        Changeset::new()
            .put(RfOrder::LABEL, label)
            .put(RfOrder::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

/// The error is a 422 keyed by `field` with the one message of a key that is not a choice.
fn not_a_choice<T: std::fmt::Debug>(got: Result<T>, field: &str) -> Error {
    match got {
        Err(Error::Validation(errors)) => {
            assert_eq!(
                errors.get(field),
                Some(&["is not a valid choice".to_string()][..]),
                "{errors:?}"
            );
            Error::Validation(errors)
        }
        other => panic!("expected a validation error on `{field}`, got {other:?}"),
    }
}

async fn stored(repo: &Repo, id: Uuid) -> RfOrder {
    repo.fetch_or_404::<RfOrder>(id).await.unwrap()
}

// --- create ------------------------------------------------------------------------------------

/// The foreign key of another tenant's row is a field error on create. A missing row, a
/// soft-deleted one and a hidden one give the same error (the message never says which).
pub async fn case_create_refuses_a_key_the_actor_cannot_read(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let mine = customer(repo, ALICE, "mine").await;
    let gone = customer(repo, ALICE, "gone").await;
    assert!(
        repo.as_actor(Actor::user(ALICE))
            .destroy::<RfCustomer>(gone.id)
            .await
            .unwrap()
    );
    let alice = repo.as_actor(Actor::user(ALICE));
    let make = |customer: String| {
        let alice = &alice;
        async move {
            alice
                .create::<RfOrder>(&params(&[("label", "o"), ("customer_id", &customer)]))
                .await
        }
    };
    let hidden = not_a_choice(make(theirs.id.to_string()).await, "customer_id");
    let missing = not_a_choice(make(Uuid::new_v4().to_string()).await, "customer_id");
    let deleted = not_a_choice(make(gone.id.to_string()).await, "customer_id");
    // One answer for every cause.
    let text = |e: &Error| format!("{e:?}");
    assert_eq!(text(&hidden), text(&missing));
    assert_eq!(text(&hidden), text(&deleted));
    // A malformed key is the cast's own error (it says nothing about any row).
    let Err(Error::Validation(garbage)) = make("not-a-key".to_string()).await else {
        panic!("a malformed key is a validation error");
    };
    assert_eq!(
        garbage.get("customer_id"),
        Some(&["is not a valid uuid".to_string()][..])
    );
    // Nothing was written.
    assert_eq!(repo.count::<RfOrder>().await.unwrap(), 0);
    // A row the actor can read is accepted.
    let ok = make(mine.id.to_string()).await.unwrap();
    assert_eq!(ok.customer_id, Some(mine.id));
}

/// A blank key is no key: a nullable column takes it without a check.
pub async fn case_a_blank_key_is_no_key(repo: &Repo) {
    let alice = repo.as_actor(Actor::user(ALICE));
    let o = alice
        .create::<RfOrder>(&params(&[("label", "o"), ("customer_id", "")]))
        .await
        .unwrap();
    assert_eq!(o.customer_id, None);
    let none = alice
        .create::<RfOrder>(&params(&[("label", "p")]))
        .await
        .unwrap();
    assert_eq!(none.customer_id, None);
}

/// `create_with` judges a `cast` value but not a `put`: the server's own value is trusted code.
pub async fn case_cast_is_checked_and_put_is_trusted(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let cast = params(&[("customer_id", &theirs.id.to_string())]);
    let forged = alice
        .create_with::<RfOrder>(
            Changeset::new()
                .put(RfOrder::LABEL, "o")
                .cast(&cast, (RfOrder::CUSTOMER_ID,)),
        )
        .await;
    not_a_choice(forged, "customer_id");
    // A server `put` of the same key is accepted: the code that wrote it chose it.
    let put = alice
        .create_with::<RfOrder>(
            Changeset::new()
                .put(RfOrder::LABEL, "o")
                .put(RfOrder::CUSTOMER_ID, theirs.id),
        )
        .await
        .unwrap();
    assert_eq!(put.customer_id, Some(theirs.id));
    // A `put` over a cast value makes it server-set too (the last writer wins).
    let overwritten = alice
        .create_with::<RfOrder>(
            Changeset::new()
                .put(RfOrder::LABEL, "o")
                .cast(&cast, (RfOrder::CUSTOMER_ID,))
                .put(RfOrder::CUSTOMER_ID, theirs.id),
        )
        .await
        .unwrap();
    assert_eq!(overwritten.customer_id, Some(theirs.id));
}

/// `System` and the trusted `Repo` write any key.
pub async fn case_system_and_the_trusted_repo_are_unchecked(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let key = theirs.id.to_string();
    let sys = repo
        .as_actor(Actor::System)
        .create::<RfOrder>(&params(&[
            ("label", "s"),
            ("customer_id", &key),
            ("owner_id", "1"),
        ]))
        .await;
    // `System` has no owner to stamp, so the create itself may refuse; the point is the key.
    if let Err(e) = &sys {
        assert!(
            !matches!(e, Error::Validation(v) if v.get("customer_id").is_some()),
            "{e:?}"
        );
    }
    let o = repo
        .create_with::<RfOrder>(
            Changeset::new()
                .put(RfOrder::LABEL, "t")
                .put(RfOrder::OWNER_ID, ALICE)
                .cast(&params(&[("customer_id", &key)]), (RfOrder::CUSTOMER_ID,)),
        )
        .await
        .unwrap();
    assert_eq!(o.customer_id, Some(theirs.id));
}

/// `#[rush(references_unchecked)]` turns the check off for one column.
pub async fn case_references_unchecked_opts_out(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let o = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("shared_id", &theirs.id.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(o.shared_id, Some(theirs.id));
}

// --- update ------------------------------------------------------------------------------------

/// An update that sets the key is judged; an update that leaves it alone is not (a stored key
/// that is now unreadable stays, and the other fields still save).
pub async fn case_update_judges_only_the_key_it_writes(repo: &Repo) {
    let mine = customer(repo, ALICE, "mine").await;
    let theirs = customer(repo, BOB, "theirs").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let o = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("customer_id", &mine.id.to_string()),
        ]))
        .await
        .unwrap();
    let forged = alice
        .update::<RfOrder>(o.id, &params(&[("customer_id", &theirs.id.to_string())]))
        .await;
    not_a_choice(forged, "customer_id");
    assert_eq!(
        stored(repo, o.id).await.customer_id,
        Some(mine.id),
        "unchanged"
    );
    // `update_with` with a cast value too.
    let forged = alice
        .update_with::<RfOrder>(
            o.id,
            Changeset::new().cast(
                &params(&[("customer_id", &theirs.id.to_string())]),
                (RfOrder::CUSTOMER_ID,),
            ),
        )
        .await;
    not_a_choice(forged, "customer_id");
    // Another field alone is fine, even when the stored key is now out of reach.
    repo.update_with::<RfOrder>(o.id, Changeset::new().put(RfOrder::CUSTOMER_ID, theirs.id))
        .await
        .unwrap();
    let relabel = alice
        .update::<RfOrder>(o.id, &params(&[("label", "renamed")]))
        .await
        .unwrap();
    assert_eq!(relabel.label, "renamed");
    assert_eq!(relabel.customer_id, Some(theirs.id));
    // A form posts every field again. A key that is as the row has it makes no new reference:
    // it is not judged, whatever its spelling.
    let again = alice
        .update::<RfOrder>(
            o.id,
            &params(&[
                ("label", "again"),
                ("customer_id", &theirs.id.to_string().to_uppercase()),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(
        (again.label.as_str(), again.customer_id),
        ("again", Some(theirs.id))
    );
    // Writing a readable key works; so does clearing it.
    let own = customer(repo, ALICE, "own").await;
    let moved = alice
        .update::<RfOrder>(o.id, &params(&[("customer_id", &own.id.to_string())]))
        .await
        .unwrap();
    assert_eq!(moved.customer_id, Some(own.id));
    let cleared = alice
        .update::<RfOrder>(o.id, &params(&[("customer_id", "")]))
        .await
        .unwrap();
    assert_eq!(cleared.customer_id, None);
}

// --- the kinds of target -----------------------------------------------------------------------

/// A target that is not actor-aware is trusted: the row has to exist and not be soft-deleted.
pub async fn case_a_trusted_target_needs_the_row_to_exist(repo: &Repo) {
    let alice = repo.as_actor(Actor::user(ALICE));
    let n = note(repo, "n").await;
    let ok = alice
        .create::<RfOrder>(&params(&[("label", "o"), ("note_id", &n.id.to_string())]))
        .await
        .unwrap();
    assert_eq!(ok.note_id, Some(n.id));
    let dangling = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("note_id", &Uuid::new_v4().to_string()),
        ]))
        .await;
    not_a_choice(dangling, "note_id");
    let gone = note(repo, "gone").await;
    repo.destroy::<RfNote>(gone.id).await.unwrap();
    let trashed = alice
        .update::<RfOrder>(ok.id, &params(&[("note_id", &gone.id.to_string())]))
        .await;
    not_a_choice(trashed, "note_id");
    // The key that the row already has is no new reference, even when its row is gone now.
    repo.destroy::<RfNote>(n.id).await.unwrap();
    alice
        .update::<RfOrder>(
            ok.id,
            &params(&[("label", "same"), ("note_id", &n.id.to_string())]),
        )
        .await
        .unwrap();
}

/// A declared `#[policy(read)]` is the scope: published cards and the actor's own drafts.
pub async fn case_a_read_policy_is_the_scope(repo: &Repo) {
    let public = repo
        .create_with::<RfCard>(
            Changeset::new()
                .put(RfCard::TITLE, "public")
                .put(RfCard::PUBLISHED, true)
                .put(RfCard::OWNER_ID, BOB),
        )
        .await
        .unwrap();
    let draft = repo
        .create_with::<RfCard>(
            Changeset::new()
                .put(RfCard::TITLE, "draft")
                .put(RfCard::OWNER_ID, BOB),
        )
        .await
        .unwrap();
    let alice = repo.as_actor(Actor::user(ALICE));
    let ok = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("card_id", &public.id.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(ok.card_id, Some(public.id));
    let forged = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("card_id", &draft.id.to_string()),
        ]))
        .await;
    not_a_choice(forged, "card_id");
    let bob = repo.as_actor(Actor::user(BOB));
    let own = bob
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("card_id", &draft.id.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(own.card_id, Some(draft.id));
}

/// A parent-scoped target is readable only under a parent that the actor can read.
pub async fn case_a_parent_scoped_target_needs_a_readable_parent(repo: &Repo) {
    let bin = repo
        .create_with::<RfBin>(
            Changeset::new()
                .put(RfBin::NAME, "b")
                .put(RfBin::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    let slot = repo
        .create_with::<RfSlot>(
            Changeset::new()
                .put(RfSlot::NAME, "s")
                .put(RfSlot::BIN_ID, bin.id),
        )
        .await
        .unwrap();
    let key = slot.id.to_string();
    let ok = repo
        .as_actor(Actor::user(ALICE))
        .create::<RfOrder>(&params(&[("label", "o"), ("slot_id", &key)]))
        .await
        .unwrap();
    assert_eq!(ok.slot_id, Some(slot.id));
    let forged = repo
        .as_actor(Actor::user(BOB))
        .create::<RfOrder>(&params(&[("label", "o"), ("slot_id", &key)]))
        .await;
    not_a_choice(forged, "slot_id");
}

/// An `i64` key is checked like a uuid.
pub async fn case_an_integer_key_is_checked(repo: &Repo) {
    let c = repo
        .create_with::<RfCounter>(Changeset::new().put(RfCounter::NAME, "c"))
        .await
        .unwrap();
    let alice = repo.as_actor(Actor::user(ALICE));
    let ok = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("counter_id", &c.id.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(ok.counter_id, Some(c.id));
    let missing = alice
        .create::<RfOrder>(&params(&[("label", "o"), ("counter_id", "999999")]))
        .await;
    not_a_choice(missing, "counter_id");
    // Not a number: the cast's own error.
    let Err(Error::Validation(text)) = alice
        .create::<RfOrder>(&params(&[("label", "o"), ("counter_id", "x")]))
        .await
    else {
        panic!("a malformed key is a validation error");
    };
    assert_eq!(
        text.get("counter_id"),
        Some(&["is not a valid integer".to_string()][..])
    );
}

/// Two bad keys are two errors in one answer.
pub async fn case_every_bad_key_is_reported_at_once(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let err = alice
        .create::<RfOrder>(&params(&[
            ("label", "o"),
            ("customer_id", &theirs.id.to_string()),
            ("note_id", &Uuid::new_v4().to_string()),
        ]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected a validation error");
    };
    assert!(
        errors.get("customer_id").is_some() && errors.get("note_id").is_some(),
        "{errors:?}"
    );
}

// --- bulk --------------------------------------------------------------------------------------

/// A scoped bulk write cannot judge a key from the client. It refuses; a `put` is fine.
pub async fn case_a_scoped_update_all_refuses_a_cast_key(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    order(repo, ALICE, "o").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let cast = alice
        .query::<RfOrder>()
        .unwrap()
        .update_all(Changeset::new().cast(
            &params(&[("customer_id", &theirs.id.to_string())]),
            (RfOrder::CUSTOMER_ID,),
        ))
        .await
        .unwrap_err();
    assert_eq!(cast.status_code(), 500, "{cast}");
    assert!(cast.to_string().contains("customer_id"), "{cast}");
    let put = alice
        .query::<RfOrder>()
        .unwrap()
        .update_all(Changeset::new().put(RfOrder::CUSTOMER_ID, theirs.id))
        .await
        .unwrap();
    assert_eq!(put, 1);
}

// --- actions -----------------------------------------------------------------------------------

/// A column argument that is a key is judged before the body runs, in the same transaction as
/// the write.
pub async fn case_an_action_argument_is_checked(repo: &Repo) {
    let mine = customer(repo, ALICE, "mine").await;
    let theirs = customer(repo, BOB, "theirs").await;
    let o = order(repo, ALICE, "o").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let forged = alice
        .run_with_args(
            RfOrder::ACTION_ASSIGN,
            o.id,
            &params(&[("customer_id", &theirs.id.to_string())]),
        )
        .await;
    not_a_choice(forged, "customer_id");
    assert_eq!(stored(repo, o.id).await.status, "");
    let done = alice
        .run_with_args(
            RfOrder::ACTION_ASSIGN,
            o.id,
            &params(&[("customer_id", &mine.id.to_string())]),
        )
        .await
        .unwrap();
    assert_eq!(
        (done.status.as_str(), done.customer_id),
        ("assigned", Some(mine.id))
    );
}

/// `#[rush(references = T)]` on an input field is judged the same way, also an optional one.
pub async fn case_an_input_reference_is_checked(repo: &Repo) {
    let mine = customer(repo, ALICE, "mine").await;
    let theirs = customer(repo, BOB, "theirs").await;
    let o = order(repo, ALICE, "o").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let forged = alice
        .run_with(
            RfOrder::ACTION_SHIP,
            o.id,
            &Ship {
                buyer: theirs.id,
                second: None,
            },
        )
        .await;
    not_a_choice(forged, "buyer");
    let second = alice
        .run_with(
            RfOrder::ACTION_SHIP,
            o.id,
            &Ship {
                buyer: mine.id,
                second: Some(theirs.id),
            },
        )
        .await;
    not_a_choice(second, "second");
    let missing = alice
        .run_with(
            RfOrder::ACTION_SHIP,
            o.id,
            &Ship {
                buyer: Uuid::new_v4(),
                second: None,
            },
        )
        .await;
    not_a_choice(missing, "buyer");
    assert_eq!(stored(repo, o.id).await.status, "");
    let ok = alice
        .run_with(
            RfOrder::ACTION_SHIP,
            o.id,
            &Ship {
                buyer: mine.id,
                second: Some(mine.id),
            },
        )
        .await
        .unwrap();
    assert_eq!(ok.status, "shipped");
    // The trusted repo and `System` skip the check.
    repo.run_with(
        RfOrder::ACTION_SHIP,
        o.id,
        &Ship {
            buyer: theirs.id,
            second: None,
        },
    )
    .await
    .unwrap();
}

/// The server's `put` inside an action body is trusted, as everywhere.
pub async fn case_an_action_put_is_trusted(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let o = order(repo, ALICE, "o").await;
    let done = repo
        .as_actor(Actor::user(ALICE))
        .run_with(RfOrder::ACTION_REBUY, o.id, &Rebuy { target: theirs.id })
        .await
        .unwrap();
    assert_eq!(done.customer_id, Some(theirs.id));
}

/// A collection action creates through the create path: its key arguments and its input are
/// judged.
pub async fn case_a_collection_action_is_checked(repo: &Repo) {
    let mine = customer(repo, ALICE, "mine").await;
    let theirs = customer(repo, BOB, "theirs").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let forged = alice
        .run_collection_with_args(
            RfOrder::ACTION_DRAFT,
            &params(&[("label", "d"), ("customer_id", &theirs.id.to_string())]),
        )
        .await;
    not_a_choice(forged, "customer_id");
    assert_eq!(repo.count::<RfOrder>().await.unwrap(), 0);
    let ok = alice
        .run_collection_with_args(
            RfOrder::ACTION_DRAFT,
            &params(&[("label", "d"), ("customer_id", &mine.id.to_string())]),
        )
        .await
        .unwrap();
    assert_eq!(ok.customer_id, Some(mine.id));
    let quick = alice
        .run_collection_with(
            RfOrder::ACTION_QUICK,
            &Ship {
                buyer: theirs.id,
                second: None,
            },
        )
        .await;
    not_a_choice(quick, "buyer");
    assert_eq!(repo.count::<RfOrder>().await.unwrap(), 1);
}

/// `run_many` judges the keys once for the whole call, and one bad key undoes all.
pub async fn case_run_many_checks_once_and_all_or_nothing(repo: &Repo) {
    let mine = customer(repo, ALICE, "mine").await;
    let theirs = customer(repo, BOB, "theirs").await;
    let a = order(repo, ALICE, "a").await;
    let b = order(repo, ALICE, "b").await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let forged = alice
        .run_many_with_args(
            RfOrder::ACTION_ASSIGN,
            &[a.id, b.id],
            &params(&[("customer_id", &theirs.id.to_string())]),
        )
        .await;
    not_a_choice(forged, "customer_id");
    assert_eq!(stored(repo, a.id).await.status, "");
    assert_eq!(stored(repo, b.id).await.status, "");
    let ok = alice
        .run_many_with_args(
            RfOrder::ACTION_ASSIGN,
            &[a.id, b.id],
            &params(&[("customer_id", &mine.id.to_string())]),
        )
        .await
        .unwrap();
    assert_eq!(ok.len(), 2);
    let forged = alice
        .run_many_with(
            RfOrder::ACTION_SHIP_ALL,
            &[a.id, b.id],
            &Ship {
                buyer: theirs.id,
                second: None,
            },
        )
        .await;
    not_a_choice(forged, "buyer");
}

// --- trusted writes for an actor ---------------------------------------------------------------

/// A resource that is not actor-aware is written trusted, but `trusted_as` checks the keys of
/// its caller on every write path: create, update, a member action, its bulk form and a
/// collection action. A key the row already holds is not judged. `System` checks nothing.
pub async fn case_trusted_as_checks_the_keys_of_its_caller(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let mine = customer(repo, ALICE, "mine").await;
    let (t, m) = (theirs.id.to_string(), mine.id.to_string());
    let alice = repo.trusted_as(Actor::user(ALICE));
    let forged = alice
        .create::<RfTicket>(&params(&[("label", "t"), ("customer_id", &t)]))
        .await;
    not_a_choice(forged, "customer_id");
    let forged = alice
        .create_with::<RfTicket>(
            Changeset::new()
                .put(RfTicket::LABEL, "t")
                .cast(&params(&[("customer_id", &t)]), (RfTicket::CUSTOMER_ID,)),
        )
        .await;
    not_a_choice(forged, "customer_id");
    assert_eq!(repo.count::<RfTicket>().await.unwrap(), 0);
    let ticket = alice
        .create::<RfTicket>(&params(&[("label", "t"), ("customer_id", &m)]))
        .await
        .unwrap();

    not_a_choice(
        alice
            .update::<RfTicket>(ticket.id, &params(&[("customer_id", &t)]))
            .await,
        "customer_id",
    );
    not_a_choice(
        alice
            .update_with::<RfTicket>(
                ticket.id,
                Changeset::new().cast(&params(&[("customer_id", &t)]), (RfTicket::CUSTOMER_ID,)),
            )
            .await,
        "customer_id",
    );
    let args = params(&[("customer_id", &t)]);
    not_a_choice(
        alice
            .run_with_args(RfTicket::ACTION_ROUTE, ticket.id, &args)
            .await,
        "customer_id",
    );
    not_a_choice(
        alice
            .run_many_with_args(RfTicket::ACTION_ROUTE, &[ticket.id], &args)
            .await,
        "customer_id",
    );
    not_a_choice(
        alice
            .run_collection_with_args(
                RfTicket::ACTION_OPEN,
                &params(&[("label", "n"), ("customer_id", &t)]),
            )
            .await,
        "customer_id",
    );
    assert_eq!(repo.count::<RfTicket>().await.unwrap(), 1);
    let kept = repo.fetch_or_404::<RfTicket>(ticket.id).await.unwrap();
    assert_eq!(kept.customer_id, Some(mine.id));
    assert_eq!(kept.status, "");

    // Bob loses nothing he could read: a key the row already holds is not judged.
    let bob = repo.trusted_as(Actor::user(BOB));
    let same = bob
        .update::<RfTicket>(ticket.id, &params(&[("label", "u"), ("customer_id", &m)]))
        .await
        .unwrap();
    assert_eq!(same.label, "u");
    // A readable key passes on every path.
    alice
        .run_with_args(
            RfTicket::ACTION_ROUTE,
            ticket.id,
            &params(&[("customer_id", &m)]),
        )
        .await
        .unwrap();
    // `System` is trusted code.
    repo.trusted_as(Actor::System)
        .update::<RfTicket>(ticket.id, &args)
        .await
        .unwrap();
}

/// A child that is not actor-aware is written trusted under its parent, and the keys of the
/// caller are still checked: update, a member action, its bulk form and a collection action.
pub async fn case_a_trusted_child_checks_the_keys_of_its_caller(repo: &Repo) {
    let theirs = customer(repo, BOB, "theirs").await;
    let mine = customer(repo, ALICE, "mine").await;
    let (t, m) = (theirs.id.to_string(), mine.id.to_string());
    let bin = repo
        .create_with::<RfBin>(
            Changeset::new()
                .put(RfBin::NAME, "b")
                .put(RfBin::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    let alice = repo.as_actor(Actor::user(ALICE));
    let under = alice.under::<RfBin>(bin.id).await.unwrap();
    not_a_choice(
        under
            .create::<RfLine>(&params(&[("name", "l"), ("customer_id", &t)]))
            .await,
        "customer_id",
    );
    let line = under
        .create::<RfLine>(&params(&[("name", "l"), ("customer_id", &m)]))
        .await
        .unwrap();
    not_a_choice(
        under
            .update::<RfLine>(line.id, &params(&[("customer_id", &t)]))
            .await,
        "customer_id",
    );
    let args = params(&[("customer_id", &t)]);
    not_a_choice(
        under
            .run_with_args(RfLine::ACTION_ASSIGN, line.id, &args)
            .await,
        "customer_id",
    );
    not_a_choice(
        under
            .run_many_with_args(RfLine::ACTION_ASSIGN, &[line.id], &args)
            .await,
        "customer_id",
    );
    not_a_choice(
        under
            .run_collection_with_args(
                RfLine::ACTION_ADD,
                &params(&[("name", "n"), ("customer_id", &t)]),
            )
            .await,
        "customer_id",
    );
    assert_eq!(repo.count::<RfLine>().await.unwrap(), 1);
    let kept = repo.fetch_or_404::<RfLine>(line.id).await.unwrap();
    assert_eq!(kept.customer_id, Some(mine.id));
    assert_eq!(kept.status, "");

    // A form that posts the stored key again passes, even when the key names a row that the
    // caller can no longer read.
    repo.query::<RfLine>()
        .filter(RfLine::ID.eq(line.id))
        .update_all(Changeset::new().put(RfLine::CUSTOMER_ID, Some(theirs.id)))
        .await
        .unwrap();
    let same = under
        .update::<RfLine>(line.id, &params(&[("name", "u"), ("customer_id", &t)]))
        .await
        .unwrap();
    assert_eq!(same.name, "u");
}

/// Two keys of one value to two models of one name are two lookups: a readable row of the first
/// model does not vouch for a hidden row of the second.
pub async fn case_two_targets_of_one_name_are_two_checks(repo: &Repo) {
    let a = repo
        .create_with::<twin_a::RfTwin>(
            Changeset::new()
                .put(twin_a::RfTwin::NAME, "a")
                .put(twin_a::RfTwin::OWNER_ID, ALICE),
        )
        .await
        .unwrap();
    let b = repo
        .create_with::<twin_b::RfTwin>(
            Changeset::new()
                .put(twin_b::RfTwin::NAME, "b")
                .put(twin_b::RfTwin::OWNER_ID, BOB),
        )
        .await
        .unwrap();
    // Only this case writes the twins, so both tables give their first key.
    assert_eq!(a.id, b.id, "the case needs one key value in both tables");
    let key = a.id.to_string();
    let forged = repo
        .as_actor(Actor::user(ALICE))
        .create::<RfPair>(&params(&[("a_id", &key), ("b_id", &key)]))
        .await;
    not_a_choice(forged, "b_id");
}

pub async fn exercise(repo: &Repo) {
    macro_rules! each {
        ($($case:ident),* $(,)?) => {$(
            clear(repo).await;
            $case(repo).await;
        )*};
    }
    each!(
        case_create_refuses_a_key_the_actor_cannot_read,
        case_a_blank_key_is_no_key,
        case_cast_is_checked_and_put_is_trusted,
        case_system_and_the_trusted_repo_are_unchecked,
        case_references_unchecked_opts_out,
        case_update_judges_only_the_key_it_writes,
        case_a_trusted_target_needs_the_row_to_exist,
        case_a_read_policy_is_the_scope,
        case_a_parent_scoped_target_needs_a_readable_parent,
        case_an_integer_key_is_checked,
        case_every_bad_key_is_reported_at_once,
        case_a_scoped_update_all_refuses_a_cast_key,
        case_an_action_argument_is_checked,
        case_an_input_reference_is_checked,
        case_an_action_put_is_trusted,
        case_a_collection_action_is_checked,
        case_run_many_checks_once_and_all_or_nothing,
        case_trusted_as_checks_the_keys_of_its_caller,
        case_a_trusted_child_checks_the_keys_of_its_caller,
        case_two_targets_of_one_name_are_two_checks,
    );
}

/// Empty the tables between the cases of one database.
async fn clear(repo: &Repo) {
    repo.query::<RfOrder>()
        .with_trashed()
        .purge_all()
        .await
        .unwrap();
    repo.query::<RfPair>().purge_all().await.unwrap();
    repo.query::<twin_a::RfTwin>().purge_all().await.unwrap();
    repo.query::<twin_b::RfTwin>().purge_all().await.unwrap();
    repo.query::<RfTicket>().purge_all().await.unwrap();
    repo.query::<RfLine>().purge_all().await.unwrap();
    repo.query::<RfSlot>().purge_all().await.unwrap();
    repo.query::<RfBin>().purge_all().await.unwrap();
    repo.query::<RfCard>().purge_all().await.unwrap();
    repo.query::<RfNote>()
        .with_trashed()
        .purge_all()
        .await
        .unwrap();
    repo.query::<RfCounter>().purge_all().await.unwrap();
    repo.query::<RfCustomer>()
        .with_trashed()
        .purge_all()
        .await
        .unwrap();
}
