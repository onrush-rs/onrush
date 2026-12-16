//! Role rules in `#[policy]` (ADR 0009): `Actor::has_role`, the claims source and the loud
//! failure of an unresolved actor. Shared by the SQLite test (`roles.rs`) and the PostgreSQL
//! lane (`postgres.rs`), so both backends run the same assertions.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Actor, Changeset, Claims, Error, Filter, Repo, RepoBuilder, Resource, Result, actions,
    toasty,
};

/// A staff member. `role` holds role names that spaces separate.
#[derive(Clone, toasty::Model, Resource)]
pub struct RlStaff {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(readonly)]
    pub role: String,
}

/// An order. A cashier owns the orders it opens. A manager sees and changes every order.
#[derive(Clone, toasty::Model, Resource)]
pub struct RlOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub note: String,
    #[rush(readonly)]
    pub refunded: bool,
    #[rush(actor)]
    pub cashier_id: Uuid,
}

#[actions]
impl RlOrder {
    /// Refund an order.
    #[action(many)]
    fn refund(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RlOrder::REFUNDED, true))
    }

    /// Mark an order as seen. Takes the `update` rule.
    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RlOrder::NOTE, "touched"))
    }

    /// Open the register. Creates an order.
    #[action(args(RlOrder::NOTE))]
    fn open_register() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// A manager sees every order. A cashier sees its own.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<RlOrder> {
        if actor.has_role("manager") {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }

    /// Staff open orders.
    #[policy(create)]
    fn may_create(actor: &Actor, _order: &RlOrder) -> Access {
        Access::from(actor.has_any_role(&["cashier", "manager"]))
    }

    /// The cashier of an order, or a manager, changes it.
    #[policy(update)]
    fn may_update(actor: &Actor) -> Filter<RlOrder> {
        if actor.has_role("manager") {
            Filter::always()
        } else {
            Filter::owned_by(actor)
        }
    }

    /// Only a manager refunds, even an order that the cashier opened.
    #[policy(action = refund)]
    fn may_refund(actor: &Actor, _order: &RlOrder) -> Access {
        Access::from(actor.has_role("manager"))
    }

    /// Only a manager deletes.
    #[policy(destroy)]
    fn may_destroy(actor: &Actor, _order: &RlOrder) -> Access {
        Access::from(actor.has_role("manager"))
    }

    /// Only a manager opens the register.
    #[policy(action = open_register)]
    fn may_open(actor: &Actor) -> Access {
        Access::from(actor.has_role("manager"))
    }
}

/// A row of a membership table, for `claims_with`.
#[derive(Clone, toasty::Model, Resource)]
pub struct RlMember {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub user_id: Uuid,
    #[rush(required)]
    pub role: String,
}

pub const TABLES: [&str; 3] = ["rl_staffs", "rl_orders", "rl_members"];

/// The builder every case uses: the three models and the claims source of `RlStaff`.
pub fn builder() -> RepoBuilder {
    Repo::builder()
        .register::<RlStaff>()
        .register::<RlOrder>()
        .register::<RlMember>()
        .claims_from::<RlStaff>(|staff| Claims::roles(staff.role.split_whitespace()))
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn status<T: std::fmt::Debug>(what: &str, got: Result<T>, want: u16) -> Error {
    match got {
        Err(e) => {
            assert_eq!(e.status_code(), want, "{what}: {e}");
            e
        }
        Ok(v) => panic!("{what}: expected {want}, got Ok({v:?})"),
    }
}

/// A staff row with `role`, and its actor **resolved from the database**.
async fn staff(repo: &Repo, name: &str, role: &str) -> (RlStaff, Actor) {
    let row = repo
        .create_with::<RlStaff>(
            Changeset::new()
                .put(RlStaff::NAME, name.to_string())
                .put(RlStaff::ROLE, role.to_string()),
        )
        .await
        .unwrap();
    let actor = repo.resolve_actor(Actor::user(row.id)).await.unwrap();
    (row, actor)
}

async fn order(repo: &Repo, who: Actor, note: &str) -> RlOrder {
    repo.as_actor(who)
        .create::<RlOrder>(&params(&[("note", note)]))
        .await
        .unwrap()
}

/// The claims source reads the role column. Anonymous, `System`, a deleted user and a user of
/// the other id kind hold no role.
pub async fn case_resolve_reads_the_roles(repo: &Repo) {
    assert!(repo.has_claims_source());
    let (row, actor) = staff(repo, "Ann", "manager owner").await;
    assert!(actor.has_role("manager") && actor.has_role("owner"));
    assert!(!actor.has_role("cashier"));
    assert!(actor.has_any_role(&["cashier", "owner"]));
    assert_eq!(actor, Actor::user(row.id), "equality is identity only");
    assert!(!actor.claims_unresolved());
    // Resolving again changes nothing.
    assert_eq!(
        repo.resolve_actor(actor)
            .await
            .unwrap()
            .claims()
            .unwrap()
            .role_names()
            .count(),
        2
    );
    // No role at all: resolved, empty.
    let (_, nobody) = staff(repo, "Nobody", "").await;
    assert!(!nobody.claims_unresolved() && !nobody.has_role("manager"));
    // A deleted user has no row, so no role.
    assert!(repo.destroy::<RlStaff>(row.id).await.unwrap());
    let gone = repo.resolve_actor(Actor::user(row.id)).await.unwrap();
    assert!(!gone.claims_unresolved() && !gone.has_role("manager"));
    // The other id kind than the key: no role.
    let int = repo.resolve_actor(Actor::user(7_i64)).await.unwrap();
    assert!(!int.claims_unresolved() && !int.has_role("manager"));
    // `Anonymous` and `System` pass through.
    assert_eq!(
        repo.resolve_actor(Actor::Anonymous).await.unwrap(),
        Actor::Anonymous
    );
    assert!(!Actor::Anonymous.has_role("manager") && !Actor::System.has_role("manager"));
}

/// A role rule holds on every write verb. The status codes are the ones of every policy.
pub async fn case_role_gates_every_verb(repo: &Repo) {
    let (_, manager) = staff(repo, "Ann", "manager").await;
    let (_, bob) = staff(repo, "Bob", "cashier").await;
    let (_, cat) = staff(repo, "Cat", "cashier").await;
    let (_, nobody) = staff(repo, "Nobody", "").await;

    // create: a cashier and a manager may. A user with no role may not (403).
    let bobs = order(repo, bob, "bobs").await;
    status(
        "no role cannot create",
        repo.as_actor(nobody)
            .create::<RlOrder>(&params(&[("note", "x")]))
            .await,
        403,
    );

    // refund (action): the cashier who opened the order cannot, a manager can.
    status(
        "the owner is not a manager",
        repo.as_actor(bob)
            .run(RlOrder::ACTION_REFUND, bobs.id)
            .await,
        403,
    );
    // Another cashier cannot even see the order: 404, not 403.
    status(
        "a foreign order is hidden",
        repo.as_actor(cat)
            .run(RlOrder::ACTION_REFUND, bobs.id)
            .await,
        404,
    );
    let done = repo
        .as_actor(manager)
        .run(RlOrder::ACTION_REFUND, bobs.id)
        .await
        .unwrap();
    assert!(done.refunded);

    // update by an action without its own rule: the `update` rule (owner or manager).
    repo.as_actor(bob)
        .run(RlOrder::ACTION_TOUCH, bobs.id)
        .await
        .unwrap();
    repo.as_actor(manager)
        .run(RlOrder::ACTION_TOUCH, bobs.id)
        .await
        .unwrap();
    status(
        "another cashier cannot touch",
        repo.as_actor(cat).run(RlOrder::ACTION_TOUCH, bobs.id).await,
        404,
    );
    // update verb: the same rule.
    repo.as_actor(manager)
        .update::<RlOrder>(bobs.id, &params(&[("note", "by the manager")]))
        .await
        .unwrap();
    status(
        "foreign update",
        repo.as_actor(cat)
            .update::<RlOrder>(bobs.id, &params(&[("note", "no")]))
            .await,
        404,
    );

    // destroy: the owner may read the order but not delete it (403). A manager deletes.
    status(
        "owner destroy",
        repo.as_actor(bob).destroy::<RlOrder>(bobs.id).await,
        403,
    );
    assert!(repo.count::<RlOrder>().await.unwrap() >= 1);
    assert!(
        repo.as_actor(manager)
            .destroy::<RlOrder>(bobs.id)
            .await
            .unwrap()
    );

    // `may`: the UX check asks the same rule.
    let fresh = order(repo, bob, "fresh").await;
    let destroy = onrush_orm::Action::Destroy;
    let refund = onrush_orm::Action::Custom("refund");
    assert!(!repo.as_actor(bob).may(destroy, &fresh).await.unwrap());
    assert!(repo.as_actor(manager).may(destroy, &fresh).await.unwrap());
    assert!(!repo.as_actor(bob).may(refund, &fresh).await.unwrap());
    assert!(repo.as_actor(manager).may(refund, &fresh).await.unwrap());
}

/// A read policy over a role scopes list, count, fetch and query in SQL.
pub async fn case_role_scopes_reads(repo: &Repo) {
    let (_, manager) = staff(repo, "Ann", "manager").await;
    let (_, bob) = staff(repo, "Bob", "cashier").await;
    let (_, cat) = staff(repo, "Cat", "cashier").await;
    let before = repo.count::<RlOrder>().await.unwrap();
    let a = order(repo, bob, "a").await;
    let b = order(repo, cat, "b").await;
    let all = before + 2;

    assert_eq!(
        repo.as_actor(manager)
            .list::<RlOrder>()
            .await
            .unwrap()
            .len() as u64,
        all
    );
    assert_eq!(
        repo.as_actor(manager).count::<RlOrder>().await.unwrap(),
        all
    );
    assert_eq!(
        repo.as_actor(manager)
            .query::<RlOrder>()
            .unwrap()
            .count()
            .await
            .unwrap(),
        all
    );
    assert!(
        repo.as_actor(manager)
            .fetch::<RlOrder>(b.id)
            .await
            .unwrap()
            .is_some()
    );

    let mine = repo.as_actor(bob).list::<RlOrder>().await.unwrap();
    assert!(mine.iter().all(|o| o.cashier_id == a.cashier_id));
    assert_eq!(mine.len(), 1);
    assert_eq!(repo.as_actor(bob).count::<RlOrder>().await.unwrap(), 1);
    assert_eq!(
        repo.as_actor(bob)
            .query::<RlOrder>()
            .unwrap()
            .all()
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        repo.as_actor(bob)
            .fetch::<RlOrder>(b.id)
            .await
            .unwrap()
            .is_none()
    );
    // A bulk write carries the same rule as a WHERE: Bob's update reaches only his order.
    let touched = repo
        .as_actor(bob)
        .query::<RlOrder>()
        .unwrap()
        .update_all(Changeset::new().put(RlOrder::NOTE, "bulk"))
        .await
        .unwrap();
    assert_eq!(touched, 1);
    assert_eq!(
        repo.fetch::<RlOrder>(b.id).await.unwrap().unwrap().note,
        "b"
    );
    // Anonymous reads nothing.
    assert!(
        repo.as_actor(Actor::Anonymous)
            .list::<RlOrder>()
            .await
            .unwrap()
            .is_empty()
    );
}

/// `run_many` and collection actions apply the role rule, all or nothing.
pub async fn case_many_and_collection(repo: &Repo) {
    let (_, manager) = staff(repo, "Ann", "manager").await;
    let (_, bob) = staff(repo, "Bob", "cashier").await;
    let a = order(repo, bob, "a").await;
    let b = order(repo, bob, "b").await;
    let ids = [a.id, b.id];

    status(
        "cashier run_many",
        repo.as_actor(bob)
            .run_many(RlOrder::ACTION_REFUND, &ids)
            .await,
        403,
    );
    for id in ids {
        assert!(!repo.fetch::<RlOrder>(id).await.unwrap().unwrap().refunded);
    }
    assert!(
        !repo
            .as_actor(bob)
            .may_run_many(RlOrder::ACTION_REFUND, std::slice::from_ref(&a))
            .await
            .unwrap()
    );
    let done = repo
        .as_actor(manager)
        .run_many(RlOrder::ACTION_REFUND, &ids)
        .await
        .unwrap();
    assert!(done.iter().all(|o| o.refunded));

    // A collection action: the actor-only rule runs before the body.
    status(
        "cashier opens the register",
        repo.as_actor(bob)
            .run_collection_with_args(RlOrder::ACTION_OPEN_REGISTER, &params(&[("note", "r")]))
            .await,
        403,
    );
    assert!(
        !repo
            .as_actor(bob)
            .may_run_collection(RlOrder::ACTION_OPEN_REGISTER)
    );
    let opened = repo
        .as_actor(manager)
        .run_collection_with_args(RlOrder::ACTION_OPEN_REGISTER, &params(&[("note", "r")]))
        .await
        .unwrap();
    assert_eq!(opened.note, "r");
}

/// A role change in the database applies at the next resolve. An actor that was resolved earlier
/// keeps its snapshot: the window is one actor value wide.
pub async fn case_a_role_change_applies_at_the_next_resolve(repo: &Repo) {
    let (row, was_cashier) = staff(repo, "Dan", "cashier").await;
    let o = order(repo, was_cashier, "d").await;
    status(
        "cashier refund",
        repo.as_actor(was_cashier)
            .run(RlOrder::ACTION_REFUND, o.id)
            .await,
        403,
    );
    repo.update_with::<RlStaff>(row.id, Changeset::new().put(RlStaff::ROLE, "manager"))
        .await
        .unwrap();
    // The old value is a snapshot.
    status(
        "stale snapshot",
        repo.as_actor(was_cashier)
            .run(RlOrder::ACTION_REFUND, o.id)
            .await,
        403,
    );
    let now_manager = repo.resolve_actor(Actor::user(row.id)).await.unwrap();
    repo.as_actor(now_manager)
        .run(RlOrder::ACTION_REFUND, o.id)
        .await
        .unwrap();
    // And back: a demoted manager is refused at once.
    repo.update_with::<RlStaff>(row.id, Changeset::new().put(RlStaff::ROLE, "cashier"))
        .await
        .unwrap();
    let demoted = repo.resolve_actor(Actor::user(row.id)).await.unwrap();
    status(
        "demoted",
        repo.as_actor(demoted)
            .run(RlOrder::ACTION_REFUND, o.id)
            .await,
        403,
    );
}

/// An actor with unresolved claims cannot decide a role rule: a `500` that names the fix, on
/// every path. It never passes and never quietly denies.
pub async fn case_unresolved_actor_fails_loud(repo: &Repo) {
    let (row, resolved) = staff(repo, "Eve", "manager").await;
    let o = order(repo, resolved, "e").await;
    let bare = Actor::user(row.id);
    assert!(bare.claims_unresolved());
    let check = |what: &str, got: Result<()>| {
        let e = match got {
            Err(e) => e,
            Ok(()) => panic!("{what}: an unresolved actor decided a role rule"),
        };
        assert_eq!(e.status_code(), 500, "{what}: {e}");
        let text = e.to_string();
        assert!(
            text.contains("unresolved") && text.contains("resolve_actor"),
            "{what}: the message names the fix: {text}"
        );
    };
    let ar = repo.as_actor(bare);
    check(
        "run",
        ar.run(RlOrder::ACTION_REFUND, o.id).await.map(|_| ()),
    );
    check("list", ar.list::<RlOrder>().await.map(|_| ()));
    check("count", ar.count::<RlOrder>().await.map(|_| ()));
    check("fetch", ar.fetch::<RlOrder>(o.id).await.map(|_| ()));
    check("query", ar.query::<RlOrder>().map(|_| ()));
    check(
        "update",
        ar.update::<RlOrder>(o.id, &params(&[("note", "x")]))
            .await
            .map(|_| ()),
    );
    check("destroy", ar.destroy::<RlOrder>(o.id).await.map(|_| ()));
    check(
        "create",
        ar.create::<RlOrder>(&params(&[("note", "x")]))
            .await
            .map(|_| ()),
    );
    check(
        "run_many",
        ar.run_many(RlOrder::ACTION_REFUND, &[o.id])
            .await
            .map(|_| ()),
    );
    check(
        "collection",
        ar.run_collection_with_args(RlOrder::ACTION_OPEN_REGISTER, &params(&[("note", "r")]))
            .await
            .map(|_| ()),
    );
    // Nothing changed.
    assert!(!repo.fetch::<RlOrder>(o.id).await.unwrap().unwrap().refunded);
    // `System` needs no role. A hand-set snapshot works.
    repo.as_actor(Actor::System)
        .run(RlOrder::ACTION_REFUND, o.id)
        .await
        .unwrap();
    let by_hand = Actor::user(row.id).with_claims(Claims::roles(["manager"]));
    assert!(
        !repo
            .as_actor(by_hand)
            .list::<RlOrder>()
            .await
            .unwrap()
            .is_empty()
    );
}

/// `claims_with`: roles from a membership table, one repo of its own.
pub async fn case_claims_with(url: &str) {
    let repo = Repo::builder()
        .register::<RlStaff>()
        .register::<RlOrder>()
        .register::<RlMember>()
        .claims_with(|repo, id| async move {
            let Some(user) = id.as_uuid() else {
                return Ok(Claims::none());
            };
            let rows = repo
                .query::<RlMember>()
                .filter(RlMember::USER_ID.eq(user))
                .all()
                .await?;
            Ok(Claims::roles(rows.into_iter().map(|row| row.role)))
        })
        .connect(url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema");
    let user = Uuid::new_v4();
    for role in ["cashier", "manager"] {
        repo.create_with::<RlMember>(
            Changeset::new()
                .put(RlMember::USER_ID, user)
                .put(RlMember::ROLE, role.to_string()),
        )
        .await
        .unwrap();
    }
    let actor = repo.resolve_actor(Actor::user(user)).await.unwrap();
    assert!(actor.has_role("cashier") && actor.has_role("manager"));
    let stranger = repo
        .resolve_actor(Actor::user(Uuid::new_v4()))
        .await
        .unwrap();
    assert!(!stranger.claims_unresolved() && !stranger.has_role("manager"));
}

/// A repo with no claims source: `resolve_actor` leaves the actor alone, and a role policy on
/// it is the loud `500`.
pub async fn case_without_a_source(url: &str) {
    let repo = Repo::builder()
        .register::<RlStaff>()
        .register::<RlOrder>()
        .register::<RlMember>()
        .connect(url)
        .await
        .expect("connect");
    repo.sync_schema().await.expect("sync_schema");
    assert!(!repo.has_claims_source());
    let actor = repo
        .resolve_actor(Actor::user(Uuid::new_v4()))
        .await
        .unwrap();
    assert!(actor.claims_unresolved());
    let e = status(
        "no source",
        repo.as_actor(actor).list::<RlOrder>().await,
        500,
    );
    assert!(e.to_string().contains("claims_from"), "{e}");
    assert_eq!(
        repo.claims_for(Uuid::new_v4())
            .await
            .unwrap_err()
            .status_code(),
        500
    );
    // A failing source gives no role at an edge (`resolve_actor_or_closed`).
}

pub async fn exercise(repo: &Repo) {
    case_resolve_reads_the_roles(repo).await;
    case_role_gates_every_verb(repo).await;
    case_role_scopes_reads(repo).await;
    case_many_and_collection(repo).await;
    case_a_role_change_applies_at_the_next_resolve(repo).await;
    case_unresolved_actor_fails_loud(repo).await;
}
