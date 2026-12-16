//! `ActorRepo::may` / `may_create` answer, without writing or erroring on a refusal, what the
//! write itself would decide: the owner default, a filter-shaped `#[policy]`, an `Access`
//! `#[policy]`, and a typed action with and without a rule of its own. The answer is checked
//! against the real write wherever the write can be repeated.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, Action, Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty,
};

/// Owner default: no `#[policy]`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "may_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Note {
    /// A typed action with the owner default: an update of the row.
    #[action]
    fn bump(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::TITLE, "bumped"))
    }
}

/// Declared policies of every shape: read owned-or-published, update `Access` (owner, unless
/// locked), destroy a filter (owner), `pin` a filter (owner), `star` no rule (the update one).
#[derive(Clone, toasty::Model, Resource)]
#[table = "may_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Doc {
    #[policy(read)]
    fn readable(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor).or(Doc::PUBLISHED.eq(true))
    }

    #[policy(update)]
    fn editable(actor: &Actor, doc: &Doc) -> Access {
        if actor.user_id_as::<i64>() == Some(doc.author_id) && doc.title != "locked" {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    #[policy(destroy)]
    fn removable(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor)
    }

    #[policy(action = pin)]
    fn pinnable(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor)
    }

    #[action]
    fn pin(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::TITLE, "pinned"))
    }

    #[action]
    fn star(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::TITLE, "starred"))
    }

    // An `Access` rule that hides instead of refusing: the write answers `404`.
    #[policy(action = hide)]
    fn hideable(actor: &Actor, doc: &Doc) -> Access {
        if actor.user_id_as::<i64>() == Some(doc.author_id) {
            Access::allow()
        } else {
            Access::deny_as_not_found()
        }
    }

    #[action]
    fn hide(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::TITLE, "hidden"))
    }
}

/// A create policy runs on the inserted row: it cannot be pre-checked.
#[derive(Clone, toasty::Model, Resource)]
#[table = "may_posts"]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Post {
    #[policy(create)]
    fn creatable(actor: &Actor, post: &Post) -> Access {
        if post.title == "ok" && actor.user_any_id().is_some() {
            Access::allow()
        } else {
            Access::deny()
        }
    }
}

/// Owner default on a uuid owner column (the reverse id-kind case of `Note`).
#[derive(Clone, toasty::Model, Resource)]
#[table = "may_unotes"]
struct UNote {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(actor)]
    author_id: Uuid,
}

/// Not actor-aware at all.
#[derive(Clone, toasty::Model, Resource)]
#[table = "may_plain"]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
}

async fn doc(repo: &Repo, title: &str, published: bool, owner: i64) -> Doc {
    repo.create_with::<Doc>(
        Changeset::new()
            .put(Doc::TITLE, title.to_string())
            .put(Doc::PUBLISHED, published)
            .put(Doc::AUTHOR_ID, owner),
    )
    .await
    .unwrap()
}

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// SQLite in memory by default; `TEST_DATABASE_URL` (built with `--features postgres`) runs the
/// same checks on PostgreSQL, where the filter-policy pre-check is a real keyed query.
async fn setup() -> (Repo, tokio::sync::MutexGuard<'static, ()>) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Doc>()
        .register::<Post>()
        .register::<Plain>()
        .register::<UNote>()
        .connect(&url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.query::<Note>().purge_all().await.unwrap();
    repo.query::<Doc>().purge_all().await.unwrap();
    repo.query::<Post>().purge_all().await.unwrap();
    repo.query::<Plain>().purge_all().await.unwrap();
    repo.query::<UNote>().purge_all().await.unwrap();
    (repo, guard)
}

#[tokio::test]
async fn may_answers_each_rule_shape_the_way_the_write_does() {
    let (repo, _guard) = setup().await;
    let owner = Actor::user(1_i64);
    let other = Actor::user(2_i64);
    let anon = Actor::Anonymous;
    let wrong_kind = Actor::user(Uuid::new_v4());

    // Owner default.
    let note = repo
        .create_with::<Note>(
            Changeset::new()
                .put(Note::TITLE, "n".to_string())
                .put(Note::AUTHOR_ID, 1_i64),
        )
        .await
        .unwrap();
    for (who, name, want) in [
        (owner, "owner", true),
        (other, "other", false),
        (anon, "anonymous", false),
        (wrong_kind, "wrong kind", false),
        (Actor::System, "system", true),
    ] {
        let r = repo.as_actor(who);
        for action in [Action::Update, Action::Destroy, Action::Custom("bump")] {
            assert_eq!(
                r.may(action, &note).await.unwrap(),
                want,
                "note {name} {action:?}"
            );
        }
    }
    // ...and that is what the write does (update, repeatable).
    let params: BTreeMap<String, String> = [("title".into(), "x".into())].into();
    assert!(
        repo.as_actor(owner)
            .update::<Note>(note.id, &params)
            .await
            .is_ok()
    );
    assert!(
        repo.as_actor(other)
            .update::<Note>(note.id, &params)
            .await
            .is_err()
    );

    // Declared policies. `public` is readable by everyone and owned by 1.
    let public = doc(&repo, "public", true, 1).await;
    let locked = doc(&repo, "locked", true, 1).await;
    // (actor, row, update, destroy, pin, star)
    let table = [
        ("owner", owner, &public, true, true, true, true),
        ("other", other, &public, false, false, false, false),
        ("anonymous", anon, &public, false, false, false, false),
        // The update rule refuses a locked row; destroy and pin (filters) do not look at it, and
        // `star` takes the update rule.
        ("owner, locked", owner, &locked, false, true, true, false),
        ("system", Actor::System, &locked, true, true, true, true),
    ];
    for (name, who, row, update, destroy, pin, star) in table {
        let r = repo.as_actor(who);
        assert_eq!(
            r.may(Action::Update, row).await.unwrap(),
            update,
            "{name} update"
        );
        assert_eq!(
            r.may(Action::Destroy, row).await.unwrap(),
            destroy,
            "{name} destroy"
        );
        assert_eq!(
            r.may(Action::Custom("pin"), row).await.unwrap(),
            pin,
            "{name} pin"
        );
        assert_eq!(
            r.may(Action::Custom("star"), row).await.unwrap(),
            star,
            "{name} star"
        );
    }
    // `Access::deny_as_not_found` is a refusal too (`Ok(false)`, not an error), as the action's
    // `404` is.
    assert!(
        repo.as_actor(owner)
            .may(Action::Custom("hide"), &public)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .as_actor(other)
            .may(Action::Custom("hide"), &public)
            .await
            .unwrap()
    );
    assert_eq!(
        repo.as_actor(other)
            .run(Doc::ACTION_HIDE, public.id)
            .await
            .err()
            .map(|e| e.status_code()),
        Some(404)
    );

    // The answer matches the write for update (Access) and destroy (filter).
    let p: BTreeMap<String, String> = [("title".into(), "again".into())].into();
    assert!(
        repo.as_actor(other)
            .update::<Doc>(public.id, &p)
            .await
            .is_err()
    );
    assert!(
        repo.as_actor(owner)
            .update::<Doc>(locked.id, &p)
            .await
            .is_err()
    );
    assert!(
        repo.as_actor(owner)
            .update::<Doc>(public.id, &p)
            .await
            .is_ok()
    );
    assert!(
        !repo
            .as_actor(other)
            .destroy::<Doc>(public.id)
            .await
            .unwrap_or(false)
    );

    // A non-member action is not a thing `may` decides.
    assert!(repo.as_actor(owner).may(Action::List, &note).await.is_err());
    // A resource that is not actor-aware is refused for a scoped actor, not guessed at.
    let plain = repo
        .create_with::<Plain>(Changeset::new().put(Plain::TITLE, "p".to_string()))
        .await
        .unwrap();
    assert!(
        repo.as_actor(owner)
            .may(Action::Update, &plain)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn may_create_is_false_only_when_the_create_is_certainly_refused() {
    let (repo, _guard) = setup().await;
    // Owner default: an authenticated actor may create, an anonymous one may not.
    assert!(repo.as_actor(Actor::user(1_i64)).may_create::<Note>());
    assert!(!repo.as_actor(Actor::Anonymous).may_create::<Note>());
    assert!(repo.as_actor(Actor::System).may_create::<Note>());
    // A create policy decides on the inserted row, so it cannot be pre-checked: not hidden.
    assert!(repo.as_actor(Actor::user(1_i64)).may_create::<Post>());
    // Not actor-aware: not available to a scoped actor.
    assert!(!repo.as_actor(Actor::user(1_i64)).may_create::<Plain>());
    // An id kind that does not match the owner column's (uuid user, i64 column) is refused by
    // the create (401), so `may_create` says no, for the default rule and for a policy resource.
    let wrong = Actor::user(Uuid::new_v4());
    assert!(!repo.as_actor(wrong).may_create::<Note>());
    assert!(!repo.as_actor(wrong).may_create::<Post>());
    // The write agrees, with the 401 itself (not a validation error of an empty form): both
    // create paths, both directions of the mismatch.
    let params = BTreeMap::from([("title".to_string(), "ok".to_string())]);
    let status = |r: Result<()>| r.err().map(|e| e.status_code());
    assert_eq!(
        status(repo.as_actor(wrong).create::<Note>(&params).await.map(drop)),
        Some(401)
    );
    assert_eq!(
        status(repo.as_actor(wrong).create::<Post>(&params).await.map(drop)),
        Some(401)
    );
    assert_eq!(
        status(
            repo.as_actor(wrong)
                .create_with::<Note>(Changeset::new().put(Note::TITLE, "ok"))
                .await
                .map(drop)
        ),
        Some(401)
    );
    let int_on_uuid = Actor::user(1_i64);
    assert!(!repo.as_actor(int_on_uuid).may_create::<UNote>());
    assert_eq!(
        status(
            repo.as_actor(int_on_uuid)
                .create::<UNote>(&params)
                .await
                .map(drop)
        ),
        Some(401)
    );
    let uuid_user = Actor::user(Uuid::new_v4());
    assert!(repo.as_actor(uuid_user).may_create::<UNote>());
    repo.as_actor(uuid_user)
        .create::<UNote>(&params)
        .await
        .unwrap();
    // A create policy on an owner-column resource still needs a user to stamp: anonymous is a
    // 401 from the create, so `may_create` says no there too.
    assert!(!repo.as_actor(Actor::Anonymous).may_create::<Post>());
    assert_eq!(
        status(
            repo.as_actor(Actor::Anonymous)
                .create::<Post>(&params)
                .await
                .map(drop)
        ),
        Some(401)
    );
    // A matching user passes the pre-check and the create policy admits the row.
    repo.as_actor(Actor::user(1_i64))
        .create::<Post>(&params)
        .await
        .unwrap();
}
