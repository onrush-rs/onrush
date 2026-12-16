//! `run_many`: a member action over a set of ids, all or nothing, at the data layer. Shared by the
//! SQLite test (`run_many.rs`, one `#[tokio::test]` per case) and the PostgreSQL lane
//! (`postgres.rs`, every case on one database).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, ActionContext, ActionKind, Actor, Changeset, Error, Repo, Resource, Result, actions,
    toasty,
};

/// The ids whose `stamp` body ran: unlike a row, this log is not undone by a rollback, so an
/// entry after a failed call proves that the id really ran before the failure. It is keyed by id,
/// not a bare counter: the SQLite cases run in parallel in one process, so a shared counter
/// would see the runs of another case.
pub static STAMPED: Mutex<Vec<Uuid>> = Mutex::new(Vec::new());

/// How many times the `stamp` body ran for any of `ids`.
pub fn stamp_runs(ids: &[Uuid]) -> usize {
    STAMPED
        .lock()
        .unwrap()
        .iter()
        .filter(|id| ids.contains(id))
        .count()
}

/// A side table `stamp` writes through `unscoped_tx`: a row proves a body ran, and its absence
/// after a failed call proves the write rolled back.
#[derive(Clone, toasty::Model, Resource)]
pub struct RmAudit {
    #[key]
    #[auto]
    pub id: Uuid,
    pub note: String,
}

fn hook(cs: Changeset<RmNote>) -> Changeset<RmNote> {
    // `banned` rows can be neither published nor stamped.
    if cs.get(RmNote::STATUS).as_deref() == Some("published")
        && cs.get(RmNote::TITLE).as_deref() == Some("banned")
    {
        return cs.add_error(RmNote::TITLE, "is banned from publishing");
    }
    cs
}

/// An owner-scoped note.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
pub struct RmNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(actor)]
    pub owner_id: i64,
}

#[actions]
impl RmNote {
    /// Publish a note.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmNote::STATUS, "published"))
    }

    /// Leaves a trace in the audit table, then publishes.
    #[action(many)]
    async fn stamp(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        STAMPED.lock().unwrap().push(self.id);
        ctx.unscoped_tx()
            .await
            .create_with::<RmAudit>(Changeset::new().put(RmAudit::NOTE, "stamp"))
            .await?;
        Ok(Changeset::new().put(RmNote::STATUS, "published"))
    }

    /// Rename with a new title.
    #[action(args(RmNote::TITLE), many)]
    fn rename(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmNote::STATUS, "renamed"))
    }

    /// Not opted in to the bulk form on the edges.
    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmNote::STATUS, "touched"))
    }

    /// A collection action: creates, takes no ids.
    #[action(args(RmNote::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmNote::STATUS, "draft"))
    }

    /// Refused for a note titled `locked`, even to its owner.
    #[action(many)]
    fn seal(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmNote::STATUS, "sealed"))
    }

    /// Publishes after a pause, so two overlapping runs hold their first lock while the other
    /// takes its own (the deadlock window, if the lock order were the input order).
    #[action]
    async fn linger(&self, _ctx: &ActionContext) -> Result<Changeset<Self>> {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        Ok(Changeset::new().put(RmNote::STATUS, "lingered"))
    }

    #[policy(action = seal)]
    fn not_locked(_actor: &Actor, note: &RmNote) -> Access {
        (note.title != "locked").into()
    }
}

/// A resource that is not actor-aware: trusted.
#[derive(Clone, toasty::Model, Resource)]
pub struct RmPlain {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(readonly)]
    pub done: bool,
}

#[actions]
impl RmPlain {
    /// Finish one.
    #[action(many)]
    fn finish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmPlain::DONE, true))
    }
}

/// An owner-scoped parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct RmBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub cards: onrush_orm::HasMany<RmCard>,
}

/// An owner-scoped child.
#[derive(Clone, toasty::Model, Resource)]
pub struct RmCard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(readonly)]
    pub done: bool,
    #[rush(parent)]
    #[index]
    pub rm_board_id: Uuid,
    #[rush(actor)]
    pub writer_id: i64,
    #[belongs_to(key = rm_board_id, references = id)]
    pub rm_board: onrush_orm::BelongsTo<RmBoard>,
}

#[actions]
impl RmCard {
    /// Check a card off.
    #[action(many)]
    fn check_off(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(RmCard::DONE, true))
    }
}

pub const TABLES: [&str; 5] = [
    "rm_audits",
    "rm_notes",
    "rm_plains",
    "rm_boards",
    "rm_cards",
];

const ALICE: i64 = 1;
const BOB: i64 = 2;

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

async fn audits(repo: &Repo) -> u64 {
    repo.count::<RmAudit>().await.unwrap()
}

async fn note(repo: &Repo, owner: i64, title: &str) -> RmNote {
    repo.as_actor(Actor::user(owner))
        .create::<RmNote>(&params(&[("title", title)]))
        .await
        .unwrap()
}

async fn statuses(repo: &Repo, notes: &[RmNote]) -> Vec<String> {
    let mut out = Vec::new();
    for n in notes {
        out.push(repo.fetch::<RmNote>(n.id).await.unwrap().unwrap().status);
    }
    out
}

/// A new note whose id sorts after every one of `others`: `run_many` locks in ascending id order,
/// so this is the id that fails **after** the others ran (a rollback then has work to undo).
async fn note_sorting_last(repo: &Repo, owner: i64, title: &str, others: &[RmNote]) -> RmNote {
    loop {
        let n = note(repo, owner, title).await;
        if others.iter().all(|o| o.id < n.id) {
            return n;
        }
    }
}

/// The happy path: every id runs, the records come back in the order given, as the actor.
pub async fn case_runs_all_in_input_order(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let notes = [
        note(repo, ALICE, "a").await,
        note(repo, ALICE, "b").await,
        note(repo, ALICE, "c").await,
    ];
    let ids = [notes[2].id, notes[0].id, notes[1].id];
    let done = repo
        .as_actor(alice)
        .run_many(RmNote::ACTION_PUBLISH, &ids)
        .await
        .unwrap();
    assert_eq!(
        done.iter().map(|n| n.id).collect::<Vec<_>>(),
        ids,
        "input order, not lock order"
    );
    assert!(done.iter().all(|n| n.status == "published"));
    assert_eq!(statuses(repo, &notes).await, ["published"; 3]);
    // Trusted: the same call with no actor.
    let more = note(repo, BOB, "bobs").await;
    let done = repo
        .run_many(RmNote::ACTION_PUBLISH, &[more.id])
        .await
        .unwrap();
    assert_eq!(done[0].status, "published");
}

/// One foreign id among owned ones is a 404 and nothing changes (not even the ids that ran first).
pub async fn case_foreign_id_is_404_and_rolls_back(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let mine = [note(repo, ALICE, "m1").await, note(repo, ALICE, "m2").await];
    let bob_note = note_sorting_last(repo, BOB, "bobs", &mine).await;
    let before = audits(repo).await;
    let ids = [bob_note.id, mine[0].id, mine[1].id];
    status(
        "a foreign id",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_STAMP, &ids)
            .await,
        404,
    );
    assert_eq!(
        stamp_runs(&[mine[0].id, mine[1].id]),
        2,
        "the owned ids ran before the foreign one failed"
    );
    assert_eq!(audits(repo).await, before, "their audit rows rolled back");
    assert_eq!(statuses(repo, &mine).await, ["", ""]);
    // A missing id is the same 404.
    status(
        "a missing id",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_PUBLISH, &[mine[0].id, Uuid::new_v4()])
            .await,
        404,
    );
    assert_eq!(statuses(repo, &mine).await, ["", ""]);
    // Anonymous: whatever a single `run` answers (the resource declares a policy, so 401).
    let single = repo
        .as_actor(Actor::Anonymous)
        .run(RmNote::ACTION_PUBLISH, mine[0].id)
        .await
        .unwrap_err()
        .status_code();
    status(
        "anonymous",
        repo.as_actor(Actor::Anonymous)
            .run_many(RmNote::ACTION_PUBLISH, &[mine[0].id])
            .await,
        single,
    );
}

/// A write policy refusing one id is a 403 for the call and rolls everything back.
pub async fn case_policy_refusal_is_403_and_rolls_back(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let a = note(repo, ALICE, "fine").await;
    let b = note(repo, ALICE, "fine too").await;
    let locked = note_sorting_last(repo, ALICE, "locked", &[a.clone(), b.clone()]).await;
    let out = repo
        .as_actor(alice)
        .run_many(RmNote::ACTION_SEAL, &[a.id, locked.id, b.id])
        .await;
    status("a locked note", out, 403);
    assert_eq!(
        statuses(repo, &[a.clone(), b.clone(), locked.clone()]).await,
        ["", "", ""]
    );
    // Without the locked one it goes through.
    let done = repo
        .as_actor(alice)
        .run_many(RmNote::ACTION_SEAL, &[a.id, b.id])
        .await
        .unwrap();
    assert!(done.iter().all(|n| n.status == "sealed"));
}

/// A validation failure is a 422 that names the id, and rolls back.
pub async fn case_validation_names_the_id_and_rolls_back(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let good = [
        note(repo, ALICE, "ok1").await,
        note(repo, ALICE, "ok2").await,
    ];
    let banned = note_sorting_last(repo, ALICE, "banned", &good).await;
    let before = audits(repo).await;
    let ids = [good[0].id, good[1].id, banned.id];
    let err = status(
        "a banned title",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_STAMP, &ids)
            .await,
        422,
    );
    let Error::Validation(errors) = err else {
        panic!("expected validation errors")
    };
    let base = errors.get("_base").expect("a `_base` message").join(" ");
    assert!(
        base.contains(&banned.id.to_string()),
        "names the id: {base}"
    );
    assert!(errors.get("title").is_some(), "the field error is kept");
    assert_eq!(audits(repo).await, before, "rolled back");
    assert_eq!(statuses(repo, &good).await, ["", ""]);
}

/// The cap is checked before any work: a 101st id is a 400 even when every id is unknown.
pub async fn case_the_cap_holds(repo: &Repo) {
    assert_eq!(onrush_orm::RUN_MANY_MAX, 100);
    let alice = Actor::user(ALICE);
    let real = note(repo, ALICE, "capped").await;
    let mut over: Vec<Uuid> = (0..100).map(|_| Uuid::new_v4()).collect();
    over.push(real.id);
    let err = status(
        "101 ids",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_STAMP, &over)
            .await,
        400,
    );
    assert!(err.to_string().contains("100"), "{err}");
    assert_eq!(stamp_runs(&over), 0, "no work was done");
    // Counted as given: 101 copies of one id are still 101.
    status(
        "101 duplicates",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_PUBLISH, &vec![real.id; 101])
            .await,
        400,
    );
    // The trusted handle is capped too.
    status(
        "trusted, 101 ids",
        repo.run_many(RmNote::ACTION_PUBLISH, &over).await,
        400,
    );
    // Exactly 100 passes the cap (the unknown ids are then a 404, not a 400).
    over.pop();
    status(
        "100 unknown ids",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_PUBLISH, &over)
            .await,
        404,
    );
}

/// A repeated id runs once; an empty list is `Ok(vec![])`.
pub async fn case_duplicates_run_once_and_empty_is_empty(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let (a, b) = (note(repo, ALICE, "d1").await, note(repo, ALICE, "d2").await);
    let before = audits(repo).await;
    let done = repo
        .as_actor(alice)
        .run_many(RmNote::ACTION_STAMP, &[b.id, a.id, b.id, b.id, a.id])
        .await
        .unwrap();
    assert_eq!(
        done.iter().map(|n| n.id).collect::<Vec<_>>(),
        [b.id, a.id],
        "first occurrence order"
    );
    assert_eq!(audits(repo).await, before + 2, "each body ran once");
    let none = repo
        .as_actor(alice)
        .run_many::<RmNote>(RmNote::ACTION_PUBLISH, &[])
        .await
        .unwrap();
    assert!(none.is_empty());
    // Empty does no work even for an actor who owns nothing.
    assert!(
        repo.as_actor(Actor::Anonymous)
            .run_many::<RmNote>(RmNote::ACTION_PUBLISH, &[])
            .await
            .unwrap()
            .is_empty()
    );
}

/// The action's arguments are cast and validated once and applied to every id.
pub async fn case_arguments_apply_to_every_id(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let (a, b) = (
        note(repo, ALICE, "old1").await,
        note(repo, ALICE, "old2").await,
    );
    let done = repo
        .as_actor(alice)
        .run_many_with_args(
            RmNote::ACTION_RENAME,
            &[a.id, b.id],
            &params(&[("title", "new")]),
        )
        .await
        .unwrap();
    assert!(
        done.iter()
            .all(|n| n.title == "new" && n.status == "renamed")
    );
    // A bad argument is a 422 before any id is touched.
    status(
        "an overlong title",
        repo.as_actor(alice)
            .run_many_with_args(
                RmNote::ACTION_RENAME,
                &[a.id],
                &params(&[("title", "a title far longer than twenty")]),
            )
            .await,
        422,
    );
    status(
        "a missing required argument",
        repo.as_actor(alice)
            .run_many(RmNote::ACTION_RENAME, &[a.id])
            .await,
        422,
    );
}

/// A collection action is refused with a clear error by name (the typed handle does not even
/// type-check: `tests/ui/actions_run_many_collection_handle.rs`), and `run_many` needs no `many`
/// opt-in (that is the edges' switch, not the ORM's).
pub async fn case_collection_actions_are_refused(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let n = note(repo, ALICE, "c").await;
    let err = status(
        "a collection action",
        repo.as_actor(alice)
            .run_many_named::<RmNote>("draft", &[n.id], &BTreeMap::new())
            .await,
        400,
    );
    assert!(err.to_string().contains("collection action"), "{err}");
    // `touch` is not `many`: the ORM still runs it in bulk.
    let done = repo
        .as_actor(alice)
        .run_many(RmNote::ACTION_TOUCH, &[n.id])
        .await
        .unwrap();
    assert_eq!(done[0].status, "touched");
    let spec = |name: &str| {
        RmNote::resource_schema()
            .actions
            .iter()
            .find(|a| a.name == name)
            .copied()
            .unwrap()
    };
    assert!(spec("publish").many && spec("rename").many);
    assert!(!spec("touch").many && !spec("draft").many);
    assert_eq!(spec("publish").kind, ActionKind::Custom);
}

/// A resource that is not actor-aware: trusted only, an actor handle is refused (403), as for a
/// single run.
pub async fn case_plain_resource_is_trusted_only(repo: &Repo) {
    let a = repo
        .create::<RmPlain>(&params(&[("name", "x")]))
        .await
        .unwrap();
    status(
        "an actor on a plain resource",
        repo.as_actor(Actor::user(ALICE))
            .run_many(RmPlain::ACTION_FINISH, &[a.id])
            .await,
        403,
    );
    let done = repo
        .run_many(RmPlain::ACTION_FINISH, &[a.id])
        .await
        .unwrap();
    assert!(done[0].done);
}

/// Nested: a hidden parent is a 404 before anything runs, another parent's child is a 404 and
/// rolls back, and the parent's own children run.
pub async fn case_nested_run_is_scoped_to_the_parent(repo: &Repo) {
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    let mk = |who: Actor, name: &'static str| async move {
        repo.as_actor(who)
            .create::<RmBoard>(&params(&[("name", name)]))
            .await
            .unwrap()
    };
    let (board, other) = (mk(alice, "mine").await, mk(alice, "other").await);
    let card = |board: RmBoard, title: &'static str| async move {
        repo.as_actor(alice)
            .under::<RmBoard>(board.id)
            .await
            .unwrap()
            .create::<RmCard>(&params(&[("title", title)]))
            .await
            .unwrap()
    };
    let (c1, c2) = (
        card(board.clone(), "c1").await,
        card(board.clone(), "c2").await,
    );
    let stray = card(other.clone(), "stray").await;
    let done_of = |c: &RmCard| {
        let id = c.id;
        async move { repo.fetch::<RmCard>(id).await.unwrap().unwrap().done }
    };

    // Bob cannot read alice's board: no handle, no run.
    assert_eq!(
        repo.as_actor(bob)
            .under::<RmBoard>(board.id)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    let under = repo
        .as_actor(alice)
        .under::<RmBoard>(board.id)
        .await
        .unwrap();
    // Another parent's child among the ids: a 404, and c1/c2 stay as they were.
    status(
        "another parent's child",
        under
            .run_many(RmCard::ACTION_CHECK_OFF, &[c1.id, stray.id, c2.id])
            .await,
        404,
    );
    assert!(!done_of(&c1).await && !done_of(&c2).await && !done_of(&stray).await);
    // Its own children run.
    let done = under
        .run_many(RmCard::ACTION_CHECK_OFF, &[c2.id, c1.id])
        .await
        .unwrap();
    assert_eq!(
        done.iter().map(|c| c.id).collect::<Vec<_>>(),
        [c2.id, c1.id]
    );
    assert!(done_of(&c1).await && done_of(&c2).await && !done_of(&stray).await);
    // No `under`: an actor never reaches a child without the parent check.
    let err = repo
        .as_actor(alice)
        .run_many(RmCard::ACTION_CHECK_OFF, &[c1.id])
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(err.to_string().contains("under::<RmBoard>"), "{err}");
}

/// `may_run_many` asks the same per-row rule without writing.
pub async fn case_may_run_many(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let fine = note(repo, ALICE, "fine").await;
    let locked = note(repo, ALICE, "locked").await;
    let h = repo.as_actor(alice);
    assert!(
        h.may_run_many(RmNote::ACTION_SEAL, std::slice::from_ref(&fine))
            .await
            .unwrap()
    );
    assert!(
        !h.may_run_many(RmNote::ACTION_SEAL, &[fine.clone(), locked.clone()])
            .await
            .unwrap()
    );
    assert_eq!(statuses(repo, &[fine, locked]).await, ["", ""]);
}

/// Two runs over the same ids given in opposite orders, at the same time: rows are locked in
/// ascending id order whatever the input order, so neither waits on a lock the other holds
/// while holding one it needs. Locked in input order instead, PostgreSQL detects the cycle and
/// aborts one of them (`deadlock detected`). PostgreSQL only: it is the backend with row locks.
pub async fn case_overlapping_runs_do_not_deadlock(repo: &Repo) {
    let alice = Actor::user(ALICE);
    let mut notes = Vec::new();
    for i in 0..6 {
        notes.push(note(repo, ALICE, &format!("o{i}")).await);
    }
    let mut ids: Vec<Uuid> = notes.iter().map(|n| n.id).collect();
    for round in 0..4 {
        // A different interleaving each round; the two inputs are always each other's reverse.
        ids.rotate_left(round);
        let forward = ids.clone();
        let backward: Vec<Uuid> = ids.iter().rev().copied().collect();
        let (r1, r2) = (repo.clone(), repo.clone());
        let a = tokio::spawn(async move {
            r1.as_actor(alice)
                .run_many(RmNote::ACTION_LINGER, &forward)
                .await
                .map(|v| v.len())
        });
        let b = tokio::spawn(async move {
            r2.as_actor(alice)
                .run_many(RmNote::ACTION_LINGER, &backward)
                .await
                .map(|v| v.len())
        });
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        assert_eq!(
            a.unwrap_or_else(|e| panic!("round {round}, forward: {e}")),
            6
        );
        assert_eq!(
            b.unwrap_or_else(|e| panic!("round {round}, backward: {e}")),
            6
        );
    }
}

pub async fn exercise(repo: &Repo) {
    case_runs_all_in_input_order(repo).await;
    case_foreign_id_is_404_and_rolls_back(repo).await;
    case_policy_refusal_is_403_and_rolls_back(repo).await;
    case_validation_names_the_id_and_rolls_back(repo).await;
    case_the_cap_holds(repo).await;
    case_duplicates_run_once_and_empty_is_empty(repo).await;
    case_arguments_apply_to_every_id(repo).await;
    case_collection_actions_are_refused(repo).await;
    case_plain_resource_is_trusted_only(repo).await;
    case_nested_run_is_scoped_to_the_parent(repo).await;
    case_may_run_many(repo).await;
}

/// A fresh in-memory repo with the models.
pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register::<RmAudit>()
        .register::<RmNote>()
        .register::<RmPlain>()
        .register::<RmBoard>()
        .register::<RmCard>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}
