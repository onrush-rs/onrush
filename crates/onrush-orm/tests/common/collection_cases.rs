//! Collection actions (`#[action] fn x() -> Result<Changeset<Self>>`, no receiver) at the data layer:
//! the engine gates on the actor, runs the body, and creates the row through the **same create
//! path** as `create_with` (guard, per-field rules, hook, owner stamp, parent stamp, create
//! policy), in one transaction. Shared by the SQLite test (`collection.rs`, one `#[test]` per
//! case) and the PostgreSQL lane (`postgres.rs`, every case on one database).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, ActionCall, ActionContext, ActionOutput, Actions, Actor, Changeset, Error, Filter,
    Repo, Resource, Result, actions, toasty,
};

// How many times each body ran: unlike a row, a counter is not undone by a rollback, so it
// proves a refused actor ran **no body code at all**.
// Per thread, not global: each `#[tokio::test]` runs its bodies on its own (current-thread)
// runtime, and other cases in the same binary run the same actions concurrently.
thread_local! {
    pub static STAFF_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static SECRET_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static OPEN_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static DRAFT_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static OPEN_UP_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A side table the action bodies write through `unscoped_tx`: a row here proves a body ran, and
/// its absence after a refusal proves the write rolled back (or never started).
#[derive(Clone, toasty::Model, Resource)]
pub struct CcAudit {
    #[key]
    #[auto]
    pub id: Uuid,
    pub note: String,
}

fn hook(cs: Changeset<CcNote>) -> Changeset<CcNote> {
    // Sees the record as written: the body's `put` of `status` and the cast `title`.
    if cs.get(CcNote::STATUS).as_deref() == Some("draft")
        && cs.get(CcNote::TITLE).as_deref() == Some("banned")
    {
        return cs.add_error(CcNote::TITLE, "is banned in drafts");
    }
    cs
}

/// An owner-scoped note with collection actions.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
pub struct CcNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(created_at)]
    pub created_at: i64,
}

#[actions]
impl CcNote {
    /// Start a draft with just a title.
    #[action(args(CcNote::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        DRAFT_RUNS.with(|c| c.set(c.get() + 1));
        Ok(Changeset::new().put(CcNote::STATUS, "draft"))
    }

    /// Writes an audit row, then creates a row whose put title breaks `max_length`.
    #[action]
    async fn overlong(ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.unscoped_tx()
            .await
            .create_with::<CcAudit>(Changeset::new().put(CcAudit::NOTE, "overlong"))
            .await?;
        Ok(Changeset::new()
            .put(CcNote::TITLE, "a title far longer than twenty")
            .put(CcNote::STATUS, "x"))
    }

    /// Writes an audit row, then leaves the required title unset.
    #[action]
    async fn untitled(ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.unscoped_tx()
            .await
            .create_with::<CcAudit>(Changeset::new().put(CcAudit::NOTE, "untitled"))
            .await?;
        Ok(Changeset::new().put(CcNote::STATUS, "x"))
    }

    /// Tries to create a note for somebody else.
    #[action(args(CcNote::TITLE))]
    fn steal() -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(CcNote::OWNER_ID, 99_i64)
            .put(CcNote::STATUS, "x"))
    }

    /// Only user 1 may run it; the body leaves a trace.
    #[action(args(CcNote::TITLE))]
    async fn staff_only(ctx: &ActionContext) -> Result<Changeset<Self>> {
        STAFF_RUNS.with(|c| c.set(c.get() + 1));
        ctx.unscoped_tx()
            .await
            .create_with::<CcAudit>(Changeset::new().put(CcAudit::NOTE, "staff_only"))
            .await?;
        Ok(Changeset::new().put(CcNote::STATUS, "staff"))
    }

    /// Refused as if it did not exist unless user 1.
    #[action(args(CcNote::TITLE))]
    async fn secret(ctx: &ActionContext) -> Result<Changeset<Self>> {
        SECRET_RUNS.with(|c| c.set(c.get() + 1));
        ctx.unscoped_tx()
            .await
            .create_with::<CcAudit>(Changeset::new().put(CcAudit::NOTE, "secret"))
            .await?;
        Ok(Changeset::new().put(CcNote::STATUS, "secret"))
    }

    /// Reads through the scoped transaction and names who ran it.
    #[action]
    async fn census(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let seen = ctx.tx().await.count::<CcNote>().await?;
        let who = ctx.actor().user_id_as::<i64>().unwrap_or(0);
        Ok(Changeset::new()
            .put(CcNote::TITLE, format!("u{who} saw {seen}"))
            .put(CcNote::STATUS, "census"))
    }

    /// Puts the owner column itself, to the actor's own id.
    #[action]
    async fn mine(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let me = ctx.actor().user_id_as::<i64>().unwrap_or(0);
        Ok(Changeset::new()
            .put(CcNote::OWNER_ID, me)
            .put(CcNote::TITLE, "mine")
            .put(CcNote::STATUS, "x"))
    }

    #[policy(action = staff_only)]
    fn only_staff(actor: &Actor) -> Access {
        (actor.user_id_as::<i64>() == Some(1)).into()
    }

    #[policy(action = secret)]
    fn only_staff_quietly(actor: &Actor) -> Access {
        if actor.user_id_as::<i64>() == Some(1) {
            Access::allow()
        } else {
            Access::deny_as_not_found()
        }
    }
}

/// An owner-scoped resource with a `#[policy(create)]` that judges the inserted row.
#[derive(Clone, toasty::Model, Resource)]
pub struct CcGated {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl CcGated {
    /// Creates a row the create policy refuses, after leaving a trace.
    #[action]
    async fn forbidden_label(ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.unscoped_tx()
            .await
            .create_with::<CcAudit>(Changeset::new().put(CcAudit::NOTE, "forbidden_label"))
            .await?;
        Ok(Changeset::new().put(CcGated::LABEL, "nope"))
    }

    /// Creates a fine row.
    #[action]
    fn fine() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(CcGated::LABEL, "fine"))
    }

    #[policy(create)]
    fn labelled(_actor: &Actor) -> Filter<CcGated> {
        CcGated::LABEL.ne("nope")
    }

    /// Allows everybody: the create rule still decides.
    #[action]
    fn open() -> Result<Changeset<Self>> {
        OPEN_RUNS.with(|c| c.set(c.get() + 1));
        Ok(Changeset::new().put(CcGated::LABEL, "open"))
    }

    #[policy(action = open)]
    fn anyone(_actor: &Actor) -> Access {
        Access::allow()
    }
}

/// A policy-bearing resource with no owner column and no create rule: a plain create by an
/// actor is refused, so an action (even one whose own policy admits everybody) cannot create it.
#[derive(Clone, toasty::Model, Resource)]
pub struct CcPolicyOnly {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
}

#[actions]
impl CcPolicyOnly {
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<CcPolicyOnly> {
        CcPolicyOnly::TITLE.ne("hidden")
    }

    /// Allows everybody, but a plain create could not create this.
    #[action]
    fn open_up() -> Result<Changeset<Self>> {
        OPEN_UP_RUNS.with(|c| c.set(c.get() + 1));
        Ok(Changeset::new().put(CcPolicyOnly::TITLE, "up"))
    }

    #[policy(action = open_up)]
    fn anyone(_actor: &Actor) -> Access {
        Access::allow()
    }
}

/// A resource that is not actor-aware: trusted, so an actor-scoped call is refused.
#[derive(Clone, toasty::Model, Resource)]
pub struct CcPlain {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
}

#[actions]
impl CcPlain {
    /// Start one.
    #[action]
    fn start() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(CcPlain::NAME, "started"))
    }
}

/// An owner-scoped parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct CcBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub cards: onrush_orm::HasMany<CcCard>,
}

/// An owner-scoped child with collection actions.
#[derive(Clone, toasty::Model, Resource)]
pub struct CcCard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(parent)]
    #[index]
    pub cc_board_id: Uuid,
    #[rush(actor)]
    pub writer_id: i64,
    #[belongs_to(key = cc_board_id, references = id)]
    pub cc_board: onrush_orm::BelongsTo<CcBoard>,
}

#[actions]
impl CcCard {
    /// Start a card.
    #[action(args(CcCard::TITLE))]
    fn start() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Tries to file the card under another board.
    #[action(args(CcCard::TITLE))]
    fn forge() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Self::CC_BOARD_ID, Uuid::nil()))
    }

    /// Names the card after its board: the collection action learns the parent from `ctx`.
    #[action]
    async fn tagged(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let board = ctx.parent_id::<CcBoard>()?;
        Ok(Changeset::new().put(Self::TITLE, format!("in-{}", &board.to_string()[..8])))
    }

    /// Asks for a parent of the wrong type.
    #[action]
    async fn wrong_parent(ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.parent_id::<CcNote>()?;
        Ok(Changeset::new().put(Self::TITLE, "x"))
    }

    /// A member action: the parent of the row.
    #[action]
    async fn retag(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let board = ctx.parent_id::<CcBoard>()?;
        Ok(Changeset::new().put(Self::TITLE, format!("re-{}", &board.to_string()[..8])))
    }
}

pub const TABLES: [&str; 7] = [
    "cc_policy_onlies",
    "cc_audits",
    "cc_notes",
    "cc_gateds",
    "cc_plains",
    "cc_boards",
    "cc_cards",
];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const ALICE: i64 = 1;
const BOB: i64 = 2;

async fn audits(repo: &Repo) -> u64 {
    repo.count::<CcAudit>().await.unwrap()
}

fn status<T: std::fmt::Debug>(what: &str, got: Result<T>, want: u16) {
    match got {
        Err(e) => assert_eq!(e.status_code(), want, "{what}: {e}"),
        Ok(v) => panic!("{what}: expected {want}, got Ok({v:?})"),
    }
}

/// The happy path: an actor gets an owner-stamped, timestamped row; the body's `put` of a
/// readonly column persists while the same column sent as an argument is dropped; System needs
/// the owner put by the body.
pub async fn case_creates_stamped_row(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let note = repo
        .as_actor(alice)
        .run_collection_with_args(
            CcNote::ACTION_DRAFT,
            &params(&[("title", "hello"), ("status", "forged"), ("owner_id", "99")]),
        )
        .await
        .unwrap();
    assert_eq!(note.title, "hello");
    assert_eq!(
        note.status, "draft",
        "the body's put wins; the argument is dropped"
    );
    assert_eq!(note.owner_id, ALICE, "the owner is stamped from the actor");
    assert!(
        note.created_at > 0,
        "timestamps are stamped by the create path"
    );
    // It is alice's: bob cannot see it.
    assert!(
        repo.as_actor(Actor::user(BOB))
            .fetch::<CcNote>(note.id)
            .await
            .unwrap()
            .is_none()
    );
    // The trusted handle has no actor to stamp: the body must put the owner (as `create_with`).
    status(
        "System without an owner",
        repo.run_collection_with_args(CcNote::ACTION_DRAFT, &params(&[("title", "t")]))
            .await,
        400,
    );
}

/// D4: an action never creates what a plain create could not. An anonymous caller on an owner
/// resource is refused (401) before the body runs, even when the action's own policy admits it.
pub async fn case_anonymous_is_refused_before_the_body(repo: &Repo) {
    let (drafts, opens) = (DRAFT_RUNS.with(|c| c.get()), OPEN_RUNS.with(|c| c.get()));
    status(
        "anonymous, no action policy",
        repo.as_actor(Actor::Anonymous)
            .run_collection_with_args(CcNote::ACTION_DRAFT, &params(&[("title", "x")]))
            .await,
        401,
    );
    // `open` has an allow-everybody policy: it adds to the create rule, never replaces it.
    status(
        "anonymous, allow-all action policy",
        repo.as_actor(Actor::Anonymous)
            .run_collection(CcGated::ACTION_OPEN)
            .await,
        401,
    );
    assert_eq!(DRAFT_RUNS.with(|c| c.get()), drafts, "the body never ran");
    assert_eq!(OPEN_RUNS.with(|c| c.get()), opens, "the body never ran");
    assert_eq!(repo.count::<CcGated>().await.unwrap(), 0);
}

/// D4 on a resource with no owner: the create rule (here "nobody", there is no create policy)
/// is added to the action's own, so an allow-all action policy cannot widen it, and the body
/// never runs.
pub async fn case_action_policy_cannot_widen_the_create_rule(repo: &Repo) {
    let runs = OPEN_UP_RUNS.with(|c| c.get());
    status(
        "allow-all policy over a refused create",
        repo.as_actor(Actor::user(ALICE))
            .run_collection(CcPolicyOnly::ACTION_OPEN_UP)
            .await,
        403,
    );
    assert_eq!(OPEN_UP_RUNS.with(|c| c.get()), runs, "the body never ran");
    assert!(
        !repo
            .as_actor(Actor::user(ALICE))
            .may_run_collection(CcPolicyOnly::ACTION_OPEN_UP)
    );
    assert_eq!(repo.count::<CcPolicyOnly>().await.unwrap(), 0);
}

/// A resource that is not actor-aware is refused for an actor (403), like every other
/// actor-scoped call; the trusted handle runs it.
pub async fn case_plain_resource_is_trusted_only(repo: &Repo) {
    status(
        "actor on a plain resource",
        repo.as_actor(Actor::user(ALICE))
            .run_collection(CcPlain::ACTION_START)
            .await,
        403,
    );
    let row = repo.run_collection(CcPlain::ACTION_START).await.unwrap();
    assert_eq!(row.name, "started");
}

/// A policy denial is 403 (or 404 for `deny_as_not_found`), and the body never ran.
pub async fn case_policy_denial_runs_no_body(repo: &Repo) {
    let (staff, secret) = (STAFF_RUNS.with(|c| c.get()), SECRET_RUNS.with(|c| c.get()));
    let bob = repo.as_actor(Actor::user(BOB));
    status(
        "403",
        bob.run_collection_with_args(CcNote::ACTION_STAFF_ONLY, &params(&[("title", "t")]))
            .await,
        403,
    );
    status(
        "404",
        bob.run_collection_with_args(CcNote::ACTION_SECRET, &params(&[("title", "t")]))
            .await,
        404,
    );
    assert_eq!(
        STAFF_RUNS.with(|c| c.get()),
        staff,
        "a refused actor runs no body code"
    );
    assert_eq!(
        SECRET_RUNS.with(|c| c.get()),
        secret,
        "a refused actor runs no body code"
    );
    assert!(!bob.may_run_collection(CcNote::ACTION_STAFF_ONLY));
    assert!(!bob.may_run_collection(CcNote::ACTION_SECRET));
    // The permitted actor runs it and may says so.
    let alice = repo.as_actor(Actor::user(ALICE));
    assert!(alice.may_run_collection(CcNote::ACTION_STAFF_ONLY));
    let made = alice
        .run_collection_with_args(CcNote::ACTION_STAFF_ONLY, &params(&[("title", "t")]))
        .await
        .unwrap();
    assert_eq!(made.status, "staff");
    assert_eq!(STAFF_RUNS.with(|c| c.get()), staff + 1);
    // Anonymous: `may` agrees with the run (401).
    assert!(
        !repo
            .as_actor(Actor::Anonymous)
            .may_run_collection(CcNote::ACTION_DRAFT)
    );
}

/// The create policy still judges the inserted row: a miss is 403 and the body's own writes
/// roll back with it.
pub async fn case_create_policy_judges_the_inserted_row(repo: &Repo) {
    let before = audits(repo).await;
    let alice = repo.as_actor(Actor::user(ALICE));
    status(
        "create policy miss",
        alice.run_collection(CcGated::ACTION_FORBIDDEN_LABEL).await,
        403,
    );
    assert_eq!(
        audits(repo).await,
        before,
        "the audit row rolled back with the refused insert"
    );
    let n = repo.count::<CcGated>().await.unwrap();
    let fine = alice.run_collection(CcGated::ACTION_FINE).await.unwrap();
    assert_eq!(fine.owner_id, ALICE);
    assert_eq!(repo.count::<CcGated>().await.unwrap(), n + 1);
}

/// Validation: per-field rules on a body `put`, a missing required value, the hook on the record
/// as written, and a missing declared argument are 422, and a failure after the body rolls its
/// writes back.
pub async fn case_validation_rolls_back(repo: &Repo) {
    let alice = repo.as_actor(Actor::user(ALICE));
    let before = audits(repo).await;
    let notes = repo.count::<CcNote>().await.unwrap();
    for (what, got) in [
        (
            "overlong put",
            alice.run_collection(CcNote::ACTION_OVERLONG).await,
        ),
        (
            "untitled",
            alice.run_collection(CcNote::ACTION_UNTITLED).await,
        ),
    ] {
        match got {
            Err(Error::Validation(e)) => {
                assert!(
                    e.get("title").is_some(),
                    "{what}: errors are keyed on the field: {e:?}"
                )
            }
            other => panic!("{what}: expected a validation error, got {other:?}"),
        }
    }
    assert_eq!(audits(repo).await, before, "the body's writes rolled back");
    assert_eq!(repo.count::<CcNote>().await.unwrap(), notes);

    // The hook sees the record as written (status put by the body, title cast).
    match alice
        .run_collection_with_args(CcNote::ACTION_DRAFT, &params(&[("title", "banned")]))
        .await
    {
        Err(Error::Validation(e)) => assert!(e.get("title").is_some(), "{e:?}"),
        other => panic!("hook: {other:?}"),
    }
    // A missing declared argument is a keyed error, and a per-field rule on a cast argument too.
    match alice.run_collection(CcNote::ACTION_DRAFT).await {
        Err(Error::Validation(e)) => assert!(e.get("title").is_some(), "{e:?}"),
        other => panic!("missing arg: {other:?}"),
    }
    match alice
        .run_collection_with_args(
            CcNote::ACTION_DRAFT,
            &params(&[("title", "a title far longer than twenty")]),
        )
        .await
    {
        Err(Error::Validation(e)) => assert!(e.get("title").is_some(), "{e:?}"),
        other => panic!("max_length arg: {other:?}"),
    }
}

/// In a collection body `ctx.actor()` is the caller, not `System`, and `ctx.tx()` reads are
/// scoped to it (no row was authorized first, so this is the only read a body should trust).
/// A body that `put`s the owner column to the actor's own id is accepted.
pub async fn case_body_sees_the_actor_and_scoped_reads(repo: &Repo) {
    let alice = repo.as_actor(Actor::user(ALICE));
    alice
        .run_collection_with_args(CcNote::ACTION_DRAFT, &params(&[("title", "census seed")]))
        .await
        .unwrap();
    for (who, id) in [(Actor::user(ALICE), ALICE), (Actor::user(BOB), BOB)] {
        let visible = repo.as_actor(who).count::<CcNote>().await.unwrap();
        let note = repo
            .as_actor(who)
            .run_collection(CcNote::ACTION_CENSUS)
            .await
            .unwrap();
        assert_eq!(note.title, format!("u{id} saw {visible}"));
        assert_eq!(note.owner_id, id);
    }
    assert!(
        repo.count::<CcNote>().await.unwrap()
            > repo
                .as_actor(Actor::user(BOB))
                .count::<CcNote>()
                .await
                .unwrap(),
        "bob's scoped read saw fewer rows than exist"
    );
    let own = alice.run_collection(CcNote::ACTION_MINE).await.unwrap();
    assert_eq!(own.owner_id, ALICE);
}

/// A body that `put`s another owner is refused (403): the owner is the actor's alone.
pub async fn case_foreign_owner_put_is_forbidden(repo: &Repo) {
    status(
        "foreign owner",
        repo.as_actor(Actor::user(ALICE))
            .run_collection_with_args(CcNote::ACTION_STEAL, &params(&[("title", "t")]))
            .await,
        403,
    );
}

/// Nested: `under` stamps the parent key; a hidden parent is 404 before anything runs; a body
/// that names another parent is 403; a parent-scoped resource without `under` is refused.
pub async fn case_nested_stamps_and_guards_the_parent(repo: &Repo) {
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    let board = repo
        .as_actor(alice)
        .create::<CcBoard>(&params(&[("name", "mine")]))
        .await
        .unwrap();
    let under = repo
        .as_actor(alice)
        .under::<CcBoard>(board.id)
        .await
        .unwrap();
    let card = under
        .run_collection_with_args(CcCard::ACTION_START, &params(&[("title", "c")]))
        .await
        .unwrap();
    assert_eq!(
        card.cc_board_id, board.id,
        "the parent key is stamped from `under`"
    );
    assert_eq!(card.writer_id, ALICE);
    assert!(under.may_run_collection(CcCard::ACTION_START));

    // A forged parent key (the body puts another board) is refused, and nothing is created.
    let cards = repo.count::<CcCard>().await.unwrap();
    status(
        "forged parent",
        under
            .run_collection_with_args(CcCard::ACTION_FORGE, &params(&[("title", "c")]))
            .await,
        403,
    );
    // A forged parent in the arguments is dropped (not castable).
    let again = under
        .run_collection_with_args(
            CcCard::ACTION_START,
            &params(&[("title", "d"), ("cc_board_id", &Uuid::nil().to_string())]),
        )
        .await
        .unwrap();
    assert_eq!(again.cc_board_id, board.id);
    assert_eq!(repo.count::<CcCard>().await.unwrap(), cards + 1);

    // Bob cannot reach alice's board: the parent read is a 404, so no action can run under it.
    assert_eq!(
        repo.as_actor(bob)
            .under::<CcBoard>(board.id)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    // No `under`: an actor never reaches a child's actions without the parent check.
    match repo
        .as_actor(alice)
        .run_collection_with_args(CcCard::ACTION_START, &params(&[("title", "c")]))
        .await
    {
        Err(e) => {
            assert_eq!(e.status_code(), 500);
            assert!(e.to_string().contains("under::<CcBoard>"), "{e}");
        }
        Ok(v) => panic!("ran without its parent: {v:?}"),
    }
    assert!(
        !repo
            .as_actor(alice)
            .may_run_collection(CcCard::ACTION_START)
    );
}

/// ADR 0020: `ctx.parent_id::<P>()` is the key of the parent the run is narrowed to, for a
/// collection action and for a member action. No parent, or the wrong parent type, is a 500.
pub async fn case_action_context_knows_its_parent(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let board = repo
        .as_actor(alice)
        .create::<CcBoard>(&params(&[("name", "mine")]))
        .await
        .unwrap();
    let under = repo
        .as_actor(alice)
        .under::<CcBoard>(board.id)
        .await
        .unwrap();
    let card = under
        .run_collection_with_args(CcCard::ACTION_TAGGED, &params(&[]))
        .await
        .unwrap();
    assert_eq!(card.title, format!("in-{}", &board.id.to_string()[..8]));
    let moved = under.run(CcCard::ACTION_RETAG, card.id).await.unwrap();
    assert_eq!(moved.title, format!("re-{}", &board.id.to_string()[..8]));
    // A parent of another type than the action asks for: a loud 500 that names both.
    match under
        .run_collection_with_args(CcCard::ACTION_WRONG_PARENT, &params(&[]))
        .await
    {
        Err(e) => {
            assert_eq!(e.status_code(), 500);
            assert!(e.to_string().contains("CcNote"), "{e}");
        }
        Ok(v) => panic!("ran under the wrong parent: {v:?}"),
    }
    // A trusted run with no parent has none to give.
    match repo
        .as_actor(Actor::System)
        .run_collection_with_args(CcCard::ACTION_TAGGED, &params(&[]))
        .await
    {
        Err(e) => {
            assert_eq!(e.status_code(), 500);
            assert!(e.to_string().contains("no parent"), "{e}");
        }
        Ok(v) => panic!("ran with no parent: {v:?}"),
    }
}

/// String dispatch (`Actions::run_as`, what the MCP and JSON edges call): a collection name with
/// no id creates; with an id, or a member name without one, is 400.
pub async fn case_string_dispatch(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let input = ActionCall::<Uuid>::new().params(params(&[("title", "vianame")]));
    match CcNote::run_as(repo, alice, "draft", input).await.unwrap() {
        ActionOutput::Record(n) => {
            assert_eq!(n.title, "vianame");
            assert_eq!(n.owner_id, ALICE);
        }
        _ => panic!("expected a record"),
    }
    let with_id = ActionCall::<Uuid>::new()
        .id(Uuid::new_v4())
        .params(params(&[("title", "x")]));
    assert_eq!(
        CcNote::run_as(repo, alice, "draft", with_id)
            .await
            .err()
            .map(|e| e.status_code()),
        Some(400)
    );
    // Not actor-aware: the trusted dispatch.
    match CcPlain::run_as(repo, alice, "start", ActionCall::<Uuid>::new())
        .await
        .unwrap()
    {
        ActionOutput::Record(p) => assert_eq!(p.name, "started"),
        _ => panic!("expected a record"),
    }
}

/// The schema lists a collection action as non-member, typed.
pub async fn case_schema_lists_it_as_a_collection_action(_repo: &Repo) {
    let spec = CcNote::resource_schema()
        .actions
        .iter()
        .find(|a| a.name == "draft")
        .expect("draft is listed");
    assert!(!spec.member && spec.typed && spec.mutating);
    assert_eq!(spec.accepts, &["title"]);
}

pub async fn exercise(repo: &Repo) {
    case_creates_stamped_row(repo).await;
    case_anonymous_is_refused_before_the_body(repo).await;
    case_action_policy_cannot_widen_the_create_rule(repo).await;
    case_plain_resource_is_trusted_only(repo).await;
    case_policy_denial_runs_no_body(repo).await;
    case_create_policy_judges_the_inserted_row(repo).await;
    case_validation_rolls_back(repo).await;
    case_foreign_owner_put_is_forbidden(repo).await;
    case_body_sees_the_actor_and_scoped_reads(repo).await;
    case_nested_stamps_and_guards_the_parent(repo).await;
    case_action_context_knows_its_parent(repo).await;
    case_string_dispatch(repo).await;
    case_schema_lists_it_as_a_collection_action(repo).await;
}

/// A fresh in-memory repo with the models.
pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register::<CcAudit>()
        .register::<CcNote>()
        .register::<CcGated>()
        .register::<CcPlain>()
        .register::<CcPolicyOnly>()
        .register::<CcBoard>()
        .register::<CcCard>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}
