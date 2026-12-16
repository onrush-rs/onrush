//! Declared policies (`#[policy]` in `#[onrush::actions]`): an adversarial matrix of
//! actor kinds x operations x policy shapes, on SQLite in memory.
//!
//! Actors: `anon` (Anonymous), `owner` (user 1), `other` (user 2), `system`.
//! Policy shapes: the derived owner default (`Note`), a custom read filter (`Doc`), custom write
//! filters incl. create (`Ticket`), and per-record `Access` fns (`Vault`).

use std::collections::BTreeMap;

use onrush_core::Error;
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, ActionContext, Actions, Actor, Changeset, Filter, Repo, Resource, Result, SortDir,
    actions, toasty,
};

// --- default owner policy: no #[policy] at all --------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "pol_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[unique]
    slug: String,
    views: i64,
    #[rush(actor)]
    author_id: i64,
}

// --- custom read filter: the owner's rows and every published one --------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "pol_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[unique]
    slug: String,
    views: i64,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[actions]
impl Doc {
    /// Everyone may read published documents, owners also their drafts. (A read policy that
    /// forgot `owned_by` would hide the owner's own drafts, one that forgot the `published`
    /// term would hide the public ones.)
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor).or(Doc::PUBLISHED.eq(true))
    }

    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }
}

// --- custom write filters + a create check ------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "pol_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(min = 0)]
    priority: i64,
    #[rush(readonly)]
    locked: bool,
    #[rush(readonly)]
    open: bool,
    #[rush(readonly)]
    shared: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Ticket {
    /// Owners, and everyone for shared tickets.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Ticket> {
        Filter::owned_by(actor).or(Ticket::SHARED.eq(true))
    }

    /// A locked ticket cannot be edited, not even by its owner.
    #[policy(update)]
    fn editable(actor: &Actor) -> Filter<Ticket> {
        Filter::owned_by(actor).and(Ticket::LOCKED.eq(false))
    }

    #[policy(destroy)]
    fn removable(actor: &Actor) -> Filter<Ticket> {
        Filter::owned_by(actor).and(Ticket::LOCKED.eq(false))
    }

    /// Anyone who can read an open ticket may close it (not only its owner).
    #[policy(action = close)]
    fn closable(_actor: &Actor) -> Filter<Ticket> {
        Ticket::OPEN.eq(true)
    }

    /// An inserted ticket must not claim a priority above 5.
    #[policy(create)]
    fn creatable(_actor: &Actor) -> Filter<Ticket> {
        Ticket::PRIORITY.le(5)
    }

    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::OPEN, false))
    }

    /// No action policy: falls back to the `update` rule.
    #[action]
    fn bump(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::PRIORITY, self.priority + 1))
    }

    /// Reads another ticket through the scoped transaction (`ctx.tx()`).
    #[action]
    async fn peek(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let seen = ctx.tx().await.count::<Ticket>().await?;
        Ok(Changeset::new().put(Ticket::PRIORITY, seen as i64))
    }

    /// Reads through the unscoped transaction, for contrast.
    #[action]
    async fn peek_all(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let seen = ctx.unscoped_tx().await.count::<Ticket>().await?;
        Ok(Changeset::new().put(Ticket::PRIORITY, seen as i64))
    }
}

// --- per-record Access fns ------------------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "pol_vaults"]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    frozen: bool,
    #[rush(readonly)]
    secret: bool,
    #[rush(readonly)]
    shared: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Vault {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Vault> {
        Filter::owned_by(actor).or(Vault::SHARED.eq(true))
    }

    #[policy(update)]
    fn may_update(actor: &Actor, vault: &Vault) -> Access {
        let owner = actor.user_any_id() == Some(vault.author_id.into());
        if vault.secret && !owner {
            Access::deny_as_not_found()
        } else if owner && !vault.frozen {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    #[policy(destroy)]
    fn may_destroy(actor: &Actor, vault: &Vault) -> Access {
        (actor.user_any_id() == Some(vault.author_id.into())).into()
    }

    #[policy(action = seal)]
    fn may_seal(actor: &Actor, vault: &Vault) -> Access {
        if actor.user_any_id() == Some(vault.author_id.into()) {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    #[action]
    fn seal(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Vault::FROZEN, true))
    }
}

// --- no owner column: policies are the only rule ---------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "pol_boards"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    public: bool,
    #[rush(readonly)]
    editors_only: bool,
}

#[actions]
impl Board {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<Board> {
        if actor.is_authenticated() {
            Filter::always()
        } else {
            Board::PUBLIC.eq(true)
        }
    }

    #[policy(update)]
    fn editable(actor: &Actor) -> Filter<Board> {
        if actor.user_any_id() == Some(1_i64.into()) {
            Board::EDITORS_ONLY
                .eq(true)
                .or(Board::EDITORS_ONLY.eq(false))
        } else {
            Filter::never()
        }
    }
}

// --- helpers --------------------------------------------------------------------------------

const ANON: Actor = Actor::Anonymous;
const SYSTEM: Actor = Actor::System;

fn owner() -> Actor {
    Actor::user(1)
}
fn other() -> Actor {
    Actor::user(2)
}

fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Serializes the tests when they share one PostgreSQL database (`TEST_DATABASE_URL`).
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// SQLite in memory by default (one database per test); the `TEST_DATABASE_URL` database when
/// set (built with `--features postgres`), emptied first.
async fn setup() -> (Repo, tokio::sync::MutexGuard<'static, ()>) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Doc>()
        .register::<Ticket>()
        .register::<Vault>()
        .register::<Board>()
        .connect(&url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.query::<Note>().purge_all().await.unwrap();
    repo.query::<Doc>().purge_all().await.unwrap();
    repo.query::<Ticket>().purge_all().await.unwrap();
    repo.query::<Vault>().purge_all().await.unwrap();
    repo.query::<Board>().purge_all().await.unwrap();
    (repo, guard)
}

fn status<T: std::fmt::Debug>(r: Result<T>) -> u16 {
    match r {
        Ok(_) => 200,
        Err(e) => e.status_code(),
    }
}

async fn note(repo: &Repo, by: i64, slug: &str) -> Note {
    repo.as_actor(Actor::user(by))
        .create::<Note>(&args(&[("title", "t"), ("slug", slug), ("views", "3")]))
        .await
        .unwrap()
}

/// A doc written by `by`; `published` set through the trusted path.
async fn doc(repo: &Repo, by: i64, slug: &str, published: bool) -> Doc {
    let d = repo
        .as_actor(Actor::user(by))
        .create::<Doc>(&args(&[("title", "d"), ("slug", slug), ("views", "10")]))
        .await
        .unwrap();
    if published {
        repo.run(Doc::ACTION_PUBLISH, d.id).await.unwrap()
    } else {
        d
    }
}

async fn ticket(repo: &Repo, by: i64, title: &str, flags: &[&str]) -> Ticket {
    let mut cs = Changeset::new()
        .put(Ticket::TITLE, title)
        .put(Ticket::PRIORITY, 1_i64)
        .put(Ticket::AUTHOR_ID, by);
    for (handle, flag) in [
        (Ticket::LOCKED, "locked"),
        (Ticket::OPEN, "open"),
        (Ticket::SHARED, "shared"),
    ] {
        cs = cs.put(handle, flags.contains(&flag));
    }
    repo.create_with::<Ticket>(cs).await.unwrap()
}

async fn vault(repo: &Repo, by: i64, name: &str, flags: &[&str]) -> Vault {
    let mut cs = Changeset::new()
        .put(Vault::NAME, name)
        .put(Vault::AUTHOR_ID, by);
    for (handle, flag) in [
        (Vault::FROZEN, "frozen"),
        (Vault::SECRET, "secret"),
        (Vault::SHARED, "shared"),
    ] {
        cs = cs.put(handle, flags.contains(&flag));
    }
    repo.create_with::<Vault>(cs).await.unwrap()
}

// =============================================================================================
// default owner policy (no #[policy]): today's rule, unchanged
// =============================================================================================

#[tokio::test]
async fn default_owner_matrix() {
    let (repo, _guard) = setup().await;
    let n = note(&repo, 1, "mine").await;
    note(&repo, 2, "theirs").await;

    // reads: (list, count) by actor -> rows seen; anonymous is 401 (unauthenticated)
    for (actor, rows) in [(owner(), 1), (other(), 1), (SYSTEM, 2)] {
        let me = repo.as_actor(actor);
        assert_eq!(me.list::<Note>().await.unwrap().len(), rows, "{actor:?}");
        assert_eq!(me.count::<Note>().await.unwrap(), rows as u64, "{actor:?}");
        assert_eq!(
            me.query::<Note>().unwrap().all().await.unwrap().len(),
            rows,
            "{actor:?}"
        );
        assert_eq!(
            me.query::<Note>()
                .unwrap()
                .filter(Note::VIEWS.ge(0))
                .sum(Note::VIEWS)
                .await
                .unwrap(),
            Some(3 * rows as i64),
            "{actor:?}"
        );
    }
    let anon = repo.as_actor(ANON);
    assert_eq!(status(anon.list::<Note>().await), 401);
    assert_eq!(status(anon.count::<Note>().await), 401);
    assert_eq!(status(anon.query::<Note>().map(|_| ())), 401);

    // fetch / find_by: only the owner (and System) see the row; the rest are hidden
    for (actor, sees) in [
        (owner(), true),
        (other(), false),
        (ANON, false),
        (SYSTEM, true),
    ] {
        let me = repo.as_actor(actor);
        assert_eq!(
            me.fetch::<Note>(n.id).await.unwrap().is_some(),
            sees,
            "{actor:?}"
        );
        assert_eq!(
            me.find_by(Note::SLUG, "mine").await.unwrap().is_some(),
            sees,
            "{actor:?}"
        );
    }

    // writes: hidden is 404 / Ok(false)
    for actor in [other(), ANON] {
        let me = repo.as_actor(actor);
        assert_eq!(
            status(me.update::<Note>(n.id, &args(&[("title", "x")])).await),
            404
        );
        assert!(!me.destroy::<Note>(n.id).await.unwrap(), "{actor:?}");
    }
    assert_eq!(
        status(
            repo.as_actor(owner())
                .update::<Note>(n.id, &args(&[("title", "x")]))
                .await
        ),
        200
    );
    // create: anonymous is a 401
    assert_eq!(
        status(
            repo.as_actor(ANON)
                .create::<Note>(&args(&[("title", "t"), ("slug", "z")]))
                .await
        ),
        401
    );
    assert!(repo.as_actor(owner()).destroy::<Note>(n.id).await.unwrap());
}

// =============================================================================================
// custom read filter
// =============================================================================================

#[tokio::test]
async fn custom_read_matrix() {
    let (repo, _guard) = setup().await;
    let draft = doc(&repo, 1, "draft", false).await;
    let public = doc(&repo, 1, "public", true).await;
    let theirs = doc(&repo, 2, "theirs", false).await;

    // (actor, visible slugs)
    let cases: [(Actor, &[&str]); 4] = [
        (owner(), &["draft", "public"]),
        (other(), &["public", "theirs"]),
        (ANON, &["public"]),
        (SYSTEM, &["draft", "public", "theirs"]),
    ];
    for (actor, want) in cases {
        let me = repo.as_actor(actor);
        let mut got: Vec<String> = me
            .list::<Doc>()
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.slug)
            .collect();
        got.sort();
        assert_eq!(got, want, "list {actor:?}");
        assert_eq!(
            me.count::<Doc>().await.unwrap(),
            want.len() as u64,
            "count {actor:?}"
        );
        // query + filter: the filter narrows, never widens
        let mut got: Vec<String> = me
            .query::<Doc>()
            .unwrap()
            .filter(Doc::VIEWS.eq(10))
            .order_by(Doc::SLUG, SortDir::Asc)
            .all()
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.slug)
            .collect();
        got.sort();
        assert_eq!(got, want, "query {actor:?}");
        // an aggregate sees only the visible rows
        assert_eq!(
            me.query::<Doc>().unwrap().sum(Doc::VIEWS).await.unwrap(),
            Some(10 * want.len() as i64),
            "sum {actor:?}"
        );
        assert_eq!(
            me.query::<Doc>()
                .unwrap()
                .group_count(Doc::VIEWS)
                .await
                .unwrap(),
            vec![(10, want.len() as u64)],
            "group_count {actor:?}"
        );
        // fetch and find_by: the same scope
        for (d, slug) in [(&draft, "draft"), (&public, "public"), (&theirs, "theirs")] {
            let sees = want.contains(&slug);
            assert_eq!(
                me.fetch::<Doc>(d.id).await.unwrap().is_some(),
                sees,
                "fetch {slug} {actor:?}"
            );
            assert_eq!(
                me.find_by(Doc::SLUG, slug).await.unwrap().is_some(),
                sees,
                "find_by {slug} {actor:?}"
            );
        }
    }
}

#[tokio::test]
async fn nothing_in_the_builder_drops_the_read_policy() {
    let (repo, _guard) = setup().await;
    doc(&repo, 1, "draft", false).await;
    let gone = doc(&repo, 1, "gone", false).await;
    doc(&repo, 2, "theirs", false).await;
    repo.destroy::<Doc>(gone.id).await.unwrap(); // soft-deleted

    let other_q = || repo.as_actor(other()).query::<Doc>().unwrap();
    // `other` sees nothing of owner's drafts, with or without trashed rows / an OR filter
    assert_eq!(other_q().count().await.unwrap(), 1);
    assert_eq!(other_q().with_trashed().count().await.unwrap(), 1);
    let widened = other_q()
        .filter(
            Doc::SLUG
                .eq("draft")
                .or(Doc::SLUG.eq("gone"))
                .or(Doc::VIEWS.ge(0)),
        )
        .with_trashed()
        .all()
        .await
        .unwrap();
    assert_eq!(widened.len(), 1);
    assert_eq!(widened[0].slug, "theirs");
    // even `always()` as a user filter cannot widen the scope
    assert_eq!(
        other_q()
            .filter(Filter::always())
            .with_trashed()
            .count()
            .await
            .unwrap(),
        1
    );
    // owner with trashed sees their own trashed draft, and only theirs
    let mine = repo
        .as_actor(owner())
        .query::<Doc>()
        .unwrap()
        .with_trashed()
        .all()
        .await
        .unwrap();
    assert_eq!(mine.len(), 2);
    // pagination totals honour the scope
    let page = other_q().paginate(1, 10).await.unwrap();
    assert_eq!((page.items.len(), page.total), (1, 1));
    // aggregates too
    assert_eq!(
        other_q().with_trashed().sum(Doc::VIEWS).await.unwrap(),
        Some(10)
    );
    // never() empties it for System-free callers
    assert_eq!(other_q().filter(Filter::never()).count().await.unwrap(), 0);
}

#[tokio::test]
async fn custom_read_write_default_is_403_for_a_readable_row_and_404_for_a_hidden_one() {
    let (repo, _guard) = setup().await;
    let draft = doc(&repo, 1, "draft", false).await;
    let public = doc(&repo, 1, "public", true).await;

    // `other` cannot read the draft: the update/destroy/action are all 404
    let o = repo.as_actor(other());
    assert_eq!(
        status(o.update::<Doc>(draft.id, &args(&[("title", "x")])).await),
        404
    );
    assert!(!o.destroy::<Doc>(draft.id).await.unwrap());
    assert_eq!(status(o.run(Doc::ACTION_PUBLISH, draft.id).await), 404);
    // ... but can read the published one: the owner-default write rule refuses with a 403
    assert_eq!(
        status(o.update::<Doc>(public.id, &args(&[("title", "x")])).await),
        403
    );
    assert_eq!(status(o.destroy::<Doc>(public.id).await), 403);
    assert_eq!(status(o.run(Doc::ACTION_PUBLISH, public.id).await), 403);
    // anonymous reads published docs too and is refused the same way
    let a = repo.as_actor(ANON);
    assert_eq!(
        status(a.update::<Doc>(public.id, &args(&[("title", "x")])).await),
        403
    );
    assert_eq!(
        status(a.update::<Doc>(draft.id, &args(&[("title", "x")])).await),
        404
    );
    // the owner may
    let me = repo.as_actor(owner());
    assert_eq!(
        status(me.update::<Doc>(draft.id, &args(&[("title", "ok")])).await),
        200
    );
    assert_eq!(status(me.run(Doc::ACTION_PUBLISH, draft.id).await), 200);
    assert!(me.destroy::<Doc>(public.id).await.unwrap());
    // nothing changed behind the refusals
    assert_eq!(
        repo.fetch::<Doc>(draft.id).await.unwrap().unwrap().title,
        "ok"
    );
}

#[tokio::test]
async fn a_read_policy_is_the_only_reader_for_restore_and_purge() {
    let (repo, _guard) = setup().await;
    let d = doc(&repo, 1, "d", false).await;
    repo.destroy::<Doc>(d.id).await.unwrap();
    // `other` cannot see a trashed draft: restore/purge are Ok(false)
    let o = repo.as_actor(other());
    assert!(!o.restore::<Doc>(d.id).await.unwrap());
    assert!(!o.purge::<Doc>(d.id).await.unwrap());
    assert!(repo.as_actor(owner()).restore::<Doc>(d.id).await.unwrap());
    assert!(repo.as_actor(owner()).purge::<Doc>(d.id).await.unwrap());
}

// =============================================================================================
// custom write filters (+ create check) on a readable row
// =============================================================================================

#[tokio::test]
async fn write_filter_matrix() {
    let (repo, _guard) = setup().await;
    let open = ticket(&repo, 1, "open", &["open", "shared"]).await;
    let locked = ticket(&repo, 1, "locked", &["locked", "shared"]).await;
    let private = ticket(&repo, 1, "private", &["open"]).await;

    // update: owner on an unlocked row only; a reader who is not the owner gets a 403, a
    // reader of nothing a 404; System is not subject to policies
    for (actor, id, want) in [
        (owner(), open.id, 200),
        (owner(), locked.id, 403),
        (owner(), private.id, 200),
        (other(), open.id, 403),
        (other(), locked.id, 403),
        (other(), private.id, 404),
        (ANON, open.id, 403),
        (ANON, private.id, 404),
        (SYSTEM, locked.id, 200),
    ] {
        let got = status(
            repo.as_actor(actor)
                .update::<Ticket>(id, &args(&[("title", "renamed")]))
                .await,
        );
        assert_eq!(got, want, "update {actor:?}");
    }

    // destroy: `Ok(false)` for hidden, 403 for readable-but-refused
    assert!(
        !repo
            .as_actor(other())
            .destroy::<Ticket>(private.id)
            .await
            .unwrap()
    );
    assert_eq!(
        status(repo.as_actor(other()).destroy::<Ticket>(open.id).await),
        403
    );
    assert_eq!(
        status(repo.as_actor(owner()).destroy::<Ticket>(locked.id).await),
        403
    );
    assert!(
        repo.as_actor(owner())
            .destroy::<Ticket>(private.id)
            .await
            .unwrap()
    );
    assert!(repo.fetch::<Ticket>(locked.id).await.unwrap().is_some());

    // typed action with its own rule: any reader of an open ticket may close it
    assert_eq!(
        status(
            repo.as_actor(other())
                .run(Ticket::ACTION_CLOSE, open.id)
                .await
        ),
        200
    );
    // ... but not a closed one (rule fails) ...
    assert_eq!(
        status(
            repo.as_actor(other())
                .run(Ticket::ACTION_CLOSE, open.id)
                .await
        ),
        403
    );
    // ... and one it cannot read is a 404
    let hidden = ticket(&repo, 1, "hidden", &["open"]).await;
    assert_eq!(
        status(
            repo.as_actor(other())
                .run(Ticket::ACTION_CLOSE, hidden.id)
                .await
        ),
        404
    );

    // an action without a rule of its own falls back to the `update` rule
    assert_eq!(
        status(
            repo.as_actor(owner())
                .run(Ticket::ACTION_BUMP, hidden.id)
                .await
        ),
        200
    );
    assert_eq!(
        status(
            repo.as_actor(owner())
                .run(Ticket::ACTION_BUMP, locked.id)
                .await
        ),
        403
    );
    assert_eq!(
        status(
            repo.as_actor(other())
                .run(Ticket::ACTION_BUMP, open.id)
                .await
        ),
        403
    );
}

#[tokio::test]
async fn create_policy_is_checked_on_the_inserted_row_and_rolled_back() {
    let (repo, _guard) = setup().await;
    let me = repo.as_actor(owner());
    let cs = |title: &str, priority: i64| {
        Changeset::new()
            .put(Ticket::TITLE, title)
            .put(Ticket::PRIORITY, priority)
            .put(Ticket::LOCKED, false)
            .put(Ticket::OPEN, true)
            .put(Ticket::SHARED, false)
    };
    assert_eq!(status(me.create_with::<Ticket>(cs("ok", 5)).await), 200);
    // priority 6 / 9 break the rule: refused, and the insert did not stick
    assert_eq!(status(me.create_with::<Ticket>(cs("greedy", 6)).await), 403);
    assert_eq!(
        status(me.create_with::<Ticket>(cs("greedy2", 9)).await),
        403
    );
    let titles: Vec<String> = repo
        .list::<Ticket>()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(titles, vec!["ok".to_string()]);
    // anonymous cannot stamp an owner: 401, as before
    assert_eq!(
        status(repo.as_actor(ANON).create_with::<Ticket>(cs("x", 1)).await),
        401
    );
    // System is not subject to the create policy
    assert_eq!(
        status(
            repo.create_with::<Ticket>(cs("sys", 50).put(Ticket::AUTHOR_ID, 1_i64))
                .await
        ),
        200
    );
}

#[tokio::test]
async fn bulk_writes_carry_the_write_filter() {
    let (repo, _guard) = setup().await;
    let a = ticket(&repo, 1, "a", &["open"]).await;
    let l = ticket(&repo, 1, "l", &["locked"]).await;
    let _theirs = ticket(&repo, 2, "t", &["shared"]).await;

    let me = repo.as_actor(owner());
    // update_all: the update filter (owner and unlocked) is ANDed with the read scope
    let n = me
        .query::<Ticket>()
        .unwrap()
        .update_all(Changeset::new().put(Ticket::TITLE, "bulk"))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        repo.fetch::<Ticket>(a.id).await.unwrap().unwrap().title,
        "bulk"
    );
    assert_eq!(
        repo.fetch::<Ticket>(l.id).await.unwrap().unwrap().title,
        "l"
    );
    // destroy_all: same
    assert_eq!(
        me.query::<Ticket>().unwrap().destroy_all().await.unwrap(),
        1
    );
    assert!(repo.fetch::<Ticket>(l.id).await.unwrap().is_some());
    // another user's bulk write reaches only its own unlocked, readable row
    assert_eq!(
        repo.as_actor(other())
            .query::<Ticket>()
            .unwrap()
            .destroy_all()
            .await
            .unwrap(),
        1
    );
    assert!(repo.fetch::<Ticket>(l.id).await.unwrap().is_some());
}

// =============================================================================================
// Access fns
// =============================================================================================

#[tokio::test]
async fn access_fn_matrix() {
    let (repo, _guard) = setup().await;
    let plain = vault(&repo, 1, "plain", &["shared"]).await;
    let frozen = vault(&repo, 1, "frozen", &["shared", "frozen"]).await;
    let secret = vault(&repo, 1, "secret", &["shared", "secret"]).await;
    let private = vault(&repo, 1, "private", &[]).await;

    for (actor, id, want) in [
        (owner(), plain.id, 200),
        (owner(), frozen.id, 403),
        (owner(), secret.id, 200),
        (other(), plain.id, 403),
        (other(), frozen.id, 403),
        // readable (shared) but the Access fn answers "not found": a 404
        (other(), secret.id, 404),
        // not readable at all: a 404 before the fn runs
        (other(), private.id, 404),
        (ANON, plain.id, 403),
        (ANON, secret.id, 404),
        (SYSTEM, frozen.id, 200),
    ] {
        let got = status(
            repo.as_actor(actor)
                .update::<Vault>(id, &args(&[("name", "n")]))
                .await,
        );
        assert_eq!(got, want, "update {actor:?}");
    }
    // destroy: readable and not the owner is a 403, hidden is Ok(false)
    assert_eq!(
        status(repo.as_actor(other()).destroy::<Vault>(plain.id).await),
        403
    );
    assert!(
        !repo
            .as_actor(other())
            .destroy::<Vault>(private.id)
            .await
            .unwrap()
    );
    // the action has its own Access fn
    assert_eq!(
        status(
            repo.as_actor(other())
                .run(Vault::ACTION_SEAL, plain.id)
                .await
        ),
        403
    );
    assert_eq!(
        status(
            repo.as_actor(owner())
                .run(Vault::ACTION_SEAL, plain.id)
                .await
        ),
        200
    );
    // an Access policy cannot decide a bulk write: refused outright
    let err = repo
        .as_actor(owner())
        .query::<Vault>()
        .unwrap()
        .update_all(Changeset::new().put(Vault::NAME, "x"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert!(
        repo.as_actor(owner())
            .destroy::<Vault>(private.id)
            .await
            .unwrap()
    );
}

// =============================================================================================
// scoped transaction reads (ctx.tx())
// =============================================================================================

#[tokio::test]
async fn ctx_tx_is_scoped_and_unscoped_tx_is_not() {
    let (repo, _guard) = setup().await;
    let mine = ticket(&repo, 1, "mine", &["open"]).await;
    ticket(&repo, 2, "theirs", &["open"]).await; // not shared: hidden from owner
    ticket(&repo, 2, "public", &["shared"]).await;

    let me = repo.as_actor(owner());
    // owner reads: its own + the shared one = 2 (`peek` stores the scoped count)
    assert_eq!(
        me.run(Ticket::ACTION_PEEK, mine.id).await.unwrap().priority,
        2
    );
    // the unscoped transaction counts every ticket
    assert_eq!(
        me.run(Ticket::ACTION_PEEK_ALL, mine.id)
            .await
            .unwrap()
            .priority,
        3
    );
    // System is unscoped everywhere
    assert_eq!(
        repo.run(Ticket::ACTION_PEEK, mine.id)
            .await
            .unwrap()
            .priority,
        3
    );
}

// =============================================================================================
// helpers on Filter
// =============================================================================================

#[tokio::test]
async fn always_never_and_owned_by_lower_to_sql() {
    let (repo, _guard) = setup().await;
    note(&repo, 1, "a").await;
    note(&repo, 2, "b").await;
    assert_eq!(
        repo.query::<Note>()
            .filter(Filter::always())
            .count()
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        repo.query::<Note>()
            .filter(Filter::never())
            .count()
            .await
            .unwrap(),
        0
    );
    // inside OR / AND
    assert_eq!(
        repo.query::<Note>()
            .filter(Filter::never().or(Note::SLUG.eq("a")))
            .count()
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        repo.query::<Note>()
            .filter(Filter::always().and(Note::SLUG.eq("a")))
            .count()
            .await
            .unwrap(),
        1
    );
    // owned_by: user -> owner column; Anonymous -> never; System -> always
    let by = |actor: Actor| Filter::<Note>::owned_by(&actor);
    assert_eq!(
        repo.query::<Note>()
            .filter(by(owner()))
            .count()
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        repo.query::<Note>().filter(by(ANON)).count().await.unwrap(),
        0
    );
    assert_eq!(
        repo.query::<Note>()
            .filter(by(SYSTEM))
            .count()
            .await
            .unwrap(),
        2
    );
    // an empty any_of is still an error
    let err = repo
        .query::<Note>()
        .filter(onrush_orm::any_of(Vec::<Filter<Note>>::new()))
        .count()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
}

#[tokio::test]
async fn a_policy_resource_is_actor_aware_and_a_plain_one_is_not() {
    assert!(onrush_orm::is_actor_aware::<Doc>());
    assert!(onrush_orm::is_actor_aware::<Ticket>());
    // legacy rule untouched: no policies, owner column
    assert!(onrush_orm::is_actor_aware::<Note>());
    assert!(<Note as Resource>::rush_policies().is_none());
    assert!(<Doc as Resource>::rush_policies().is_some());
    // the typed-action registry still works next to policies
    let (repo, _guard) = setup().await;
    let d = doc(&repo, 1, "x", false).await;
    assert!(
        Doc::run_as(
            &repo,
            owner(),
            "publish",
            onrush_orm::ActionCall::new().id(d.id)
        )
        .await
        .is_ok()
    );
    let _ = Error::not_found("");
}

#[tokio::test]
async fn policies_alone_make_a_resource_without_an_owner_column_actor_aware() {
    assert!(onrush_orm::is_actor_aware::<Board>());
    assert_eq!(Board::owner_field(), None);
    let (repo, _guard) = setup().await;
    let mk = |name: &str, public: bool| {
        Changeset::new()
            .put(Board::NAME, name)
            .put(Board::PUBLIC, public)
            .put(Board::EDITORS_ONLY, false)
    };
    let open = repo.create_with::<Board>(mk("open", true)).await.unwrap();
    let closed = repo
        .create_with::<Board>(mk("closed", false))
        .await
        .unwrap();

    // reads: only the policy decides (anonymous: public ones; a user: all; System: all)
    for (actor, rows) in [(ANON, 1), (owner(), 2), (other(), 2), (SYSTEM, 2)] {
        let me = repo.as_actor(actor);
        assert_eq!(
            me.list::<Board>().await.unwrap().len(),
            rows,
            "list {actor:?}"
        );
        assert_eq!(
            me.count::<Board>().await.unwrap(),
            rows as u64,
            "count {actor:?}"
        );
    }
    assert!(
        repo.as_actor(ANON)
            .fetch::<Board>(closed.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repo.as_actor(ANON)
            .fetch::<Board>(open.id)
            .await
            .unwrap()
            .is_some()
    );
    // update: user 1 only (a readable row refused is a 403; an unreadable one a 404)
    let rename = args(&[("name", "renamed")]);
    assert_eq!(
        status(
            repo.as_actor(owner())
                .update::<Board>(open.id, &rename)
                .await
        ),
        200
    );
    assert_eq!(
        status(
            repo.as_actor(other())
                .update::<Board>(open.id, &rename)
                .await
        ),
        403
    );
    assert_eq!(
        status(
            repo.as_actor(ANON)
                .update::<Board>(closed.id, &rename)
                .await
        ),
        404
    );
    // no destroy policy and no owner: nobody but System may (a readable row: 403)
    assert_eq!(
        status(repo.as_actor(owner()).destroy::<Board>(open.id).await),
        403
    );
    assert!(
        repo.as_actor(SYSTEM)
            .destroy::<Board>(open.id)
            .await
            .unwrap()
    );
    // no create policy and no owner: refused (403), System excepted
    assert_eq!(
        status(
            repo.as_actor(owner())
                .create_with::<Board>(mk("new", true))
                .await
        ),
        403
    );
    assert_eq!(
        status(
            repo.as_actor(SYSTEM)
                .create_with::<Board>(mk("sys", true))
                .await
        ),
        200
    );
}

#[tokio::test]
async fn the_owner_rule_is_not_the_read_scope_of_a_resource_with_a_read_policy() {
    let (repo, _guard) = setup().await;
    let me = repo.as_actor(owner());
    // a resource with a read policy refuses the owner-only node, and hands out its real scope
    assert!(me.owner_filter_node::<Doc>().is_err());
    assert!(me.read_filter_node::<Doc>().is_ok());
    // one without keeps the owner node
    assert!(me.owner_filter_node::<Note>().is_ok());
    assert!(repo.as_actor(SYSTEM).read_filter_node::<Doc>().is_err());
}
