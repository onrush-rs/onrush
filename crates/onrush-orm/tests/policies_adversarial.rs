//! Validator matrix for declared policies: `Filter::always()`/`never()` composed with a row
//! whose filtered column is `NULL`, on every read and bulk path, plus the 403/404 oracle on
//! trashed and hidden rows. The policies switch at runtime (an atomic mode), so one model covers
//! every shape. SQLite in memory by default; `TEST_DATABASE_URL` (built with
//! `--features postgres`) runs the same matrix on PostgreSQL, where an un-folded empty `IN ()`
//! would be a syntax error rather than a silent answer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU8, Ordering};

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Actor, Changeset, Filter, Repo, Resource, Result, SiblingGuard, actions, all_of,
    any_of, toasty,
};

static READ: AtomicU8 = AtomicU8::new(0);
static WRITE: AtomicU8 = AtomicU8::new(0);

#[derive(Clone, toasty::Model, Resource)]
#[table = "adv_gadgets"]
struct Gadget {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[unique]
    slug: String,
    tag: Option<i64>,
    views: i64,
    grp: String,
    #[rush(actor)]
    author_id: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

fn shape(mode: u8, actor: &Actor) -> Filter<Gadget> {
    match mode {
        0 => Filter::always(),
        1 => Filter::never(),
        2 => Filter::never().or(Gadget::TAG.eq(1)),
        3 => Filter::always().and(Gadget::TAG.eq(1)),
        4 => Gadget::TAG.is_not_in(Vec::<i64>::new()),
        5 => Gadget::TAG.is_in(Vec::<i64>::new()),
        6 => Gadget::TAG.is_not_in([1]),
        7 => Filter::owned_by(actor).and(Filter::never()),
        8 => Filter::owned_by(actor).or(Filter::never()),
        9 => any_of([Filter::never(), Filter::never()]),
        10 => all_of([Filter::always(), Filter::always()]),
        11 => Filter::never().or(Filter::always()),
        12 => Gadget::TAG.ne(1),
        13 => Gadget::TAG.is_null(),
        14 => Gadget::TAG
            .is_not_in(Vec::<i64>::new())
            .and(Gadget::TAG.is_null()),
        15 => Gadget::TAG
            .is_in(Vec::<i64>::new())
            .or(Gadget::TAG.is_null()),
        _ => unreachable!(),
    }
}

#[actions]
impl Gadget {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<Gadget> {
        shape(READ.load(Ordering::SeqCst), actor)
    }

    #[policy(update)]
    fn updatable(actor: &Actor) -> Filter<Gadget> {
        shape(WRITE.load(Ordering::SeqCst), actor)
    }

    #[policy(destroy)]
    fn destroyable(actor: &Actor) -> Filter<Gadget> {
        shape(WRITE.load(Ordering::SeqCst), actor)
    }

    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Gadget::VIEWS, self.views + 1))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "adv_cogs"]
struct Cog {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    slug: String,
    tag: Option<i64>,
    grp: String,
    #[rush(actor)]
    author_id: i64,
}

fn cog_shape(mode: u8, actor: &Actor) -> Filter<Cog> {
    match mode {
        0 => Filter::always(),
        1 => Filter::never(),
        2 => Filter::never().or(Cog::TAG.eq(1)),
        3 => Filter::always().and(Cog::TAG.eq(1)),
        4 => Cog::TAG.is_not_in(Vec::<i64>::new()),
        5 => Cog::TAG.is_in(Vec::<i64>::new()),
        6 => Cog::TAG.is_not_in([1]),
        7 => Filter::owned_by(actor).and(Filter::never()),
        8 => Filter::owned_by(actor).or(Filter::never()),
        9 => any_of([Filter::never(), Filter::never()]),
        10 => all_of([Filter::always(), Filter::always()]),
        11 => Filter::never().or(Filter::always()),
        12 => Cog::TAG.ne(1),
        13 => Cog::TAG.is_null(),
        14 => Cog::TAG
            .is_not_in(Vec::<i64>::new())
            .and(Cog::TAG.is_null()),
        15 => Cog::TAG.is_in(Vec::<i64>::new()).or(Cog::TAG.is_null()),
        _ => unreachable!(),
    }
}

#[actions]
impl Cog {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<Cog> {
        cog_shape(READ.load(Ordering::SeqCst), actor)
    }
    #[policy(destroy)]
    fn destroyable(actor: &Actor) -> Filter<Cog> {
        cog_shape(WRITE.load(Ordering::SeqCst), actor)
    }
}

/// A team visible to its members: the read policy is a relation predicate over `Member`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "adv_teams"]
struct Team {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[has_many]
    members: toasty::Deferred<Vec<Member>>,
}

#[actions]
impl Team {
    #[policy(read)]
    fn mine(actor: &Actor) -> Filter<Team> {
        match actor.user_id_as::<i64>() {
            Some(uid) => Team::MEMBERS.any(Member::USER_ID.eq(uid)),
            None => Filter::never(),
        }
    }
}

/// Members are private to themselves (actor-aware): the team's policy reads them anyway.
#[derive(Clone, toasty::Model, Resource)]
#[table = "adv_members"]
struct Member {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    user_id: i64,
    #[index]
    team_id: Uuid,
    #[belongs_to(key = team_id, references = id)]
    team: toasty::Deferred<Team>,
}

/// Access-fn resource: the update rule denies (403) everything; read hides `hidden` rows.
#[derive(Clone, toasty::Model, Resource)]
#[table = "adv_lockers"]
struct Locker {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    hidden: bool,
    #[rush(actor)]
    author_id: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[actions]
impl Locker {
    #[policy(read)]
    fn readable(_actor: &Actor) -> Filter<Locker> {
        Locker::HIDDEN.eq(false)
    }
    #[policy(update)]
    fn never_update(_actor: &Actor, _l: &Locker) -> Access {
        Access::deny()
    }
    #[policy(destroy)]
    fn never_destroy(_actor: &Actor, _l: &Locker) -> Access {
        Access::deny()
    }
    #[action]
    fn poke(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Locker::NAME, "poked"))
    }
}

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn setup() -> (Repo, tokio::sync::MutexGuard<'static, ()>) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Gadget>()
        .register::<Locker>()
        .register::<Cog>()
        .register::<Team>()
        .register::<Member>()
        .connect(&url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.query::<Gadget>().purge_all().await.unwrap();
    repo.query::<Locker>().purge_all().await.unwrap();
    repo.query::<Cog>().purge_all().await.unwrap();
    repo.query::<Member>().purge_all().await.unwrap();
    repo.query::<Team>().purge_all().await.unwrap();
    (repo, guard)
}

fn status<T>(r: Result<T>) -> u16 {
    match r {
        Ok(_) => 200,
        Err(e) => e.status_code(),
    }
}

async fn gadget(repo: &Repo, by: i64, slug: &str, tag: Option<i64>) -> Gadget {
    let mut cs = Changeset::new()
        .put(Gadget::NAME, slug)
        .put(Gadget::SLUG, slug)
        .put(Gadget::VIEWS, 10_i64)
        .put(Gadget::GRP, "g")
        .put(Gadget::AUTHOR_ID, by);
    if let Some(t) = tag {
        cs = cs.put(Gadget::TAG, t);
    }
    repo.create_with::<Gadget>(cs).await.unwrap()
}

/// Rows: a (u1, NULL), b (u1, 1), c (u1, 2), d (u2, NULL). Actor u1.
fn expected(mode: u8) -> BTreeSet<&'static str> {
    let all = ["a", "b", "c", "d"];
    let pick: &[&str] = match mode {
        0 | 4 | 10 | 11 => &all,
        1 | 5 | 7 | 9 => &[],
        2 | 3 => &["b"],
        6 | 12 => &["c"],
        8 => &["a", "b", "c"],
        13..=15 => &["a", "d"],
        _ => unreachable!(),
    };
    pick.iter().copied().collect()
}

async fn seed(repo: &Repo) -> BTreeMap<&'static str, Uuid> {
    let mut ids = BTreeMap::new();
    for (slug, by, tag) in [
        ("a", 1, None),
        ("b", 1, Some(1)),
        ("c", 1, Some(2)),
        ("d", 2, None),
    ] {
        ids.insert(slug, gadget(repo, by, slug, tag).await.id);
    }
    ids
}

fn slugs(rows: &[Gadget]) -> BTreeSet<&'static str> {
    rows.iter()
        .map(|g| match g.slug.as_str() {
            "a" => "a",
            "b" => "b",
            "c" => "c",
            "d" => "d",
            other => panic!("unexpected {other}"),
        })
        .collect()
}

#[tokio::test]
async fn read_scope_null_matrix_every_read_path() {
    let (repo, _g) = setup().await;
    let ids = seed(&repo).await;
    let u1 = Actor::user(1);
    for mode in 0..=15u8 {
        READ.store(mode, Ordering::SeqCst);
        let want = expected(mode);
        let n = want.len();
        let me = repo.as_actor(u1);
        let ctx = format!("mode {mode}");
        assert_eq!(
            slugs(&me.list::<Gadget>().await.unwrap()),
            want,
            "{ctx} list"
        );
        assert_eq!(me.count::<Gadget>().await.unwrap(), n as u64, "{ctx} count");
        let q = || me.query::<Gadget>().unwrap();
        assert_eq!(slugs(&q().all().await.unwrap()), want, "{ctx} all");
        assert_eq!(q().count().await.unwrap(), n as u64, "{ctx} q.count");
        assert_eq!(
            slugs(&q().with_trashed().all().await.unwrap()),
            want,
            "{ctx} with_trashed"
        );
        let page = q().paginate(1, 2).await.unwrap();
        assert_eq!(page.total, n as u64, "{ctx} paginate total");
        assert_eq!(page.items.len(), n.min(2), "{ctx} paginate items");
        assert_eq!(
            q().sum(Gadget::VIEWS).await.unwrap(),
            (n > 0).then_some(10 * n as i64),
            "{ctx} sum"
        );
        assert_eq!(
            q().max(Gadget::VIEWS).await.unwrap(),
            (n > 0).then_some(10),
            "{ctx} max"
        );
        let groups: u64 = q()
            .group_count(Gadget::TAG)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, c)| c)
            .sum();
        assert_eq!(groups, n as u64, "{ctx} group_count");
        // An attempt to widen the scope with an OR'd always() inside the caller's filter
        // still ANDs with the scope.
        assert_eq!(
            q().filter(Filter::always().or(Gadget::TAG.is_null()))
                .count()
                .await
                .unwrap(),
            n as u64,
            "{ctx} widen"
        );
        for (slug, id) in &ids {
            let seen = me.fetch::<Gadget>(*id).await.unwrap().is_some();
            assert_eq!(seen, want.contains(slug), "{ctx} fetch {slug}");
            let found = me.find_by(Gadget::SLUG, *slug).await.unwrap();
            assert_eq!(found.is_some(), want.contains(slug), "{ctx} find_by {slug}");
        }
    }
}

#[tokio::test]
async fn bulk_writes_null_matrix() {
    let (repo, _g) = setup().await;
    let u1 = Actor::user(1);
    // Read: everything; write rule varies. Each bulk write must touch exactly the rows the
    // write rule admits (NULL rows included where SQL says so).
    READ.store(0, Ordering::SeqCst);
    for mode in 0..=15u8 {
        WRITE.store(mode, Ordering::SeqCst);
        let want = expected(mode);
        let ctx = format!("write mode {mode}");
        repo.query::<Gadget>().purge_all().await.unwrap();
        seed(&repo).await;
        let me = repo.as_actor(u1);
        let n = me
            .query::<Gadget>()
            .unwrap()
            .update_all(Changeset::new().put(Gadget::VIEWS, 99_i64))
            .await
            .unwrap();
        assert_eq!(n, want.len() as u64, "{ctx} update_all");
        let touched: BTreeSet<_> = slugs(
            &repo
                .query::<Gadget>()
                .filter(Gadget::VIEWS.eq(99))
                .all()
                .await
                .unwrap(),
        );
        assert_eq!(touched, want, "{ctx} update_all rows");
        let n = me.query::<Gadget>().unwrap().destroy_all().await.unwrap();
        assert_eq!(n, want.len() as u64, "{ctx} destroy_all");
        assert_eq!(
            repo.query::<Gadget>().count().await.unwrap(),
            4 - want.len() as u64,
            "{ctx} destroy_all left"
        );
        let n = me.query::<Gadget>().unwrap().purge_all().await.unwrap();
        assert_eq!(n, want.len() as u64, "{ctx} purge_all (trashed included)");
        // delete_unless_last (Waive) on a hard-delete twin: one row, only an admitted one.
        repo.query::<Cog>().purge_all().await.unwrap();
        let mut cogs = BTreeMap::new();
        for (slug, by, tag) in [
            ("a", 1, None),
            ("b", 1, Some(1)),
            ("c", 1, Some(2)),
            ("d", 2, None),
        ] {
            let mut cs = Changeset::new()
                .put(Cog::GRP, "g")
                .put(Cog::SLUG, slug)
                .put(Cog::AUTHOR_ID, by as i64);
            if let Some(t) = tag {
                cs = cs.put(Cog::TAG, t as i64);
            }
            cogs.insert(slug, repo.create_with::<Cog>(cs).await.unwrap().id);
        }
        for (slug, id) in &cogs {
            let n = me
                .query::<Cog>()
                .unwrap()
                .filter(Cog::ID.eq(*id))
                .delete_unless_last(SiblingGuard::Waive, "grp")
                .await
                .unwrap();
            assert_eq!(
                n == 1,
                want.contains(slug),
                "{ctx} delete_unless_last {slug}"
            );
        }
        // Require: the survivor count runs the seed raw; it must not error on a folded
        // constant and must never delete a row the rule refuses.
        repo.query::<Cog>().purge_all().await.unwrap();
        for (slug, by, tag) in [
            ("a", 1, None),
            ("b", 1, Some(1)),
            ("c", 1, Some(2)),
            ("d", 2, None),
        ] {
            let mut cs = Changeset::new()
                .put(Cog::GRP, "g")
                .put(Cog::SLUG, slug)
                .put(Cog::AUTHOR_ID, by as i64);
            if let Some(t) = tag {
                cs = cs.put(Cog::TAG, t as i64);
            }
            let id = repo.create_with::<Cog>(cs).await.unwrap().id;
            let _ = id;
        }
        let all = repo.query::<Cog>().all().await.unwrap();
        for c in &all {
            let n = me
                .query::<Cog>()
                .unwrap()
                .filter(Cog::ID.eq(c.id))
                .delete_unless_last(SiblingGuard::Require, "grp")
                .await
                .unwrap();
            if n == 1 {
                assert!(
                    want.contains(c.slug.as_str()),
                    "{ctx} Require deleted a refused row"
                );
            }
        }
    }
}

#[tokio::test]
async fn per_record_writes_null_matrix_and_403_404() {
    let (repo, _g) = setup().await;
    let u1 = Actor::user(1);
    for read in [0u8, 6, 13] {
        for write in [1u8, 4, 5, 13, 15] {
            READ.store(read, Ordering::SeqCst);
            WRITE.store(write, Ordering::SeqCst);
            repo.query::<Gadget>().purge_all().await.unwrap();
            let ids = seed(&repo).await;
            let readable = expected(read);
            let writable = expected(write);
            let me = repo.as_actor(u1);
            for (slug, id) in &ids {
                let ctx = format!("read {read} write {write} row {slug}");
                let want = if !readable.contains(slug) {
                    404
                } else if writable.contains(slug) {
                    200
                } else {
                    403
                };
                let mut p = BTreeMap::new();
                p.insert("name".to_string(), "x".to_string());
                assert_eq!(
                    status(me.update::<Gadget>(*id, &p).await),
                    want,
                    "{ctx} update"
                );
                assert_eq!(
                    status(me.run(Gadget::ACTION_TOUCH, *id).await),
                    want,
                    "{ctx} action"
                );
                let d = me.destroy::<Gadget>(*id).await;
                match want {
                    404 => assert!(!d.unwrap(), "{ctx} destroy hidden"),
                    200 => assert!(d.unwrap(), "{ctx} destroy"),
                    _ => assert_eq!(status(d), 403, "{ctx} destroy refused"),
                }
                if want == 200 {
                    // Trashed now: restore follows the update rule, purge the destroy rule,
                    // both under the read scope with trashed rows included.
                    assert!(me.restore::<Gadget>(*id).await.unwrap(), "{ctx} restore");
                    assert!(me.purge::<Gadget>(*id).await.unwrap(), "{ctx} purge");
                }
            }
        }
    }
}

#[tokio::test]
async fn trashed_rows_hidden_by_the_read_policy_are_never_403() {
    let (repo, _g) = setup().await;
    let u1 = Actor::user(1);
    // Locker: read hides `hidden`; Access fns refuse every write.
    let mk = |name: &str, hidden: bool| {
        Changeset::new()
            .put(Locker::NAME, name.to_string())
            .put(Locker::HIDDEN, hidden)
            .put(Locker::AUTHOR_ID, 1_i64)
    };
    let seen = repo.create_with::<Locker>(mk("seen", false)).await.unwrap();
    let hid = repo.create_with::<Locker>(mk("hid", true)).await.unwrap();
    assert!(repo.destroy::<Locker>(seen.id).await.unwrap());
    assert!(repo.destroy::<Locker>(hid.id).await.unwrap());
    let me = repo.as_actor(u1);
    // readable trashed row: the Access fn refuses -> 403
    assert_eq!(status(me.restore::<Locker>(seen.id).await), 403);
    assert_eq!(status(me.purge::<Locker>(seen.id).await), 403);
    // hidden trashed row: Ok(false), never 403
    assert!(!me.restore::<Locker>(hid.id).await.unwrap());
    assert!(!me.purge::<Locker>(hid.id).await.unwrap());
    // live hidden row: update/action/destroy are 404 / false, never 403
    let live_hidden = repo.create_with::<Locker>(mk("lh", true)).await.unwrap();
    let mut p = BTreeMap::new();
    p.insert("name".to_string(), "x".to_string());
    assert_eq!(status(me.update::<Locker>(live_hidden.id, &p).await), 404);
    assert_eq!(
        status(me.run(Locker::ACTION_POKE, live_hidden.id).await),
        404
    );
    assert!(!me.destroy::<Locker>(live_hidden.id).await.unwrap());
    // a missing id answers exactly like the hidden one
    let missing = Uuid::new_v4();
    assert_eq!(status(me.update::<Locker>(missing, &p).await), 404);
    assert_eq!(status(me.run(Locker::ACTION_POKE, missing).await), 404);
    assert!(!me.destroy::<Locker>(missing).await.unwrap());
    assert!(!me.restore::<Locker>(missing).await.unwrap());
    // the error messages of hidden and missing are identical
    let a = me
        .update::<Locker>(live_hidden.id, &p)
        .await
        .unwrap_err()
        .to_string();
    let b = me
        .update::<Locker>(missing, &p)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(a, b);
    // bulk over an Access policy: refused whatever the rows (no per-row oracle)
    let none = me
        .query::<Locker>()
        .unwrap()
        .filter(Locker::ID.eq(missing))
        .destroy_all()
        .await;
    assert_eq!(status(none), 403);
}

#[tokio::test]
async fn anonymous_owned_by_compositions() {
    let (repo, _g) = setup().await;
    seed(&repo).await;
    let anon = repo.as_actor(Actor::Anonymous);
    // owned_by(anon) is never(): `.or(X)` is X, `.and(X)` is nothing.
    READ.store(8, Ordering::SeqCst); // owned_by.or(never)
    assert_eq!(anon.count::<Gadget>().await.unwrap(), 0);
    READ.store(7, Ordering::SeqCst);
    assert_eq!(anon.count::<Gadget>().await.unwrap(), 0);
    READ.store(13, Ordering::SeqCst); // tag IS NULL, no owner term
    assert_eq!(anon.count::<Gadget>().await.unwrap(), 2);
    // a uuid actor against an i64 owner column folds to never, not an error
    READ.store(8, Ordering::SeqCst);
    let u = repo.as_actor(Actor::user(Uuid::new_v4()));
    assert_eq!(u.count::<Gadget>().await.unwrap(), 0);
}

#[tokio::test]
async fn a_policy_relation_predicate_scopes_the_parent_and_is_not_refused() {
    let (repo, _g) = setup().await;
    let t1 = repo
        .create_with::<Team>(Changeset::new().put(Team::NAME, "one"))
        .await
        .unwrap();
    let t2 = repo
        .create_with::<Team>(Changeset::new().put(Team::NAME, "two"))
        .await
        .unwrap();
    for (team, uid) in [(t1.id, 1_i64), (t2.id, 2)] {
        repo.create_with::<Member>(
            Changeset::new()
                .put(Member::TEAM_ID, team)
                .put(Member::USER_ID, uid),
        )
        .await
        .unwrap();
    }
    let me = repo.as_actor(Actor::user(1));
    assert_eq!(me.list::<Team>().await.unwrap().len(), 1);
    assert_eq!(me.count::<Team>().await.unwrap(), 1);
    assert!(me.fetch::<Team>(t1.id).await.unwrap().is_some());
    assert!(me.fetch::<Team>(t2.id).await.unwrap().is_none());
    assert_eq!(
        repo.as_actor(Actor::Anonymous)
            .count::<Team>()
            .await
            .unwrap(),
        0
    );
    // A caller's own predicate over the actor-aware child stays refused.
    let refused = me
        .query::<Team>()
        .unwrap()
        .filter(Team::MEMBERS.any(Member::USER_ID.eq(2)))
        .count()
        .await;
    assert_eq!(status(refused), 500);
}

#[tokio::test]
async fn a_write_policy_sees_the_pre_image_only() {
    let (repo, _g) = setup().await;
    let ids = seed(&repo).await;
    // read: tag = 1 only; update: tag = 1 only. Row b (tag 1) may be updated, and the update
    // may move it out of both scopes: the post-image is not re-checked (documented).
    READ.store(2, Ordering::SeqCst);
    WRITE.store(2, Ordering::SeqCst);
    let me = repo.as_actor(Actor::user(1));
    let mut p = BTreeMap::new();
    p.insert("tag".to_string(), "2".to_string());
    me.update::<Gadget>(ids["b"], &p).await.unwrap();
    assert!(me.fetch::<Gadget>(ids["b"]).await.unwrap().is_none());
    assert_eq!(
        repo.fetch::<Gadget>(ids["b"]).await.unwrap().unwrap().tag,
        Some(2)
    );
    READ.store(0, Ordering::SeqCst);
    WRITE.store(0, Ordering::SeqCst);
}
