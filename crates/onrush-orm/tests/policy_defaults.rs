//! Declaring a `#[policy]` for a write of a child must not close its reads (R4-9), and
//! `Access::owner` / `Actor::is` decide "the actor owns this row" (R4-18).
//!
//! A parent-scoped child with no owner column is as open to read as its readable parent while it
//! declares no policy. Before the fix, a `#[policy(create)]` alone made every read fail closed
//! (a 403 "not permitted" on checkout). The writes with no rule of their own stay refused: a
//! silent opening of a write is not a default.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty};

const ALICE: i64 = 1;
const BOB: i64 = 2;

/// An owner-scoped parent.
#[derive(Clone, toasty::Model, Resource)]
#[table = "pd_boards"]
pub struct PdBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub lines: onrush_orm::HasMany<PdLine>,
    #[has_many]
    pub pays: onrush_orm::HasMany<PdPay>,
    #[has_many]
    pub tickets: onrush_orm::HasMany<PdTicket>,
}

/// A child with a create policy only. Its read, update and destroy keep the parent default.
#[derive(Clone, toasty::Model, Resource)]
#[table = "pd_lines"]
pub struct PdLine {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub text: String,
    #[rush(parent)]
    #[index]
    pub pd_board_id: Uuid,
    #[belongs_to(key = pd_board_id, references = id)]
    pub pd_board: onrush_orm::BelongsTo<PdBoard>,
}

#[actions]
impl PdLine {
    /// Only alice adds lines.
    #[policy(create)]
    fn may_create(actor: &Actor, _line: &PdLine) -> Access {
        Access::allow_if(actor.is(ALICE))
    }

    /// Shout the line (an action: it takes the `update` default).
    #[action]
    fn shout(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(PdLine::TEXT, "LOUD"))
    }
}

/// A child with a read policy only: the writes keep the parent default.
#[derive(Clone, toasty::Model, Resource)]
#[table = "pd_pays"]
pub struct PdPay {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub memo: String,
    #[rush(parent)]
    #[index]
    pub pd_board_id: Uuid,
    #[belongs_to(key = pd_board_id, references = id)]
    pub pd_board: onrush_orm::BelongsTo<PdBoard>,
}

#[actions]
impl PdPay {
    #[policy(read)]
    fn readable(_actor: &Actor) -> Filter<PdPay> {
        Filter::always()
    }
}

/// A child with a plain `cashier_id` column (not the owner column) and an update rule that asks
/// who the cashier is: `Access::owner`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "pd_tickets"]
pub struct PdTicket {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub memo: String,
    pub cashier_id: i64,
    #[rush(parent)]
    #[index]
    pub pd_board_id: Uuid,
    #[belongs_to(key = pd_board_id, references = id)]
    pub pd_board: onrush_orm::BelongsTo<PdBoard>,
}

#[actions]
impl PdTicket {
    #[policy(update)]
    fn only_the_cashier(actor: &Actor, ticket: &PdTicket) -> Access {
        Access::owner(actor, ticket.cashier_id)
    }
}

/// A trusted parent: no owner column and no policy. Nothing in the data layer gates its reads.
#[derive(Clone, toasty::Model, Resource)]
#[table = "pd_shelves"]
pub struct PdShelf {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
    #[has_many]
    pub tags: onrush_orm::HasMany<PdTag>,
}

/// A child of the trusted parent with a create policy only. No read rule exists anywhere up its
/// chain, so its reads stay closed: the declared policy makes it actor-aware, and the edges then
/// serve it with no edge `Policy`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "pd_tags"]
pub struct PdTag {
    #[key]
    #[auto]
    pub id: Uuid,
    pub label: String,
    #[rush(parent)]
    #[index]
    pub pd_shelf_id: Uuid,
    #[belongs_to(key = pd_shelf_id, references = id)]
    pub pd_shelf: onrush_orm::BelongsTo<PdShelf>,
}

#[actions]
impl PdTag {
    #[policy(create)]
    fn may_create(_actor: &Actor, _tag: &PdTag) -> Access {
        Access::allow()
    }
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<PdBoard>()
        .register::<PdLine>()
        .register::<PdPay>()
        .register::<PdTicket>()
        .register::<PdShelf>()
        .register::<PdTag>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn board(repo: &Repo) -> PdBoard {
    repo.as_actor(Actor::user(ALICE))
        .create::<PdBoard>(&params(&[("name", "b")]))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_create_policy_does_not_close_the_reads() {
    let repo = repo().await;
    let b = board(&repo).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    let under = alice.under::<PdBoard>(b.id).await.unwrap();

    // The create policy decides, and alice may create.
    let line = under
        .create::<PdLine>(&params(&[("text", "a")]))
        .await
        .unwrap();
    // Every read keeps the default of a child with no policy: open under the readable parent.
    assert_eq!(under.list::<PdLine>().await.unwrap().len(), 1);
    assert_eq!(under.count::<PdLine>().await.unwrap(), 1);
    assert!(under.fetch::<PdLine>(line.id).await.unwrap().is_some());
    assert_eq!(
        under.query::<PdLine>().unwrap().all().await.unwrap().len(),
        1
    );
    // A write with no rule of its own stays refused (403), never silently opened.
    let err = under
        .update::<PdLine>(line.id, &params(&[("text", "b")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "{err}");
    assert_eq!(
        under
            .run(PdLine::ACTION_SHOUT, line.id)
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert!(!under.may(onrush_orm::Action::Update, &line).await.unwrap());

    // The create policy refuses bob under his own board.
    let bobs = repo
        .as_actor(Actor::user(BOB))
        .create::<PdBoard>(&params(&[("name", "bob")]))
        .await
        .unwrap();
    let bob_under = repo
        .as_actor(Actor::user(BOB))
        .under::<PdBoard>(bobs.id)
        .await
        .unwrap();
    let err = bob_under
        .create::<PdLine>(&params(&[("text", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "{err}");
    // Bob still cannot reach alice's board at all.
    assert_eq!(
        repo.as_actor(Actor::user(BOB))
            .under::<PdBoard>(b.id)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
}

#[tokio::test]
async fn a_read_policy_alone_leaves_the_writes_closed() {
    let repo = repo().await;
    let b = board(&repo).await;
    let under = repo
        .as_actor(Actor::user(ALICE))
        .under::<PdBoard>(b.id)
        .await
        .unwrap();
    // The read policy is `always`: the list is open. Nothing declares a create rule.
    assert_eq!(under.list::<PdPay>().await.unwrap().len(), 0);
    let err = under
        .create::<PdPay>(&params(&[("memo", "m")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "{err}");
}

#[tokio::test]
async fn access_owner_asks_who_the_actor_is() {
    let repo = repo().await;
    let b = board(&repo).await;
    let under = repo
        .as_actor(Actor::user(ALICE))
        .under::<PdBoard>(b.id)
        .await
        .unwrap();
    // `System` creates the tickets: the resource declares no create rule.
    let sys = repo
        .as_actor(Actor::System)
        .under::<PdBoard>(b.id)
        .await
        .unwrap();
    let ticket = sys
        .create_with::<PdTicket>(
            PdTicket::changeset(&params(&[("memo", "t")])).put(PdTicket::CASHIER_ID, ALICE),
        )
        .await
        .unwrap();
    // Alice is the cashier of the ticket, so she changes it.
    under
        .update::<PdTicket>(ticket.id, &params(&[("memo", "u")]))
        .await
        .unwrap();
    // A ticket of someone else is readable under her board but not hers to change: 403.
    let other = sys
        .create_with::<PdTicket>(
            PdTicket::changeset(&params(&[("memo", "o")])).put(PdTicket::CASHIER_ID, BOB),
        )
        .await
        .unwrap();
    let err = under
        .update::<PdTicket>(other.id, &params(&[("memo", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "{err}");
}

#[test]
fn actor_is_and_access_owner_are_exact() {
    let alice = Actor::user(ALICE);
    assert!(alice.is(ALICE));
    assert!(!alice.is(BOB));
    // An id of the other kind is nobody's.
    assert!(!alice.is(Uuid::nil()));
    assert!(!Actor::Anonymous.is(ALICE));
    assert!(!Actor::System.is(ALICE));
    assert!(Access::owner(&alice, ALICE).is_allowed());
    assert!(!Access::owner(&alice, BOB).is_allowed());
    assert!(!Access::owner(&Actor::Anonymous, ALICE).is_allowed());
    assert!(Access::allow_if(true).is_allowed());
    assert!(!Access::allow_if(false).is_allowed());
    assert!(Access::require(true, "never shown").is_allowed());
    let refused = Access::require(false, "Only a manager may void.");
    assert!(!refused.is_allowed());
    assert_eq!(refused, Access::deny_with("Only a manager may void."));
}

#[tokio::test]
async fn a_policy_under_a_trusted_parent_keeps_the_reads_closed() {
    let repo = repo().await;
    let shelf = repo
        .create::<PdShelf>(&params(&[("name", "s")]))
        .await
        .unwrap();
    repo.as_actor(Actor::System)
        .under::<PdShelf>(shelf.id)
        .await
        .unwrap()
        .create::<PdTag>(&params(&[("label", "secret")]))
        .await
        .unwrap();
    // No rule up the chain says who reads the tags: an anonymous caller (and any user) is
    // refused, never served every row.
    for actor in [Actor::Anonymous, Actor::user(BOB)] {
        let under = repo
            .as_actor(actor)
            .under::<PdShelf>(shelf.id)
            .await
            .unwrap();
        assert!(
            under.list::<PdTag>().await.is_err(),
            "{actor:?} read the tags"
        );
        assert!(
            under.count::<PdTag>().await.is_err(),
            "{actor:?} counted the tags"
        );
    }
    // The edges trust the data layer for this resource: it must be the one that refuses.
    assert!(<PdTag as Resource>::rush_data_layer_gates_reads());
}
