//! Typed actions (`#[onrush_orm::actions]`): the engine runs a declared action's changeset
//! through the same update finisher as `update_with`, scoped and authorized in the data layer.

use std::collections::BTreeMap;
use std::sync::Arc;

use onrush_core::Error;
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionCall, ActionContext, ActionKind, ActionOutput, Actions, Actor, Changeset, FieldRef, Repo,
    Resource, Result, actions, toasty,
};
use tokio::sync::Barrier;

#[derive(Clone, toasty::Model, Resource)]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
    #[rush(min = 0)]
    views: i64,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
struct AuditLog {
    #[key]
    #[auto]
    id: Uuid,
    note: String,
}

#[actions]
impl Article {
    /// Publish a draft so readers can see it.
    ///
    /// Second paragraph is not published.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        if self.published {
            return Ok(Changeset::new().add_error(Article::PUBLISHED, "is already published"));
        }
        Ok(Changeset::new().put(Article::PUBLISHED, true))
    }

    /// Put a title that breaks the declared `max_length`.
    #[action]
    fn overlong(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Article::TITLE, "a title far longer than twelve"))
    }

    /// Retitle; the argument is cast and validated like any field.
    #[action(args(Article::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Bump views by an argument.
    #[action(args("views"))]
    async fn bump(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let by = ctx.arg(Article::VIEWS)?.unwrap_or(0);
        Ok(Changeset::new().put(Article::VIEWS, self.views + by))
    }

    /// Bump views by an argument that the action needs.
    #[action(args("views"))]
    async fn bump_strict(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let by = ctx.required_arg(Article::VIEWS)?;
        Ok(Changeset::new().put(Article::VIEWS, self.views + by))
    }

    /// Read an argument that it did not declare (a variable handle skips the compile check).
    #[action(args(Article::TITLE))]
    async fn undeclared(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let handle = Article::VIEWS;
        let by = ctx.required_arg(handle)?;
        Ok(Changeset::new().put(Article::VIEWS, self.views + by))
    }

    /// Write an audit row in the action's transaction, then (optionally) fail.
    #[action(args(Article::TITLE))]
    async fn audited(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let title = ctx.arg(Article::TITLE)?.unwrap_or_default();
        let mut tx = ctx.unscoped_tx().await;
        tx.create_with::<AuditLog>(
            Changeset::new().put(AuditLog::NOTE, format!("retitle {title}")),
        )
        .await?;
        let seen = tx.count::<AuditLog>().await?;
        if title == "boom" {
            return Err(Error::bad_request("later step failed"));
        }
        Ok(Changeset::new().put(Article::VIEWS, seen as i64))
    }

    /// Hand the article to someone else: the owner of a record cannot be reassigned.
    #[action]
    fn give_away(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Self::AUTHOR_ID, 99_i64))
    }

    /// Counts every article through the action's transaction, whoever owns it.
    #[action]
    async fn count_everyones(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let all = ctx.unscoped_tx().await.count::<Article>().await?;
        Ok(Changeset::new().put(Article::VIEWS, all as i64))
    }

    /// Writes an audit row, then returns a changeset the finisher rejects.
    #[action]
    async fn audit_then_overlong(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        ctx.unscoped_tx()
            .await
            .create_with::<AuditLog>(Changeset::new().put(AuditLog::NOTE, "doomed"))
            .await?;
        Ok(Changeset::new().put(Article::TITLE, "a title far longer than twelve"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct Tag {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[rush(readonly)]
    pinned: bool,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[actions]
impl Tag {
    #[action]
    fn pin(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Tag::PINNED, true))
    }
}

fn window_rules<M>(cs: Changeset<M>) -> Changeset<M> {
    let starts_at = FieldRef::<M, i64>::new("starts_at");
    let ends_at = FieldRef::<M, i64>::new("ends_at");
    let (Some(start), Some(end)) = (cs.get(starts_at), cs.get(ends_at)) else {
        return cs;
    };
    if end <= start {
        return cs.add_error(ends_at, "must be after starts_at");
    }
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = window_rules)]
struct Window {
    #[key]
    #[auto]
    id: Uuid,
    starts_at: i64,
    ends_at: i64,
}

#[actions]
impl Window {
    #[action]
    async fn end_early(&self, _ctx: &ActionContext) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Self::ENDS_AT, 12_i64))
    }

    #[action]
    fn start_late(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Self::STARTS_AT, 13_i64))
    }
}

/// A hooked, owned resource whose actions mark their changeset with the library-only
/// `skipping_validate_hook` (onrush-auth's reset uses it).
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = window_rules)]
struct MarkedWindow {
    #[key]
    #[auto]
    id: Uuid,
    starts_at: i64,
    #[rush(max = 100)]
    ends_at: i64,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl MarkedWindow {
    /// Breaks the hook's rule (ends before it starts).
    #[action]
    fn end_early_marked(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Self::ENDS_AT, 1_i64)
            .skipping_validate_hook())
    }

    /// Breaks a field rule (`max = 100`).
    #[action]
    fn overshoot_marked(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Self::ENDS_AT, 500_i64)
            .skipping_validate_hook())
    }
}

/// No hook: nothing but the engine's own row lock stands between two concurrent
/// read-compute-writes of `count`.
#[derive(Clone, toasty::Model, Resource)]
struct Tally {
    #[key]
    #[auto]
    id: Uuid,
    count: i64,
}

#[actions]
impl Tally {
    /// Computes from the stored record: the case `update_with`'s static puts never have.
    #[action]
    fn incr(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Tally::COUNT, self.count + 1))
    }

    /// The same, after an `await` that widens the window between the read and the write.
    #[action]
    async fn incr_slowly(&self, _ctx: &ActionContext) -> Result<Changeset<Self>> {
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        Ok(Changeset::new().put(Tally::COUNT, self.count + 1))
    }
}

fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Article>()
        .register::<AuditLog>()
        .register::<Tag>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn article(repo: &Repo, owner: i64) -> Article {
    repo.as_actor(Actor::user(owner))
        .create::<Article>(&args(&[("title", "draft"), ("views", "1")]))
        .await
        .unwrap()
}

#[tokio::test]
async fn owner_runs_an_action_and_gets_the_updated_record() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    assert!(!a.published);
    let done = repo
        .as_actor(Actor::user(1))
        .run(Article::ACTION_PUBLISH, a.id)
        .await
        .unwrap();
    assert!(done.published);
    assert!(repo.fetch_or_404::<Article>(a.id).await.unwrap().published);
}

#[tokio::test]
async fn another_owner_and_anonymous_get_a_404_never_a_403() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    for actor in [Actor::user(2), Actor::Anonymous] {
        let err = repo
            .as_actor(actor)
            .run(Article::ACTION_PUBLISH, a.id)
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 404, "{actor:?}");
    }
    assert!(!repo.fetch_or_404::<Article>(a.id).await.unwrap().published);
    // a missing record is the same 404
    let err = repo
        .as_actor(Actor::user(1))
        .run(Article::ACTION_PUBLISH, Uuid::new_v4())
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404);
}

#[tokio::test]
async fn the_owner_cannot_be_reassigned_by_an_action() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    let err = repo
        .as_actor(Actor::user(1))
        .run(Article::ACTION_GIVE_AWAY, a.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert_eq!(
        repo.fetch_or_404::<Article>(a.id).await.unwrap().author_id,
        1
    );
}

#[tokio::test]
async fn a_hidden_record_is_a_404() {
    let repo = setup().await;
    let tag = repo.create::<Tag>(&args(&[("label", "x")])).await.unwrap();
    assert!(repo.destroy::<Tag>(tag.id).await.unwrap());
    let err = repo.run(Tag::ACTION_PIN, tag.id).await.unwrap_err();
    assert_eq!(err.status_code(), 404);
}

#[tokio::test]
async fn system_runs_unscoped() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    assert!(
        repo.run(Article::ACTION_PUBLISH, a.id)
            .await
            .unwrap()
            .published
    );
}

#[tokio::test]
async fn the_changeset_goes_through_the_resource_rules() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    // the action's own error is a 422
    repo.run(Article::ACTION_PUBLISH, a.id).await.unwrap();
    let err = repo.run(Article::ACTION_PUBLISH, a.id).await.unwrap_err();
    assert_eq!(err.status_code(), 422);
    // a put value is held to the declared per-field rules (max_length = 12)
    let err = repo.run(Article::ACTION_OVERLONG, a.id).await.unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected a validation error")
    };
    assert!(errors.get("title").is_some());
    assert_eq!(
        repo.fetch_or_404::<Article>(a.id).await.unwrap().title,
        "draft"
    );
}

#[tokio::test]
async fn arguments_are_cast_and_validated() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    let me = repo.as_actor(Actor::user(1));
    let got = me
        .run_with_args(
            Article::ACTION_RETITLE,
            a.id,
            &args(&[("title", "renamed")]),
        )
        .await
        .unwrap();
    assert_eq!(got.title, "renamed");
    // too long: the field's own rule
    let err = me
        .run_with_args(
            Article::ACTION_RETITLE,
            a.id,
            &args(&[("title", "this is much too long")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    // missing argument
    let err = me.run(Article::ACTION_RETITLE, a.id).await.unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected a validation error")
    };
    assert!(errors.get("title").is_some());
    // a required argument sent blank is missing too, never a silent "no value": the
    // action would otherwise read `ctx.arg(Article::VIEWS)` as `None`
    for blank in ["", "   "] {
        let err = me
            .run_with_args(Article::ACTION_BUMP, a.id, &args(&[("views", blank)]))
            .await
            .unwrap_err();
        let Error::Validation(errors) = err else {
            panic!("expected a validation error for {blank:?}")
        };
        assert!(errors.get("views").is_some(), "{blank:?}: {errors:?}");
        let err = me
            .run_with_args(Article::ACTION_RETITLE, a.id, &args(&[("title", blank)]))
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 422, "{blank:?}");
    }
    // typed cast: "abc" is not an integer; "5" is, and the action reads it typed
    let err = me
        .run_with_args(Article::ACTION_BUMP, a.id, &args(&[("views", "abc")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    let got = me
        .run_with_args(Article::ACTION_BUMP, a.id, &args(&[("views", "5")]))
        .await
        .unwrap();
    assert_eq!(got.views, 6);
    // `min = 0` holds for an argument
    let err = me
        .run_with_args(Article::ACTION_BUMP, a.id, &args(&[("views", "-9")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    // an undeclared param is dropped: a client cannot widen the allowlist
    let got = me
        .run_with_args(
            Article::ACTION_RETITLE,
            a.id,
            &args(&[("title", "again"), ("views", "999"), ("published", "true")]),
        )
        .await
        .unwrap();
    assert_eq!((got.views, got.published), (6, false));
}

#[tokio::test]
async fn an_async_action_commits_atomically_with_its_own_write() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    let me = repo.as_actor(Actor::user(1));
    // success: the audit row and the update commit together
    let got = me
        .run_with_args(Article::ACTION_AUDITED, a.id, &args(&[("title", "ok")]))
        .await
        .unwrap();
    assert_eq!((got.title.as_str(), got.views), ("ok", 1));
    assert_eq!(repo.count::<AuditLog>().await.unwrap(), 1);
    // a later step fails inside the action: the audit row it wrote does not persist
    let err = me
        .run_with_args(Article::ACTION_AUDITED, a.id, &args(&[("title", "boom")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert_eq!(repo.count::<AuditLog>().await.unwrap(), 1);
    // the finisher rejecting the returned changeset (after the audit write) rolls it back too
    let err = me
        .run(Article::ACTION_AUDIT_THEN_OVERLONG, a.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert_eq!(repo.count::<AuditLog>().await.unwrap(), 1);
    // an argument failing its field rule is refused before the action runs at all
    let err = me
        .run_with_args(
            Article::ACTION_AUDITED,
            a.id,
            &args(&[("title", "far too long a title")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert_eq!(repo.count::<AuditLog>().await.unwrap(), 1);
}

#[tokio::test]
async fn non_actor_resource_runs_unscoped_but_is_refused_to_actor_scope() {
    let repo = setup().await;
    let tag = repo
        .create::<Tag>(&args(&[("label", "rust")]))
        .await
        .unwrap();
    let err = repo
        .as_actor(Actor::user(1))
        .run(Tag::ACTION_PIN, tag.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert!(repo.run(Tag::ACTION_PIN, tag.id).await.unwrap().pinned);
}

#[tokio::test]
async fn run_as_and_run_dispatch_declared_actions_by_name() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    let out = Article::run_as(&repo, Actor::user(1), "publish", ActionCall::new().id(a.id)).await;
    let Ok(ActionOutput::Record(rec)) = out else {
        panic!("typed action should run through run_as")
    };
    assert!(rec.published);
    // not the owner: 404
    let b = article(&repo, 1).await;
    let Err(err) =
        Article::run_as(&repo, Actor::user(2), "publish", ActionCall::new().id(b.id)).await
    else {
        panic!("foreign owner must be refused")
    };
    assert_eq!(err.status_code(), 404);
    // an unknown name is a 404 (the string form is gone, so there is nothing to refuse)
    let Err(err) = Article::run_as(&repo, Actor::user(1), "nope", ActionCall::new().id(b.id)).await
    else {
        panic!()
    };
    assert_eq!(err.status_code(), 404);
    // `run` (trusted) works on a non-actor resource by name too
    let tag = repo.create::<Tag>(&args(&[("label", "x")])).await.unwrap();
    let Ok(ActionOutput::Record(t)) = Tag::run(&repo, "pin", ActionCall::new().id(tag.id)).await
    else {
        panic!()
    };
    assert!(t.pinned);
}

#[tokio::test]
async fn specs_describe_the_typed_actions() {
    let schema = Article::resource_schema();
    let publish = schema.actions.iter().find(|a| a.name == "publish").unwrap();
    assert_eq!(publish.kind, ActionKind::Custom);
    assert!(publish.member && publish.mutating);
    assert_eq!(
        publish.description,
        Some("Publish a draft so readers can see it.")
    );
    let retitle = schema.actions.iter().find(|a| a.name == "retitle").unwrap();
    assert_eq!(retitle.accepts, &["title"]);
    let bump = schema.actions.iter().find(|a| a.name == "bump").unwrap();
    assert_eq!(bump.accepts, &["views"]);
    let fields: Vec<_> = schema
        .action_inputs(bump)
        .map(|i| (i.field.name, i.field.field_type))
        .collect();
    assert_eq!(fields, vec![("views", onrush_orm::FieldType::Integer)]);
    assert_eq!(Article::ACTION_BUMP.name(), "bump");
    // the CRUD actions are still there, and a resource with no typed actions is unchanged
    assert!(schema.actions.iter().any(|a| a.name == "destroy"));
    assert!(
        AuditLog::resource_schema()
            .actions
            .iter()
            .all(|a| a.kind != ActionKind::Custom)
    );
}

/// The hook judges the record as it will be written: the stored row fills in what the
/// action did not put.
#[tokio::test]
async fn the_hook_sees_the_stored_row_deterministically() {
    let repo = Repo::builder()
        .register::<Window>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let row = repo
        .create::<Window>(&args(&[("starts_at", "10"), ("ends_at", "20")]))
        .await
        .unwrap();
    repo.run(Window::ACTION_START_LATE, row.id).await.unwrap(); // (13, 20)
    let err = repo
        .run(Window::ACTION_END_EARLY, row.id)
        .await
        .unwrap_err(); // (13, 12)
    assert_eq!(err.status_code(), 422);
    assert_eq!(
        repo.fetch_or_404::<Window>(row.id).await.unwrap().ends_at,
        20
    );
}

/// The mark skips the hook only for a `System` run; the field rules always hold, and a user-run
/// action (the owner here) still goes through the hook.
#[tokio::test]
async fn only_a_system_run_honours_the_skip_hook_mark() {
    let repo = Repo::builder()
        .register::<MarkedWindow>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let owner = repo.as_actor(Actor::user(7));
    let row = owner
        .create::<MarkedWindow>(&args(&[("starts_at", "10"), ("ends_at", "20")]))
        .await
        .unwrap();
    // The owner: the hook runs, whatever the body marked.
    let err = owner
        .run(MarkedWindow::ACTION_END_EARLY_MARKED, row.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422, "{err}");
    let stored = repo.fetch_or_404::<MarkedWindow>(row.id).await.unwrap();
    assert_eq!(stored.ends_at, 20);
    // A field rule holds for `System` too.
    let err = repo
        .run(MarkedWindow::ACTION_OVERSHOOT_MARKED, row.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422, "{err}");
    // `System`: the hook is skipped.
    let done = repo
        .run(MarkedWindow::ACTION_END_EARLY_MARKED, row.id)
        .await
        .unwrap();
    assert_eq!(done.ends_at, 1);
}

fn iterations() -> usize {
    std::env::var("HOOK_RACE_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150)
}

/// The hook's stored-row read and the action's write are one transaction: two concurrent
/// one-sided actions never commit an invalid window (file-backed: in-memory SQLite gives
/// every pooled connection its own database and hides the race).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_actions_on_a_hooked_resource_never_break_the_rule() {
    let dir = onrush_test::unique_temp_dir("orm-typed-actions-race");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("race.sqlite").display());
    let repo = Repo::builder()
        .register::<Window>()
        .connect(&url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let row = repo
        .create::<Window>(&args(&[("starts_at", "10"), ("ends_at", "20")]))
        .await
        .unwrap();
    let mut broken = 0;
    for _ in 0..iterations() {
        repo.query::<Window>()
            .update_all_skipping_hook(
                Changeset::new()
                    .put(Window::STARTS_AT, 10_i64)
                    .put(Window::ENDS_AT, 20_i64),
            )
            .await
            .unwrap();
        let gate = Arc::new(Barrier::new(2));
        let a = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                repo.run(Window::ACTION_END_EARLY, row.id).await
            })
        };
        let b = {
            let (repo, gate) = (repo.clone(), gate.clone());
            tokio::spawn(async move {
                gate.wait().await;
                repo.run(Window::ACTION_START_LATE, row.id).await
            })
        };
        let _ = (a.await.unwrap(), b.await.unwrap());
        let got = repo.fetch::<Window>(row.id).await.unwrap().unwrap();
        if got.ends_at <= got.starts_at {
            broken += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(broken, 0, "typed actions committed an invalid window");
}

/// Runs `iterations()` rounds of four concurrent increments on one row and returns
/// `(final count, successful runs)`: equal unless an increment was lost.
async fn tally_race(repo: Repo) -> (i64, i64) {
    repo.sync_schema().await.unwrap();
    let row = repo
        .create::<Tally>(&args(&[("count", "0")]))
        .await
        .unwrap();
    let mut ok = 0;
    for i in 0..iterations() {
        let gate = Arc::new(Barrier::new(4));
        let runs: Vec<_> = (0..4)
            .map(|_| {
                let (repo, gate) = (repo.clone(), gate.clone());
                tokio::spawn(async move {
                    gate.wait().await;
                    let action = if i % 2 == 0 {
                        Tally::ACTION_INCR
                    } else {
                        Tally::ACTION_INCR_SLOWLY
                    };
                    repo.run(action, row.id).await
                })
            })
            .collect();
        for run in runs {
            if run.await.unwrap().is_ok() {
                ok += 1;
            }
        }
    }
    let count = repo.fetch_or_404::<Tally>(row.id).await.unwrap().count;
    (count, ok)
}

/// An action computes its changeset from the stored record, so every action reads it under
/// the row lock, not only a hooked one: concurrent increments never lose an update.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_actions_computing_from_the_record_lose_no_update_sqlite_file() {
    let dir = onrush_test::unique_temp_dir("orm-typed-actions-tally");
    std::fs::create_dir_all(&dir).unwrap();
    let url = format!("sqlite:{}", dir.join("tally.sqlite").display());
    let repo = Repo::builder()
        .register::<Tally>()
        .connect(&url)
        .await
        .unwrap();
    let (count, ok) = tally_race(repo).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(ok > 0);
    assert_eq!(count, ok, "{} of {ok} increments were lost", ok - count);
}

/// The PostgreSQL variant (`--features postgres` and `TEST_DATABASE_URL`): READ COMMITTED
/// gives no protection here, only the engine's `SELECT … FOR UPDATE` does.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_actions_computing_from_the_record_lose_no_update_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres typed-action race: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = Repo::builder()
        .register::<Tally>()
        .connect(&url)
        .await
        .unwrap();
    let (count, ok) = tally_race(repo).await;
    assert!(ok > 0);
    assert_eq!(count, ok, "{} of {ok} increments were lost", ok - count);
}

/// `ctx.unscoped_tx()` is what its name says: only the record the action runs on is scoped and
/// authorized for the caller; the transaction sees every owner's rows.
#[tokio::test]
async fn the_context_transaction_is_not_actor_scoped() {
    let repo = setup().await;
    let mine = article(&repo, 1).await;
    article(&repo, 2).await;
    let got = repo
        .as_actor(Actor::user(1))
        .run(Article::ACTION_COUNT_EVERYONES, mine.id)
        .await
        .unwrap();
    assert_eq!(got.views, 2);
}

#[tokio::test]
async fn required_arg_reads_a_sent_value_and_names_a_missing_one() {
    let repo = setup().await;
    let a = article(&repo, 1).await;
    let me = repo.as_actor(Actor::user(1));
    let got = me
        .run_with_args(Article::ACTION_BUMP_STRICT, a.id, &args(&[("views", "3")]))
        .await
        .unwrap();
    assert_eq!(got.views, a.views + 3);
    // An argument that the action reads but did not declare has no value: a 500 that names
    // the action and the field.
    let err = me
        .run_with_args(Article::ACTION_UNDECLARED, a.id, &args(&[("title", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let text = format!("{err:?}");
    assert!(
        text.contains("undeclared") && text.contains("views"),
        "{text}"
    );
}

/// `required_arg` on an `Option` column: the engine admits an absent value (the column is
/// nullable, `required` or not), so only the body sees that it is missing.
#[derive(Clone, toasty::Model, Resource)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: Option<String>,
    tag: Option<String>,
    #[rush(readonly)]
    seen: String,
}

#[actions]
impl Memo {
    /// Copy the note into `seen`.
    #[action(args(Memo::NOTE, Memo::TAG))]
    async fn copy_note(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let note = ctx.required_arg(Memo::NOTE)?;
        Ok(Changeset::new().put(Memo::SEEN, note))
    }

    /// Copy the tag into `seen`.
    #[action(args(Memo::TAG))]
    async fn copy_tag(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let tag = ctx.required_arg(Memo::TAG)?;
        Ok(Changeset::new().put(Memo::SEEN, tag))
    }
}

#[tokio::test]
async fn required_arg_of_an_option_column_is_a_named_500_when_absent() {
    let repo = Repo::builder()
        .register::<Memo>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let memo = repo
        .create_with::<Memo>(Changeset::new().put(Memo::NOTE, "first".to_string()))
        .await
        .unwrap();
    // A sent value reads as the value.
    let got = repo
        .run_with_args(Memo::ACTION_COPY_TAG, memo.id, &args(&[("tag", "red")]))
        .await
        .unwrap();
    assert_eq!(got.seen, "red");
    // An absent `Option` argument passes the cast, `required` or not (a member action keeps
    // the stored value of an unsent field), so `required_arg` is the 500.
    let tag = repo
        .run_with_args(Memo::ACTION_COPY_TAG, memo.id, &args(&[]))
        .await
        .unwrap_err();
    let note = repo
        .run_with_args(Memo::ACTION_COPY_NOTE, memo.id, &args(&[]))
        .await
        .unwrap_err();
    for (err, action, field) in [(tag, "copy_tag", "tag"), (note, "copy_note", "note")] {
        assert_eq!(err.status_code(), 500, "{action}: {err:?}");
        let text = format!("{err:?}");
        assert!(
            text.contains(action) && text.contains(field) && text.contains("Option"),
            "{text}"
        );
    }
}
