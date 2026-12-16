//! `#[rush(parent)]`: the parent key is server-stamped, never castable, `load_parent` reads the
//! parent through the parent's own scope, and the **data layer** refuses every actor-scoped path
//! to a child that does not go through `ActorRepo::under` (the parent check), and matches the key
//! in the write itself. Shared by the SQLite test (`parent.rs`, one `#[test]` per case) and the
//! PostgreSQL lane (`postgres.rs`, every case on one database) so both backends run the same
//! assertions.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Actor, Changeset, Repo, Resource, Result, Value, actions, toasty};

/// An owner-scoped parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct PcBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub cards: onrush_orm::HasMany<PcCard>,
    #[has_many]
    pub notes: onrush_orm::HasMany<PcNote>,
    #[has_many]
    pub tags: onrush_orm::HasMany<PcTag>,
}

#[actions]
impl PcBoard {
    /// Read every card through the action's scoped transaction: refused, a card is only
    /// reachable under its parent.
    #[action]
    async fn peek(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let mut tx = ctx.tx().await;
        tx.list::<PcCard>().await?;
        Ok(Changeset::new())
    }
}

/// A child of `PcBoard`, itself actor-aware (owner `writer_id`), soft-deletable, with actions.
#[derive(Clone, toasty::Model, Resource)]
pub struct PcCard {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 40)]
    pub title: String,
    #[unique]
    #[rush(required)]
    pub code: String,
    #[rush(readonly)]
    pub published: bool,
    #[rush(parent)]
    #[index]
    pub pc_board_id: Uuid,
    #[rush(actor)]
    pub writer_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[belongs_to(key = pc_board_id, references = id)]
    pub pc_board: onrush_orm::BelongsTo<PcBoard>,
}

#[actions]
impl PcCard {
    /// Publish the card.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(PcCard::PUBLISHED, true))
    }

    /// Try to move the card to another parent: refused.
    #[action]
    fn reparent(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Self::PC_BOARD_ID, Uuid::nil()))
    }
}

/// A child of `PcBoard` that is **not** actor-aware: as open as its readable parent.
#[derive(Clone, toasty::Model, Resource)]
pub struct PcNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub text: String,
    #[rush(parent)]
    #[index]
    pub pc_board_id: Uuid,
    #[belongs_to(key = pc_board_id, references = id)]
    pub pc_board: onrush_orm::BelongsTo<PcBoard>,
}

/// A child of `PcBoard` whose rules are declared `#[policy]`s: the policy branches of the writes
/// carry the key match too.
#[derive(Clone, toasty::Model, Resource)]
pub struct PcTag {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub label: String,
    #[rush(parent)]
    #[index]
    pub pc_board_id: Uuid,
    #[rush(actor)]
    pub writer_id: i64,
    #[belongs_to(key = pc_board_id, references = id)]
    pub pc_board: onrush_orm::BelongsTo<PcBoard>,
}

#[actions]
impl PcTag {
    #[policy(read)]
    fn readable(actor: &Actor) -> onrush_orm::Filter<PcTag> {
        onrush_orm::Filter::owned_by(actor)
    }

    #[policy(update)]
    fn writable(actor: &Actor) -> onrush_orm::Filter<PcTag> {
        onrush_orm::Filter::owned_by(actor)
    }

    #[policy(destroy)]
    fn removable(actor: &Actor) -> onrush_orm::Filter<PcTag> {
        onrush_orm::Filter::owned_by(actor)
    }

    /// Rename the tag.
    #[action]
    fn shout(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(PcTag::LABEL, "LOUD"))
    }
}

pub const TABLES: [&str; 4] = ["pc_boards", "pc_cards", "pc_notes", "pc_tags"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const ALICE: i64 = 1;
const BOB: i64 = 2;

/// Two owner-scoped boards and children under each, made by the trusted `System` handle.
pub struct World {
    pub alice: Actor,
    pub bob: Actor,
    /// Alice's board and bob's board.
    pub ba: PcBoard,
    pub bb: PcBoard,
    /// A card **bob owns** under **alice's** board: invisible to bob's parent check.
    pub leak: PcCard,
    /// A card bob owns under his own board.
    pub mine: PcCard,
    /// Notes (not actor-aware) under each board.
    pub note_a: PcNote,
    pub note_b: PcNote,
}

pub async fn world(repo: &Repo) -> World {
    let (alice, bob) = (Actor::user(ALICE), Actor::user(BOB));
    let board = |who: Actor, name: &'static str| async move {
        repo.as_actor(who)
            .create::<PcBoard>(&params(&[("name", name)]))
            .await
            .unwrap()
    };
    let ba = board(alice, "alice's").await;
    let bb = board(bob, "bob's").await;
    let card = |b: Uuid, writer: i64, title: &'static str| async move {
        repo.as_actor(Actor::System)
            .under::<PcBoard>(b)
            .await
            .unwrap()
            .create_with::<PcCard>(
                PcCard::changeset(&params(&[
                    ("title", title),
                    ("code", &Uuid::new_v4().to_string()),
                ]))
                .put(PcCard::WRITER_ID, writer),
            )
            .await
            .unwrap()
    };
    let note = |b: Uuid, text: &'static str| async move {
        repo.as_actor(Actor::System)
            .under::<PcBoard>(b)
            .await
            .unwrap()
            .create::<PcNote>(&params(&[("text", text)]))
            .await
            .unwrap()
    };
    World {
        alice,
        bob,
        leak: card(ba.id, BOB, "leak").await,
        mine: card(bb.id, BOB, "mine").await,
        note_a: note(ba.id, "a").await,
        note_b: note(bb.id, "b").await,
        ba,
        bb,
    }
}

/// An actor-scoped call that reaches a child without its parent is a loud `500` naming the way
/// in, never data and never a quiet `404`.
fn refused<T: std::fmt::Debug>(what: &str, got: Result<T>) {
    match got {
        Err(e) => {
            assert_eq!(e.status_code(), 500, "{what}: {e}");
            assert!(
                e.to_string().contains("under::<PcBoard>"),
                "{what} must name `under`: {e}"
            );
        }
        Ok(v) => panic!("{what} reached a child without its parent: {v:?}"),
    }
}

fn is_404<T: std::fmt::Debug>(what: &str, got: Result<T>) {
    match got {
        Err(e) => assert_eq!(e.status_code(), 404, "{what}: {e}"),
        Ok(v) => panic!("{what}: expected a 404, got {v:?}"),
    }
}

/// Metadata and stamping: the key is never castable, a child under its parent is created with it.
pub async fn case_stamp_and_never_castable(repo: &Repo) {
    assert_eq!(PcCard::parent_field(), Some("pc_board_id"));
    assert_eq!(PcBoard::parent_field(), None);
    assert_eq!(PcCard::RUSH_PARENT.unwrap().parent, "PcBoard");
    assert!(!PcCard::permitted().contains(&"pc_board_id"));
    assert!(PcCard::permitted().contains(&"title"));
    let w = world(repo).await;
    let link = PcCard::RUSH_PARENT.unwrap();

    // load_parent honors the parent's read scope; someone else's parent, a missing one and
    // garbage are the same 404.
    let fk = (link.load)(repo, &w.alice, &w.ba.id.to_string())
        .await
        .unwrap();
    assert_eq!(fk, Value::from(w.ba.id));
    for raw in [
        w.bb.id.to_string(),
        Uuid::now_v7().to_string(),
        "nope".to_string(),
    ] {
        let err = (link.load)(repo, &w.alice, &raw).await.unwrap_err();
        assert_eq!(err.status_code(), 404, "{raw}: {err}");
    }
    let err = (link.load)(repo, &Actor::Anonymous, &w.ba.id.to_string())
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404, "{err}");

    // A submitted parent key is ignored on create (the handle stamps it) and on update.
    let under = repo
        .as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    let card = under
        .create::<PcCard>(&params(&[
            ("title", "t1"),
            ("code", &Uuid::new_v4().to_string()),
            ("pc_board_id", &w.bb.id.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(
        card.pc_board_id, w.ba.id,
        "the stamped key wins over the input"
    );
    assert_eq!(card.writer_id, ALICE);
    let updated = under
        .update::<PcCard>(
            card.id,
            &params(&[("title", "t2"), ("pc_board_id", &w.bb.id.to_string())]),
        )
        .await
        .unwrap();
    assert_eq!(updated.title, "t2");
    assert_eq!(updated.pc_board_id, w.ba.id, "update cannot move a child");
    // No parent key, no row (the plain repo has no handle to stamp it).
    assert!(
        repo.create_with::<PcCard>(
            PcCard::changeset(&params(&[("title", "x"), ("code", "c-x")]))
                .put(PcCard::WRITER_ID, ALICE)
        )
        .await
        .is_err()
    );
}

/// `under` reads the parent through the actor's scope, up the chain too.
pub async fn case_under_hidden_parent_is_not_found(repo: &Repo) {
    let w = world(repo).await;
    is_404(
        "bob under alice's board",
        repo.as_actor(w.bob).under::<PcBoard>(w.ba.id).await,
    );
    is_404(
        "a missing board",
        repo.as_actor(w.bob).under::<PcBoard>(Uuid::now_v7()).await,
    );
    is_404(
        "an anonymous actor",
        repo.as_actor(Actor::Anonymous)
            .under::<PcBoard>(w.bb.id)
            .await,
    );
    repo.as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    repo.as_actor(Actor::System)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
}

/// Every actor-scoped path to a child **without** `under` is refused loudly (the parent check
/// lives in the data layer), for an actor-aware child and a plain one; `System` and the trusted
/// repo stay unrestricted.
pub async fn case_direct_actor_access_is_refused(repo: &Repo) {
    let w = world(repo).await;
    let bob = repo.as_actor(w.bob);
    let (id, nid) = (w.leak.id, w.note_a.id);
    refused("fetch", bob.fetch::<PcCard>(id).await);
    refused("fetch_or_404", bob.fetch_or_404::<PcCard>(id).await);
    refused("list", bob.list::<PcCard>().await);
    refused("count", bob.count::<PcCard>().await);
    refused("query", bob.query::<PcCard>().map(|_| ()));
    refused("read_filter_node", bob.read_filter_node::<PcCard>());
    refused("owner_filter_node", bob.owner_filter_node::<PcCard>());
    refused(
        "find_by",
        bob.find_by_column::<PcCard>("code", &w.leak.code).await,
    );
    refused(
        "update",
        bob.update::<PcCard>(id, &params(&[("title", "hijack")]))
            .await,
    );
    refused(
        "update_with",
        bob.update_with::<PcCard>(id, Changeset::new().put(PcCard::TITLE, "hijack"))
            .await,
    );
    refused("destroy", bob.destroy::<PcCard>(id).await);
    refused("restore", bob.restore::<PcCard>(id).await);
    refused("purge", bob.purge::<PcCard>(id).await);
    refused(
        "create",
        bob.create::<PcCard>(&params(&[("title", "x"), ("code", "c1")]))
            .await,
    );
    refused(
        "create_with",
        bob.create_with::<PcCard>(Changeset::new().put(PcCard::TITLE, "x"))
            .await,
    );
    refused("run", bob.run(PcCard::ACTION_PUBLISH, id).await);
    refused("fetch_updatable", bob.fetch_updatable::<PcCard>(id).await);
    refused("may", bob.may(onrush_orm::Action::Update, &w.leak).await);
    assert!(!bob.may_create::<PcCard>(), "no create without the parent");
    // A child that is not actor-aware is refused just the same (it used to be a bare 403).
    refused("note fetch", bob.fetch::<PcNote>(nid).await);
    refused("note list", bob.list::<PcNote>().await);
    refused(
        "note update",
        bob.update::<PcNote>(nid, &params(&[("text", "x")])).await,
    );
    refused("note destroy", bob.destroy::<PcNote>(nid).await);
    // The wrong parent's handle does not reach it either.
    let wrong = repo
        .as_actor(w.bob)
        .under::<PcBoard>(w.bb.id)
        .await
        .unwrap();
    assert!(wrong.fetch::<PcCard>(id).await.unwrap().is_none());
    // `System` and the trusted repo are exempt.
    let system = repo.as_actor(Actor::System);
    assert!(system.fetch::<PcCard>(id).await.unwrap().is_some());
    assert!(system.list::<PcCard>().await.unwrap().len() >= 2);
    assert!(repo.fetch::<PcCard>(id).await.unwrap().is_some());
    // An action's scoped transaction cannot read a child either.
    let peek = repo
        .as_actor(w.bob)
        .run(PcBoard::ACTION_PEEK, w.bb.id)
        .await;
    match peek {
        Err(e) => assert_eq!(e.status_code(), 500, "{e}"),
        Ok(_) => panic!("ctx.tx() read a parent-scoped child"),
    }
}

/// Through `under` the child is reached, and only this parent's.
pub async fn case_reads_are_scoped_to_the_parent(repo: &Repo) {
    let w = world(repo).await;
    let ua = repo
        .as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    let own = ua
        .create::<PcCard>(&params(&[
            ("title", "mine"),
            ("code", &Uuid::new_v4().to_string()),
        ]))
        .await
        .unwrap();
    // Alice's own rule: the leak card is bob's, so alice sees only her card under her board.
    let listed = ua.list::<PcCard>().await.unwrap();
    assert_eq!(
        listed.iter().map(|c| c.id).collect::<Vec<_>>(),
        vec![own.id]
    );
    assert_eq!(ua.count::<PcCard>().await.unwrap(), 1);
    assert_eq!(ua.query::<PcCard>().unwrap().all().await.unwrap().len(), 1);
    assert!(ua.fetch::<PcCard>(own.id).await.unwrap().is_some());
    assert!(
        ua.find_by_column::<PcCard>("code", &own.code)
            .await
            .unwrap()
            .is_some()
    );
    // Another parent's child (bob's own card under bob's board) is not alice's to read.
    assert!(ua.fetch::<PcCard>(w.mine.id).await.unwrap().is_none());
    is_404(
        "another parent's child",
        ua.fetch_or_404::<PcCard>(w.mine.id).await,
    );
    assert!(
        ua.find_by_column::<PcCard>("code", &w.mine.code)
            .await
            .unwrap()
            .is_none()
    );
    // Bob under his own board: his card there; the leak (bob's, under alice's board) is out of
    // reach of the handle, which is the point: the owner rule alone would have shown it.
    let ub = repo
        .as_actor(w.bob)
        .under::<PcBoard>(w.bb.id)
        .await
        .unwrap();
    let ids: Vec<Uuid> = ub
        .list::<PcCard>()
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(ids, vec![w.mine.id]);
    assert!(ub.fetch::<PcCard>(w.leak.id).await.unwrap().is_none());
    assert!(
        ub.find_by_column::<PcCard>("code", &w.leak.code)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(ub.count::<PcCard>().await.unwrap(), 1);
    // Filters, bulk writes and aggregates carry the key: they cannot be widened.
    let touched = ub
        .query::<PcCard>()
        .unwrap()
        .update_all(Changeset::new().put(PcCard::TITLE, "bulk"))
        .await
        .unwrap();
    assert_eq!(touched, 1, "the bulk write reached only this parent's rows");
    let leak = repo.fetch::<PcCard>(w.leak.id).await.unwrap().unwrap();
    assert_eq!(leak.title, "leak");
    // `may` follows the key: a child of another parent is out of reach.
    assert!(ub.may(onrush_orm::Action::Update, &w.mine).await.unwrap());
    assert!(!ub.may(onrush_orm::Action::Update, &w.leak).await.unwrap());
    assert!(ub.may_create::<PcCard>());
}

/// Writes by key under the wrong parent are a 404 and write nothing.
pub async fn case_member_writes_under_another_parent_do_nothing(repo: &Repo) {
    let w = world(repo).await;
    let ub = repo
        .as_actor(w.bob)
        .under::<PcBoard>(w.bb.id)
        .await
        .unwrap();
    let id = w.leak.id;
    is_404(
        "update",
        ub.update::<PcCard>(id, &params(&[("title", "x")])).await,
    );
    is_404(
        "update_with",
        ub.update_with::<PcCard>(id, Changeset::new().put(PcCard::TITLE, "x"))
            .await,
    );
    assert!(!ub.destroy::<PcCard>(id).await.unwrap());
    is_404("run", ub.run(PcCard::ACTION_PUBLISH, id).await);
    is_404("fetch_updatable", ub.fetch_updatable::<PcCard>(id).await);
    assert!(!ub.restore::<PcCard>(id).await.unwrap());
    assert!(!ub.purge::<PcCard>(id).await.unwrap());
    let still = repo.fetch::<PcCard>(id).await.unwrap().unwrap();
    assert_eq!((still.title.as_str(), still.published), ("leak", false));
    assert_eq!(still.pc_board_id, w.ba.id);
}

/// The key match is made on the stored row inside the write's transaction, not once when the
/// handle was made: a child moved to another parent after `under(..)` is out of reach of the stale
/// handle for every write, and nothing is written.
pub async fn case_the_key_match_is_in_the_write_itself(repo: &Repo) {
    let w = world(repo).await;
    let ua = repo
        .as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    let other = repo
        .as_actor(w.alice)
        .create::<PcBoard>(&params(&[("name", "second")]))
        .await
        .unwrap();
    let mk = || async {
        ua.create::<PcCard>(&params(&[
            ("title", "m"),
            ("code", &Uuid::new_v4().to_string()),
        ]))
        .await
        .unwrap()
    };
    let (c_up, c_del, c_run, c_trash) = (mk().await, mk().await, mk().await, mk().await);
    // Trash one so restore/purge have something to reach, then move all four away.
    assert!(ua.destroy::<PcCard>(c_trash.id).await.unwrap());
    for c in [&c_up, &c_del, &c_run, &c_trash] {
        // `with_trashed` so the trashed one moves too.
        let moved = repo
            .query::<PcCard>()
            .with_trashed()
            .filter(PcCard::ID.eq(c.id))
            .update_all(Changeset::new().put(PcCard::PC_BOARD_ID, other.id))
            .await
            .unwrap();
        assert_eq!(moved, 1);
    }
    // The stale handle: every write is a no-op 404 / false.
    is_404(
        "stale update",
        ua.update::<PcCard>(c_up.id, &params(&[("title", "late")]))
            .await,
    );
    is_404(
        "stale update_with",
        ua.update_with::<PcCard>(c_up.id, Changeset::new().put(PcCard::TITLE, "late"))
            .await,
    );
    assert!(
        !ua.destroy::<PcCard>(c_del.id).await.unwrap(),
        "stale destroy"
    );
    is_404("stale run", ua.run(PcCard::ACTION_PUBLISH, c_run.id).await);
    assert!(
        !ua.restore::<PcCard>(c_trash.id).await.unwrap(),
        "stale restore"
    );
    assert!(
        !ua.purge::<PcCard>(c_trash.id).await.unwrap(),
        "stale purge"
    );
    // `may` judges the record it is handed (UX): the row as it is stored now is not this parent's.
    let now = repo.fetch::<PcCard>(c_up.id).await.unwrap().unwrap();
    assert!(
        !ua.may(onrush_orm::Action::Update, &now).await.unwrap(),
        "moved row"
    );
    let after = repo.fetch::<PcCard>(c_up.id).await.unwrap().unwrap();
    assert_eq!((after.title.as_str(), after.pc_board_id), ("m", other.id));
    assert!(repo.fetch::<PcCard>(c_del.id).await.unwrap().is_some());
    assert!(
        !repo
            .fetch::<PcCard>(c_run.id)
            .await
            .unwrap()
            .unwrap()
            .published
    );
    // ... the trashed one is still trashed and still there.
    assert!(repo.fetch::<PcCard>(c_trash.id).await.unwrap().is_none());
    assert!(
        repo.query::<PcCard>()
            .with_trashed()
            .filter(PcCard::ID.eq(c_trash.id))
            .first()
            .await
            .unwrap()
            .is_some()
    );
}

/// Create stamps the key; no write may change it.
pub async fn case_the_key_is_stamped_and_cannot_be_moved(repo: &Repo) {
    let w = world(repo).await;
    let ua = repo
        .as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    // A changeset that puts another parent: refused. The same parent: fine.
    let forged = ua
        .create_with::<PcCard>(
            PcCard::changeset(&params(&[("title", "f"), ("code", "forged")]))
                .put(PcCard::PC_BOARD_ID, w.bb.id),
        )
        .await;
    assert_eq!(forged.unwrap_err().status_code(), 403);
    let same = ua
        .create_with::<PcCard>(
            PcCard::changeset(&params(&[
                ("title", "f"),
                ("code", &Uuid::new_v4().to_string()),
            ]))
            .put(PcCard::PC_BOARD_ID, w.ba.id),
        )
        .await
        .unwrap();
    assert_eq!(same.pc_board_id, w.ba.id);
    // No write moves a child: update_with, an action, and the trusted-under System handle.
    let moved = ua
        .update_with::<PcCard>(same.id, Changeset::new().put(PcCard::PC_BOARD_ID, w.bb.id))
        .await;
    assert_eq!(moved.unwrap_err().status_code(), 403);
    let action = ua.run(PcCard::ACTION_REPARENT, same.id).await;
    assert_eq!(action.unwrap_err().status_code(), 403);
    let sys = repo
        .as_actor(Actor::System)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    let moved = sys
        .update_with::<PcCard>(same.id, Changeset::new().put(PcCard::PC_BOARD_ID, w.bb.id))
        .await;
    assert_eq!(moved.unwrap_err().status_code(), 403);
    // Nor a bulk write through the handle's query (actor-aware child, plain child, System).
    for bulk in [
        ua.query::<PcCard>()
            .unwrap()
            .update_all(Changeset::new().put(PcCard::PC_BOARD_ID, w.bb.id))
            .await,
        ua.query::<PcNote>()
            .unwrap()
            .update_all(Changeset::new().put(PcNote::PC_BOARD_ID, w.bb.id))
            .await,
        sys.query::<PcCard>()
            .unwrap()
            .update_all_skipping_hook(Changeset::new().put(PcCard::PC_BOARD_ID, w.bb.id))
            .await,
    ] {
        assert_eq!(bulk.unwrap_err().status_code(), 403);
    }
    assert_eq!(
        repo.fetch::<PcNote>(w.note_a.id)
            .await
            .unwrap()
            .unwrap()
            .pc_board_id,
        w.ba.id
    );
    assert_eq!(
        repo.fetch::<PcCard>(same.id)
            .await
            .unwrap()
            .unwrap()
            .pc_board_id,
        w.ba.id
    );
}

/// Typed actions, `may`, restore and purge through the handle.
pub async fn case_actions_restore_purge_and_may_under_the_parent(repo: &Repo) {
    let w = world(repo).await;
    let ua = repo
        .as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    let card = ua
        .create::<PcCard>(&params(&[
            ("title", "c"),
            ("code", &Uuid::new_v4().to_string()),
        ]))
        .await
        .unwrap();
    assert!(
        ua.may(onrush_orm::Action::Custom("publish"), &card)
            .await
            .unwrap()
    );
    assert!(
        ua.run(PcCard::ACTION_PUBLISH, card.id)
            .await
            .unwrap()
            .published
    );
    assert!(ua.destroy::<PcCard>(card.id).await.unwrap());
    assert!(ua.fetch::<PcCard>(card.id).await.unwrap().is_none());
    assert!(ua.restore::<PcCard>(card.id).await.unwrap());
    assert!(ua.fetch::<PcCard>(card.id).await.unwrap().is_some());
    assert!(ua.destroy::<PcCard>(card.id).await.unwrap());
    assert!(ua.purge::<PcCard>(card.id).await.unwrap());
    assert!(repo.fetch::<PcCard>(card.id).await.unwrap().is_none());
    // The owner rule still applies under the parent: alice cannot touch bob's card even when
    // it sits under her own board.
    let bobs = repo
        .as_actor(Actor::System)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap()
        .create_with::<PcCard>(
            PcCard::changeset(&params(&[
                ("title", "b"),
                ("code", &Uuid::new_v4().to_string()),
            ]))
            .put(PcCard::WRITER_ID, BOB),
        )
        .await
        .unwrap();
    assert!(ua.fetch::<PcCard>(bobs.id).await.unwrap().is_none());
    assert!(!ua.destroy::<PcCard>(bobs.id).await.unwrap());
    is_404("owner rule", ua.run(PcCard::ACTION_PUBLISH, bobs.id).await);
}

/// A child that is not actor-aware is as open as its readable parent, and no more.
pub async fn case_plain_child_is_as_open_as_its_parent(repo: &Repo) {
    let w = world(repo).await;
    let ua = repo
        .as_actor(w.alice)
        .under::<PcBoard>(w.ba.id)
        .await
        .unwrap();
    assert_eq!(ua.list::<PcNote>().await.unwrap().len(), 1);
    assert!(ua.fetch::<PcNote>(w.note_a.id).await.unwrap().is_some());
    assert!(ua.fetch::<PcNote>(w.note_b.id).await.unwrap().is_none());
    let made = ua
        .create::<PcNote>(&params(&[("text", "n")]))
        .await
        .unwrap();
    assert_eq!(made.pc_board_id, w.ba.id);
    let renamed = ua
        .update::<PcNote>(made.id, &params(&[("text", "n2")]))
        .await
        .unwrap();
    assert_eq!(renamed.text, "n2");
    is_404(
        "another parent's note",
        ua.update::<PcNote>(w.note_b.id, &params(&[("text", "x")]))
            .await,
    );
    assert!(!ua.destroy::<PcNote>(w.note_b.id).await.unwrap());
    assert_eq!(
        ua.update_with::<PcNote>(made.id, Changeset::new().put(PcNote::PC_BOARD_ID, w.bb.id))
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert!(ua.destroy::<PcNote>(made.id).await.unwrap());
    assert!(ua.may(onrush_orm::Action::Update, &w.note_a).await.unwrap());
    assert!(!ua.may(onrush_orm::Action::Update, &w.note_b).await.unwrap());
    // Bob cannot get under alice's board at all, so alice's notes are out of his reach.
    is_404(
        "bob under alice's board",
        repo.as_actor(w.bob).under::<PcBoard>(w.ba.id).await,
    );
    // The check is the parent's: for a plain child the key match is still in the data layer.
    let bq = repo
        .as_actor(w.bob)
        .under::<PcBoard>(w.bb.id)
        .await
        .unwrap();
    assert!(bq.fetch::<PcNote>(w.note_a.id).await.unwrap().is_none());
}

/// The `#[policy]` branches of every write and read match the key too: a tag bob owns under
/// alice's board is out of reach of his own board's handle, before and after a move.
pub async fn case_policy_child_is_matched_in_the_write(repo: &Repo) {
    let w = world(repo).await;
    let tag = |board: Uuid, label: &'static str| async move {
        repo.as_actor(Actor::System)
            .under::<PcBoard>(board)
            .await
            .unwrap()
            .create_with::<PcTag>(
                PcTag::changeset(&params(&[("label", label)])).put(PcTag::WRITER_ID, BOB),
            )
            .await
            .unwrap()
    };
    let leak = tag(w.ba.id, "leak").await;
    let mine = tag(w.bb.id, "mine").await;
    let ub = repo
        .as_actor(w.bob)
        .under::<PcBoard>(w.bb.id)
        .await
        .unwrap();
    refused("direct", repo.as_actor(w.bob).fetch::<PcTag>(mine.id).await);
    assert!(ub.fetch::<PcTag>(mine.id).await.unwrap().is_some());
    assert!(ub.fetch::<PcTag>(leak.id).await.unwrap().is_none());
    assert_eq!(ub.list::<PcTag>().await.unwrap().len(), 1);
    is_404(
        "fetch_updatable",
        ub.fetch_updatable::<PcTag>(leak.id).await,
    );
    is_404(
        "update",
        ub.update::<PcTag>(leak.id, &params(&[("label", "x")]))
            .await,
    );
    is_404("run", ub.run(PcTag::ACTION_SHOUT, leak.id).await);
    assert!(!ub.destroy::<PcTag>(leak.id).await.unwrap());
    assert!(!ub.may(onrush_orm::Action::Update, &leak).await.unwrap());
    // Under the right parent the policy decides as usual.
    ub.update::<PcTag>(mine.id, &params(&[("label", "ok")]))
        .await
        .unwrap();
    // A stale handle: the tag moved away after `under`.
    let other = repo
        .as_actor(w.bob)
        .create::<PcBoard>(&params(&[("name", "bob's second")]))
        .await
        .unwrap();
    repo.query::<PcTag>()
        .filter(PcTag::ID.eq(mine.id))
        .update_all(Changeset::new().put(PcTag::PC_BOARD_ID, other.id))
        .await
        .unwrap();
    is_404(
        "stale update",
        ub.update_with::<PcTag>(mine.id, Changeset::new().put(PcTag::LABEL, "late"))
            .await,
    );
    is_404("stale run", ub.run(PcTag::ACTION_SHOUT, mine.id).await);
    is_404(
        "stale fetch_updatable",
        ub.fetch_updatable::<PcTag>(mine.id).await,
    );
    assert!(
        !ub.destroy::<PcTag>(mine.id).await.unwrap(),
        "stale destroy"
    );
    let still = repo.fetch::<PcTag>(leak.id).await.unwrap().unwrap();
    assert_eq!(still.label, "leak");
    let moved = repo.fetch::<PcTag>(mine.id).await.unwrap().unwrap();
    assert_eq!((moved.label.as_str(), moved.pc_board_id), ("ok", other.id));
}

/// Run every case on one database (the PostgreSQL lane).
pub async fn exercise(repo: &Repo) {
    case_stamp_and_never_castable(repo).await;
    case_under_hidden_parent_is_not_found(repo).await;
    case_direct_actor_access_is_refused(repo).await;
    case_reads_are_scoped_to_the_parent(repo).await;
    case_member_writes_under_another_parent_do_nothing(repo).await;
    case_the_key_match_is_in_the_write_itself(repo).await;
    case_the_key_is_stamped_and_cannot_be_moved(repo).await;
    case_actions_restore_purge_and_may_under_the_parent(repo).await;
    case_plain_child_is_as_open_as_its_parent(repo).await;
    case_policy_child_is_matched_in_the_write(repo).await;
}

/// A fresh in-memory repo with the three models.
pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register::<PcBoard>()
        .register::<PcCard>()
        .register::<PcNote>()
        .register::<PcTag>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}
