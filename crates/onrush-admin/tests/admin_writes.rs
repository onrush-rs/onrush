//! The writable admin, end to end through the real pipeline (`build_app`-style wiring):
//! `Onrush::startup`, `PolicyRouter::browser`, `final_router`, driven with `TestClient`.
//!
//! The admin never acts as `System`; each test pins one rule of that design.

use std::sync::{Arc, Mutex};

use axum::{Extension, Router};
use onrush::prelude::*;
use onrush_admin::{
    ACTOR_SESSION_KEY, AdminActorChoices, AdminImpersonation, AdminResources, allow_in_production,
};
use onrush_core::{Action, AnyId, Environment};
use onrush_orm::uuid::Uuid;
use onrush_test::{TestClient, TestResponse};
use onrush_web::authz::{
    AuthzContext, Policy, ResourceRef, SessionAuthVerifier, SharedSessionAuthVerifier, shared,
};
use onrush_web::{AppState, Session};

// ---- an actor-aware resource with every kind of typed action ---------------------------------

/// A task.
#[derive(Clone, toasty::Model, Resource)]
#[table = "aw_tasks"]
#[rush(audited)]
struct Task {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 10)]
    title: String,
    #[rush(private)]
    secret: Option<String>,
    #[rush(readonly)]
    done: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Task {
    /// Finish the task.
    #[action]
    fn finish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Task::DONE, true))
    }

    /// Rename the task.
    #[action(args(Task::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Start a draft.
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Task::TITLE, "drafted"))
    }

    /// Sweep many tasks.
    #[action(many)]
    fn sweep(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Task::DONE, true))
    }
}

/// Everyone reads and updates; only the owner destroys.
#[derive(Clone, toasty::Model, Resource)]
#[table = "aw_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Ticket {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(update)]
    fn everyone_updates(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(destroy)]
    fn owner_destroys(actor: &Actor) -> Filter<Ticket> {
        Filter::owned_by(actor)
    }
}

/// Owned by a uuid user.
#[derive(Clone, toasty::Model, Resource)]
#[table = "aw_journals"]
struct Journal {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    entry: String,
    #[rush(actor)]
    author_id: Uuid,
}

/// Not actor-aware: only the edge policy can gate it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "aw_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(private)]
    token: Option<String>,
    #[rush(readonly)]
    published: bool,
}

#[onrush::actions]
impl Note {
    /// Publish the note.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::PUBLISHED, true))
    }

    /// Start a note.
    #[action]
    fn start() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::TITLE, "started"))
    }

    /// Hide many notes.
    #[action(many)]
    fn hide(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::PUBLISHED, false))
    }
}

/// Not actor-aware, with a member action that takes an argument (so it can fail with a `422`).
#[derive(Clone, toasty::Model, Resource)]
#[table = "aw_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 5)]
    title: String,
}

#[onrush::actions]
impl Memo {
    /// Rename the memo.
    #[action(args(Memo::TITLE))]
    fn rename(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

// ---- the edge policy used by the tests ---------------------------------------------------------

/// A resource matcher and the action it grants (every action when `None`).
type Grant = (fn(&ResourceRef) -> bool, Option<Action>);

/// Grants listed `(resource, action)` pairs (`None` action = any) and records who it was asked
/// about, so a test can prove the policy saw the acting actor.
#[derive(Clone, Default)]
struct Grants {
    /// Each grant matches the resource by type (`ResourceRef::is`).
    allow: Vec<Grant>,
    everything: bool,
    seen: Arc<Mutex<Vec<(String, Action, Actor)>>>,
}

impl Grants {
    fn all() -> Self {
        Self {
            everything: true,
            ..Self::default()
        }
    }

    fn only(allow: &[Grant]) -> Self {
        Self {
            allow: allow.to_vec(),
            ..Self::default()
        }
    }
}

#[async_trait::async_trait]
impl Policy for Grants {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        self.seen
            .lock()
            .unwrap()
            .push((resource.to_string(), action, ctx.actor));
        let granted = self.everything
            || self
                .allow
                .iter()
                .any(|(r, a)| r(&resource) && a.is_none_or(|a| a == action));
        if granted {
            Ok(())
        } else {
            Err(Error::forbidden("the edge policy refuses"))
        }
    }
}

/// The admin is for admins only (user 1), also while an admin impersonates. The data question
/// is answered for the acting actor: only an admin may destroy a `Note`.
struct AdminOnly;

#[async_trait::async_trait]
impl Policy for AdminOnly {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        let is_admin = |actor: &Actor| actor.user_any_id() == Some(AnyId::from(1));
        let operator = ctx.impersonator.as_ref().unwrap_or(&ctx.actor);
        if !is_admin(operator) {
            return Err(Error::forbidden("admins only"));
        }
        if resource.is::<Note>() && action == Action::Destroy && !is_admin(&ctx.actor) {
            return Err(Error::forbidden("only an admin destroys a note"));
        }
        Ok(())
    }
}

/// A session verifier that revokes the listed user ids.
#[derive(Clone, Default)]
struct Revoked(Arc<Mutex<Vec<AnyId>>>);

#[async_trait::async_trait]
impl SessionAuthVerifier for Revoked {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        !self.0.lock().unwrap().contains(&user_id)
    }
}

/// An app handler that shows which actor `Conn::actor()` resolves.
async fn whoami(conn: Conn) -> String {
    format!("actor={:?}", conn.actor().await)
}

// ---- the harness -------------------------------------------------------------------------------

#[derive(Default)]
struct Opts {
    production: bool,
    allow_prod: bool,
    policy: Option<Grants>,
    impersonation: Option<AdminImpersonation>,
    choices: bool,
    revoked: Option<Revoked>,
    /// App routes merged beside the admin (before the admin, then the fallback after it).
    app_routes: bool,
    /// Install `AdminOnly` as the edge policy (instead of `policy`).
    admin_only: bool,
}

struct H {
    client: TestClient,
    repo: Repo,
}

async fn boot(o: Opts) -> H {
    let repo = Repo::builder()
        .register::<Task>()
        .register::<Ticket>()
        .register::<Journal>()
        .register::<Note>()
        .register::<Memo>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    // A production config must use the system clock.
    config.clock = onrush_core::Clock::system();
    config.environment = if o.production {
        Environment::Production
    } else {
        Environment::Development
    };
    let mut app = Onrush::new(config, repo.clone());
    if o.allow_prod {
        app = app.manage(allow_in_production());
    }
    if let Some(i) = o.impersonation {
        app = app.manage(i);
    }
    if o.choices {
        app = app.manage(AdminActorChoices::new(|_state| async {
            vec![(AnyId::from(2), "Bea".to_string())]
        }));
    }
    if let Some(r) = o.revoked {
        let verifier: SharedSessionAuthVerifier = Arc::new(r);
        app = app.manage(verifier);
    }
    let app = app.startup().await.unwrap();
    let state: AppState = app.state().clone();
    let mut raw = Router::new()
        .admin_resource::<Task>("/admin/tasks")
        .admin_resource::<Ticket>("/admin/tickets")
        .admin_resource::<Journal>("/admin/journals")
        .admin_resource::<Note>("/admin/notes")
        .admin_resource::<Memo>("/admin/memos");
    if o.app_routes {
        // An app route merged in front of the admin, one merged after it, one under the admin
        // base, and a fallback: none of them is an admin route.
        raw = Router::new()
            .route("/whoami", axum::routing::get(whoami))
            .merge(raw)
            .route("/later", axum::routing::get(whoami))
            .route("/admin/tasks/report", axum::routing::get(whoami))
            .fallback(whoami);
    }
    if let Some(p) = o.policy {
        raw = raw.layer(Extension(shared(p)));
    }
    if o.admin_only {
        raw = raw.layer(Extension(shared(AdminOnly)));
    }
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    H {
        client: TestClient::from_final(router, state),
        repo,
    }
}

impl H {
    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.client.post_form(path, fields).await
    }

    /// `submit`: a form with a `_method` override.
    async fn submit(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.client.submit(method, path, fields).await
    }

    /// Log in as `id` and load one page, so the client holds a CSRF token for its posts.
    async fn login(&self, id: i64) {
        self.client.log_in(id);
        self.client.get("/admin/tasks").await;
    }
}

async fn task(repo: &Repo, title: &str, owner: i64) -> Task {
    repo.create_with::<Task>(
        Changeset::new()
            .put(Task::TITLE, title)
            .put(Task::SECRET, "hunter2-secret")
            .put(Task::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn ticket(repo: &Repo, title: &str, owner: i64) -> Ticket {
    repo.create_with::<Ticket>(
        Changeset::new()
            .put(Ticket::TITLE, title)
            .put(Ticket::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn note(repo: &Repo, title: &str) -> Note {
    repo.create_with::<Note>(
        Changeset::new()
            .put(Note::TITLE, title)
            .put(Note::TOKEN, "tok-secret-9"),
    )
    .await
    .unwrap()
}

/// Switch the acting actor the way the banner's form does.
async fn act(client: &TestClient, fields: &[(&str, &str)]) -> TestResponse {
    client.post_form("/admin/tasks/_actor", fields).await
}

async fn act_as_user(client: &TestClient, id: &str) -> TestResponse {
    act(
        client,
        &[
            ("mode", "user"),
            ("user_id", id),
            ("return", "/admin/tasks"),
        ],
    )
    .await
}

/// Capture `tracing` output for the life of the guard.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Sink;
    fn make_writer(&'a self) -> Sink {
        self.clone()
    }
}

fn capture() -> (Sink, tracing::subscriber::DefaultGuard) {
    let sink = Sink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(sink.clone())
        .with_ansi(false)
        .with_target(true)
        .with_max_level(tracing::Level::INFO)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (sink, guard)
}

impl Sink {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).to_string()
    }

    fn audit_lines(&self) -> Vec<String> {
        self.text()
            .lines()
            .filter(|l| l.contains("onrush::admin::audit"))
            .map(|l| l.replace('"', ""))
            .collect()
    }
}

async fn titles(repo: &Repo) -> Vec<String> {
    let mut t: Vec<String> = repo
        .list::<Task>()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    t.sort();
    t
}

// ---- writes as yourself ------------------------------------------------------------------------

#[tokio::test]
async fn create_update_and_destroy_as_yourself_on_an_actor_aware_resource() {
    let h = boot(Opts::default()).await;
    h.login(1).await;

    let form = h.client.get("/admin/tasks/new").await;
    form.assert_ok().assert_text_contains("name=\"title\"");
    assert!(!form.text().contains("name=\"secret\""), "{}", form.text());
    assert!(!form.text().contains("name=\"owner_id\""));
    assert!(!form.text().contains("name=\"done\""));

    let created = h
        .client
        .post_form("/admin/tasks", &[("title", "Mine"), ("owner_id", "99")])
        .await;
    created.assert_status(303);
    let tasks = h.repo.list::<Task>().await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].owner_id, 1, "the server stamps the owner");
    let id = tasks[0].id;
    let location = created.redirect_target().unwrap().to_string();
    assert_eq!(location, format!("/admin/tasks/{id}"));

    h.client
        .get(&location)
        .await
        .assert_ok()
        .assert_text_contains("Mine");

    let edit = h.client.get(&format!("/admin/tasks/{id}/edit")).await;
    edit.assert_ok().assert_text_contains("Mine");
    h.submit(
        "patch",
        &format!("/admin/tasks/{id}"),
        &[("title", "Renamed")],
    )
    .await
    .assert_status(303);
    assert_eq!(titles(&h.repo).await, ["Renamed"]);

    h.submit("delete", &format!("/admin/tasks/{id}"), &[])
        .await
        .assert_status(303);
    assert!(h.repo.list::<Task>().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_invalid_write_re_renders_with_a_422_and_keeps_the_input() {
    let h = boot(Opts::default()).await;
    h.login(1).await;
    let resp = h
        .client
        .post_form("/admin/tasks", &[("title", "far too long a title")])
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("far too long a title");
    assert!(
        resp.text().contains("Acting as"),
        "the 422 page keeps the admin chrome"
    );
    assert!(h.repo.list::<Task>().await.unwrap().is_empty());

    let t = task(&h.repo, "Keep", 1).await;
    let resp = h
        .client
        .submit(
            "patch",
            &format!("/admin/tasks/{}", t.id),
            &[("title", "also far too long")],
        )
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("also far too long");
    assert_eq!(titles(&h.repo).await, ["Keep"]);
}

// ---- acting as another user ---------------------------------------------------------------------

#[tokio::test]
async fn acting_as_user_b_applies_bs_rules_and_stamps_b_as_owner() {
    let h = boot(Opts::default()).await;
    let mine = task(&h.repo, "Alice task", 1).await;
    let theirs = task(&h.repo, "Bea task", 2).await;
    h.login(1).await;

    // As yourself you read your own row only.
    let list = h.client.get("/admin/tasks").await;
    list.assert_ok().assert_text_contains("Alice task");
    assert!(!list.text().contains("Bea"), "{}", list.text());

    act_as_user(&h.client, "2").await.assert_status(303);
    let list = h.client.get("/admin/tasks").await;
    list.assert_ok().assert_text_contains("Bea");
    assert!(!list.text().contains("Alice"), "{}", list.text());
    list.assert_text_contains(
        "Acting as <strong>user 2</strong> (you are <strong>user 1</strong>)",
    );

    // A row of user 1 is hidden from user 2: 404 for show, edit, update and destroy.
    for path in [
        format!("/admin/tasks/{}", mine.id),
        format!("/admin/tasks/{}/edit", mine.id),
    ] {
        h.client.get(&path).await.assert_status(404);
    }
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", mine.id),
        &[("title", "x")],
    )
    .await
    .assert_status(404);
    h.submit("delete", &format!("/admin/tasks/{}", mine.id), &[])
        .await
        .assert_status(404);
    assert_eq!(titles(&h.repo).await, ["Alice task", "Bea task"]);

    // A create is owned by user 2.
    h.post("/admin/tasks", &[("title", "By Bea")])
        .await
        .assert_status(303);
    let created = h
        .repo
        .list::<Task>()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.title == "By Bea")
        .unwrap();
    assert_eq!(created.owner_id, 2);
    let _ = theirs;
}

#[tokio::test]
async fn a_readable_row_that_bs_policy_refuses_is_a_403() {
    let h = boot(Opts::default()).await;
    let t = ticket(&h.repo, "Alice task ticket", 1).await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);

    // User 2 reads and updates it (declared policies) but may not destroy it.
    h.client
        .get(&format!("/admin/tickets/{}", t.id))
        .await
        .assert_ok();
    h.submit("delete", &format!("/admin/tickets/{}", t.id), &[])
        .await
        .assert_status(403);
    assert_eq!(h.repo.list::<Ticket>().await.unwrap().len(), 1);
    h.submit(
        "patch",
        &format!("/admin/tickets/{}", t.id),
        &[("title", "Edited")],
    )
    .await
    .assert_status(303);
}

#[tokio::test]
async fn controls_follow_the_acting_actor() {
    let h = boot(Opts::default()).await;
    let t = ticket(&h.repo, "Shared", 1).await;
    h.login(1).await;
    let show = h.client.get(&format!("/admin/tickets/{}", t.id)).await;
    assert!(show.text().contains("Delete"), "the owner may destroy");
    act_as_user(&h.client, "2").await.assert_status(303);
    let show = h.client.get(&format!("/admin/tickets/{}", t.id)).await;
    show.assert_ok();
    assert!(
        !show.text().contains(r#"value="DELETE""#),
        "user 2 is not offered Delete: {}",
        show.text()
    );
    assert!(show.text().contains("Edit"));
}

#[tokio::test]
async fn anonymous_is_refused_writes_and_sees_nothing() {
    let h = boot(Opts::default()).await;
    let t = task(&h.repo, "Zebra", 1).await;
    h.login(1).await;
    act(
        &h.client,
        &[("mode", "anonymous"), ("return", "/admin/tasks")],
    )
    .await
    .assert_status(303);

    let list = h.client.get("/admin/tasks").await;
    assert!(!list.text().contains("Zebra"), "{}", list.text());
    list.assert_text_contains(
        "Acting as <strong>Anonymous</strong> (you are <strong>user 1</strong>)",
    );

    let created = h.post("/admin/tasks", &[("title", "Anon")]).await;
    assert!(
        matches!(created.status().as_u16(), 401 | 403),
        "{}",
        created.status()
    );
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", t.id),
        &[("title", "x")],
    )
    .await
    .assert_status(404);
    h.submit("delete", &format!("/admin/tasks/{}", t.id), &[])
        .await
        .assert_status(404);
    assert_eq!(titles(&h.repo).await, ["Zebra"]);
}

#[tokio::test]
async fn a_uuid_user_is_accepted_and_owns_what_it_creates() {
    let h = boot(Opts::default()).await;
    h.login(1).await;
    let uid = Uuid::from_u128(7);
    act(
        &h.client,
        &[
            ("mode", "user"),
            ("user_id", &uid.to_string()),
            ("return", "/admin/journals"),
        ],
    )
    .await
    .assert_status(303);
    h.post("/admin/journals", &[("entry", "Dear diary")])
        .await
        .assert_status(303);
    let rows = h.repo.list::<Journal>().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].author_id, uid);
}

// ---- System is unreachable ----------------------------------------------------------------------

#[tokio::test]
async fn system_cannot_be_chosen_or_forged() {
    let h = boot(Opts::default()).await;
    task(&h.repo, "Priv", 1).await;
    h.login(1).await;

    // Not selectable.
    for mode in ["system", "System", ""] {
        act(&h.client, &[("mode", mode)]).await.assert_status(400);
    }
    act(
        &h.client,
        &[
            ("mode", "user"),
            ("user_id", "system"),
            ("return", "/admin/tasks"),
        ],
    )
    .await
    .assert_status(303);

    // A forged session value is ignored: the actor stays the real one.
    for forged in [
        "user:1>system",
        "system>system",
        "anon>system",
        "system",
        "user:1>user:",
    ] {
        h.client.prime_session(|s| {
            s.put(ACTOR_SESSION_KEY, forged);
            s.put_user_id(1);
        });
        let page = h.client.get("/admin/tasks").await;
        page.assert_ok().assert_text_contains(
            "Acting as <strong>user 1</strong> (you are <strong>user 1</strong>)",
        );
        // Not a System read: an actor-aware list of user 2's rows stays empty for user 1.
    }
    // No code path of the crate names System outside its tests and comments.
    let source = include_str!("../src/lib.rs");
    let code = source.split("#[cfg(test)]").next().unwrap();
    for line in code.lines().filter(|l| !l.trim_start().starts_with("//")) {
        assert!(
            !line.contains("Actor::System"),
            "onrush-admin must not construct System: {line}"
        );
    }
}

// ---- impersonation gate -------------------------------------------------------------------------

#[tokio::test]
async fn production_refuses_impersonation_without_the_opt_in() {
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(Grants::all()),
        ..Opts::default()
    })
    .await;
    h.login(1).await;
    h.client.get("/admin/tasks").await.assert_ok();

    act_as_user(&h.client, "2").await.assert_status(403);
    let page = h.client.get("/admin/tasks").await;
    page.assert_text_contains(
        "Acting as <strong>user 1</strong> (you are <strong>user 1</strong>)",
    );
    assert!(
        !page.text().contains("Act as user id"),
        "no impersonation form without the opt-in"
    );

    // Yourself and Anonymous stay available.
    act_as_user(&h.client, "1").await.assert_status(303);
    act(
        &h.client,
        &[("mode", "anonymous"), ("return", "/admin/tasks")],
    )
    .await
    .assert_status(303);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("Acting as <strong>Anonymous</strong>");
}

#[tokio::test]
async fn a_forged_stored_choice_does_not_bypass_the_production_gate() {
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(Grants::all()),
        ..Opts::default()
    })
    .await;
    task(&h.repo, "Bea task", 2).await;
    // A session that already holds a choice of user 2 (written when the gate was open, or
    // forged): without the opt-in the stored choice is ignored on every request.
    h.client.prime_session(|s| {
        s.put_user_id(1);
        s.put(ACTOR_SESSION_KEY, "user:1>user:2");
    });
    let page = h.client.get("/admin/tasks").await;
    page.assert_ok().assert_text_contains(
        "Acting as <strong>user 1</strong> (you are <strong>user 1</strong>)",
    );
    assert!(!page.text().contains("Bea task"), "{}", page.text());
}

#[tokio::test]
async fn production_honours_the_opt_in_closure() {
    let policy = Grants::all();
    let seen = policy.seen.clone();
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(policy),
        impersonation: Some(AdminImpersonation::allow(|real: &Actor| {
            real.user_any_id() == Some(AnyId::from(1))
        })),
        ..Opts::default()
    })
    .await;
    task(&h.repo, "Bea task", 2).await;

    // The closure says yes for user 1.
    h.login(1).await;
    h.client.get("/admin/tasks").await.assert_ok();
    act_as_user(&h.client, "2").await.assert_status(303);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("Bea");
    h.post("/admin/tasks", &[("title", "By Bea")])
        .await
        .assert_status(303);
    {
        // Outside development the edge policy is asked about the acting actor, for every
        // operation: user 2, never the signed-in user 1.
        let seen = seen.lock().unwrap();
        for action in [Action::List, Action::Create] {
            assert!(
                seen.iter()
                    .any(|(r, a, who)| r == "Task" && *a == action && *who == Actor::user(2)),
                "{action:?}: {seen:?}"
            );
        }
    }

    // And no for user 5.
    h.login(5).await;
    h.client.get("/admin/tasks").await.assert_ok();
    act_as_user(&h.client, "2").await.assert_status(403);
}

#[tokio::test]
async fn production_keeps_its_gates() {
    // 404 without the opt-in, whatever the policy.
    let h = boot(Opts {
        production: true,
        policy: Some(Grants::all()),
        ..Opts::default()
    })
    .await;
    h.client.get("/admin/tasks").await.assert_status(404);
    h.client.get("/admin/tasks/new").await.assert_status(404);

    // Opted in but no edge policy installed: every operation is denied, an owner too.
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        ..Opts::default()
    })
    .await;
    h.login(1).await;
    h.client.get("/admin/tasks").await.assert_status(403);
    h.post("/admin/tasks", &[("title", "x")])
        .await
        .assert_status(403);
}

#[tokio::test]
async fn a_revoked_real_session_ends_impersonation() {
    let revoked = Revoked::default();
    let h = boot(Opts {
        revoked: Some(revoked.clone()),
        ..Opts::default()
    })
    .await;
    task(&h.repo, "Bea task", 2).await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("Bea");

    revoked.0.lock().unwrap().push(AnyId::from(1));
    let page = h.client.get("/admin/tasks").await;
    assert!(!page.text().contains("Bea"), "{}", page.text());
    page.assert_text_contains(
        "Acting as <strong>Anonymous</strong> (you are <strong>Anonymous</strong>)",
    );

    // Reinstated, the old choice is gone: it was tied to the real session.
    revoked.0.lock().unwrap().clear();
    h.client.get("/admin/tasks").await.assert_text_contains(
        "Acting as <strong>user 1</strong> (you are <strong>user 1</strong>)",
    );
}

// ---- audit --------------------------------------------------------------------------------------

/// The admin show page of an audited record lists its history, with the operator of an
/// impersonated write, and never a private value.
#[tokio::test]
async fn the_admin_show_page_lists_the_history() {
    let h = boot(Opts::default()).await;
    let theirs = task(&h.repo, "Bea task", 2).await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", theirs.id),
        &[("title", "Edited")],
    )
    .await
    .assert_status(303);
    let page = h.client.get(&format!("/admin/tasks/{}", theirs.id)).await;
    page.assert_ok();
    page.assert_text_contains("<h2>History</h2>");
    page.assert_text_contains("user 2 (by user 1)");
    page.assert_text_contains("Bea task &rarr; Edited");
    page.assert_text_contains("secret: changed (value not recorded)");
    assert!(!page.text().contains("hunter2"), "{}", page.text());
    // A resource that is not audited has no history section.
    let ticket = ticket(&h.repo, "T", 2).await;
    let page = h.client.get(&format!("/admin/tickets/{}", ticket.id)).await;
    page.assert_ok();
    assert!(!page.text().contains("History"), "{}", page.text());
}

/// The audit trail of the data layer (ADR 0033) names the real operator of a write that the admin
/// makes while it impersonates. A write as oneself names no operator.
#[tokio::test]
async fn impersonated_admin_writes_are_in_the_audit_trail() {
    let h = boot(Opts::default()).await;
    let theirs = task(&h.repo, "Bea task", 2).await;
    h.login(1).await;
    h.post("/admin/tasks", &[("title", "Mine")])
        .await
        .assert_status(303);
    let mine = h
        .repo
        .audit_entries()
        .resource::<Task>()
        .actor(Actor::user(1))
        .all()
        .await
        .unwrap();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!(mine[0].operation, "create");
    assert_eq!(mine[0].impersonator, None);

    act_as_user(&h.client, "2").await.assert_status(303);
    h.post("/admin/tasks", &[("title", "By Bea")])
        .await
        .assert_status(303);
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", theirs.id),
        &[("title", "Edited")],
    )
    .await
    .assert_status(303);
    h.post(&format!("/admin/tasks/{}/finish", theirs.id), &[])
        .await
        .assert_status(303);
    h.submit("delete", &format!("/admin/tasks/{}", theirs.id), &[])
        .await
        .assert_status(303);

    let log = h.repo.audit_log::<Task>(theirs.id).await.unwrap();
    let ops: Vec<&str> = log.iter().map(|e| e.operation.as_str()).collect();
    assert_eq!(ops, ["create", "update", "finish", "destroy"], "{log:?}");
    // The seed row was made by the test itself, as `System`: no operator.
    assert_eq!(log[0].impersonator, None);
    for entry in &log[1..] {
        assert_eq!(entry.actor.user_id(), Some("2"), "{entry:?}");
        assert_eq!(entry.impersonator.as_deref(), Some("1"), "{entry:?}");
    }
    let by_bea = h
        .repo
        .audit_entries()
        .resource::<Task>()
        .operation("create")
        .actor(Actor::user(2))
        .all()
        .await
        .unwrap();
    assert_eq!(by_bea.len(), 1);
    assert_eq!(by_bea[0].impersonator.as_deref(), Some("1"));
    // A private field is recorded as changed and never with its value.
    let text = serde_json::to_string(&log).unwrap_or_default();
    assert!(!text.contains("hunter2"), "{text}");
    assert!(log[0].change("secret").is_some_and(|c| c.redacted));
}

#[tokio::test]
async fn writes_made_while_impersonating_emit_an_audit_event() {
    let h = boot(Opts::default()).await;
    let theirs = task(&h.repo, "Bea task", 2).await;
    h.login(1).await;

    let (sink, _guard) = capture();
    // A write as yourself is not audited.
    h.post("/admin/tasks", &[("title", "Mine")])
        .await
        .assert_status(303);
    assert!(
        sink.audit_lines()
            .iter()
            .all(|l| !l.contains("admin write")),
        "{}",
        sink.text()
    );

    act_as_user(&h.client, "2").await.assert_status(303);
    h.post("/admin/tasks", &[("title", "By Bea")])
        .await
        .assert_status(303);
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", theirs.id),
        &[("title", "Edited")],
    )
    .await
    .assert_status(303);
    h.post(&format!("/admin/tasks/{}/finish", theirs.id), &[])
        .await
        .assert_status(303);
    h.submit("delete", &format!("/admin/tasks/{}", theirs.id), &[])
        .await
        .assert_status(303);

    let lines = sink.audit_lines();
    let writes: Vec<&String> = lines.iter().filter(|l| l.contains("admin write")).collect();
    for operation in ["create", "update", "finish", "destroy"] {
        let line = writes
            .iter()
            .find(|l| l.contains(&format!("operation={operation}")))
            .unwrap_or_else(|| panic!("no audit line for {operation}: {lines:#?}"));
        assert!(line.contains("real_actor=user:1"), "{line}");
        assert!(line.contains("acting_actor=user:2"), "{line}");
        assert!(line.contains("resource=Task"), "{line}");
        assert!(line.contains("outcome=ok"), "{line}");
    }
    let update = writes
        .iter()
        .find(|l| l.contains("operation=update"))
        .unwrap();
    assert!(update.contains(&format!("id={}", theirs.id)), "{update}");
    // The start of the impersonation is logged too.
    assert!(
        lines.iter().any(|l| l.contains("operation=impersonate")),
        "{lines:#?}"
    );
}

#[tokio::test]
async fn a_refused_impersonation_is_audited_as_denied() {
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(Grants::all()),
        ..Opts::default()
    })
    .await;
    h.login(1).await;
    h.client.get("/admin/tasks").await.assert_ok();
    let (sink, _guard) = capture();
    act_as_user(&h.client, "2").await.assert_status(403);
    let lines = sink.audit_lines();
    assert!(
        lines.iter().any(|l| l.contains("outcome=denied")),
        "{lines:#?}"
    );
}

// ---- the picker ---------------------------------------------------------------------------------

#[tokio::test]
async fn the_picker_post_needs_a_csrf_token() {
    let h = boot(Opts::default()).await;
    h.login(1).await;
    h.client.get("/admin/tasks").await.assert_ok();
    let body = "mode=anonymous&return=%2Fadmin%2Ftasks";
    let resp = h
        .client
        .request(
            "POST",
            "/admin/tasks/_actor",
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("host", "localhost"),
            ],
            body,
        )
        .await;
    resp.assert_status(403);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("Acting as <strong>user 1</strong>");
}

#[tokio::test]
async fn every_page_shows_the_banner_with_a_reset_control() {
    let h = boot(Opts::default()).await;
    let t = task(&h.repo, "Banner", 1).await;
    h.login(1).await;
    for path in [
        "/admin/tasks".to_string(),
        "/admin/tasks/new".to_string(),
        format!("/admin/tasks/{}", t.id),
        format!("/admin/tasks/{}/edit", t.id),
        "/admin/notes".to_string(),
    ] {
        let page = h.client.get(&path).await;
        page.assert_ok();
        page.assert_text_contains(
            "Acting as <strong>user 1</strong> (you are <strong>user 1</strong>)",
        );
        page.assert_text_contains("Reset to myself");
        page.assert_text_contains("/_actor");
        page.assert_text_contains("name=\"_csrf_token\"");
    }
    // The reset puts you back.
    act_as_user(&h.client, "2").await.assert_status(303);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("<span class=\"admin-actor-flag\">impersonating</span>");
    act(&h.client, &[("mode", "self"), ("return", "/admin/tasks")])
        .await
        .assert_status(303);
    h.client.get("/admin/tasks").await.assert_text_contains(
        "Acting as <strong>user 1</strong> (you are <strong>user 1</strong>)",
    );
}

#[tokio::test]
async fn the_picker_offers_a_select_when_choices_are_installed() {
    let h = boot(Opts {
        choices: true,
        ..Opts::default()
    })
    .await;
    h.login(1).await;
    let page = h.client.get("/admin/tasks").await;
    page.assert_text_contains("<select name=\"choice\">");
    page.assert_text_contains("Bea (user 2)");
    assert!(!page.text().contains("Act as user id"));
    act(
        &h.client,
        &[
            ("mode", "user"),
            ("choice", "2"),
            ("return", "/admin/tasks"),
        ],
    )
    .await
    .assert_status(303);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("Acting as <strong>Bea (user 2)</strong>");
}

#[tokio::test]
async fn the_picker_validates_input_and_only_redirects_locally() {
    let h = boot(Opts::default()).await;
    h.login(1).await;
    h.client.get("/admin/tasks").await.assert_ok();
    // A bad id changes nothing and flashes.
    let resp = act_as_user(&h.client, "not-an-id").await;
    resp.assert_status(303);
    let page = h.client.follow_redirect(&resp).await;
    page.assert_text_contains("uuid or an integer");
    page.assert_text_contains("Acting as <strong>user 1</strong>");
    // An outside `return` falls back to `/`.
    for bad in ["//evil.example/x", "https://evil.example", "/a\\b"] {
        let resp = act(&h.client, &[("mode", "self"), ("return", bad)]).await;
        resp.assert_status(303);
        assert_eq!(resp.redirect_target(), Some("/"), "{bad}");
    }
}

// ---- gates that did not change ------------------------------------------------------------------

#[tokio::test]
async fn development_rejects_a_foreign_host() {
    let h = boot(Opts::default()).await;
    let resp = h
        .client
        .request("GET", "/admin/tasks", &[("host", "attacker.invalid")], "")
        .await;
    resp.assert_status(403);
}

#[tokio::test]
async fn private_columns_never_render_in_lists_forms_or_pages() {
    let h = boot(Opts::default()).await;
    let t = task(&h.repo, "Visible", 1).await;
    let n = note(&h.repo, "Plain").await;
    h.login(1).await;
    let pages = [
        "/admin/tasks".to_string(),
        "/admin/tasks/new".to_string(),
        format!("/admin/tasks/{}", t.id),
        format!("/admin/tasks/{}/edit", t.id),
        "/admin/notes".to_string(),
        "/admin/notes/new".to_string(),
        format!("/admin/notes/{}", n.id),
        format!("/admin/notes/{}/edit", n.id),
    ];
    for path in pages {
        let page = h.client.get(&path).await;
        if page.status().as_u16() == 403 {
            continue; // a non-actor-aware write form without a policy
        }
        page.assert_ok();
        for needle in [
            "hunter2-secret",
            "tok-secret-9",
            "name=\"secret\"",
            "name=\"token\"",
        ] {
            assert!(!page.text().contains(needle), "{path} shows {needle}");
        }
    }
    // The edit form refuses to render it even though the column holds a value.
    let edit = h.client.get(&format!("/admin/tasks/{}/edit", t.id)).await;
    edit.assert_ok();
    assert!(!edit.text().contains("secret"), "{}", edit.text());
}

#[tokio::test]
async fn pagination_keeps_per_page() {
    let h = boot(Opts::default()).await;
    for i in 0..5 {
        task(&h.repo, &format!("T{i}"), 1).await;
    }
    h.login(1).await;
    let page = h.client.get("/admin/tasks?per_page=2").await;
    page.assert_ok().assert_text_contains("Page 1 of 3");
    page.assert_text_contains("page=2&amp;per_page=2");
    let last = h.client.get("/admin/tasks?page=3&per_page=2").await;
    last.assert_text_contains("Page 3 of 3");
    // The bounds: zero is raised to one, a huge value is capped.
    h.client
        .get("/admin/tasks?per_page=0")
        .await
        .assert_text_contains("Page 1 of 5");
    h.client
        .get("/admin/tasks?per_page=999999")
        .await
        .assert_ok();
}

// ---- a resource that is not actor-aware ----------------------------------------------------------

#[tokio::test]
async fn a_non_actor_aware_resource_denies_each_write_without_a_granting_policy() {
    // Development, no edge policy installed: reads work (as before), every write is denied.
    let h = boot(Opts::default()).await;
    let n = note(&h.repo, "Locked").await;
    h.login(1).await;
    h.client.get("/admin/notes").await.assert_ok();
    h.client
        .get(&format!("/admin/notes/{}", n.id))
        .await
        .assert_ok();

    h.client.get("/admin/notes/new").await.assert_status(403);
    h.post("/admin/notes", &[("title", "Nope")])
        .await
        .assert_status(403);
    h.client
        .get(&format!("/admin/notes/{}/edit", n.id))
        .await
        .assert_status(403);
    h.submit(
        "patch",
        &format!("/admin/notes/{}", n.id),
        &[("title", "Nope")],
    )
    .await
    .assert_status(403);
    h.submit("delete", &format!("/admin/notes/{}", n.id), &[])
        .await
        .assert_status(403);
    h.post(&format!("/admin/notes/{}/publish", n.id), &[])
        .await
        .assert_status(403);
    h.post("/admin/notes/start", &[]).await.assert_status(403);
    h.post("/admin/notes/hide", &[("ids[]", &n.id.to_string())])
        .await
        .assert_status(403);
    let rows = h.repo.list::<Note>().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "Locked");
    assert!(!rows[0].published);
}

#[tokio::test]
async fn a_policy_that_grants_one_operation_grants_only_that_one() {
    let h = boot(Opts {
        policy: Some(Grants::only(&[
            (ResourceRef::is::<Note>, Some(Action::Create)),
            (ResourceRef::is::<Note>, Some(Action::Custom("publish"))),
        ])),
        ..Opts::default()
    })
    .await;
    let n = note(&h.repo, "Granted").await;
    h.login(1).await;

    h.post("/admin/notes", &[("title", "Created")])
        .await
        .assert_status(303);
    h.post(&format!("/admin/notes/{}/publish", n.id), &[])
        .await
        .assert_status(303);
    assert!(h.repo.fetch::<Note>(n.id).await.unwrap().unwrap().published);

    h.submit(
        "patch",
        &format!("/admin/notes/{}", n.id),
        &[("title", "Nope")],
    )
    .await
    .assert_status(403);
    h.submit("delete", &format!("/admin/notes/{}", n.id), &[])
        .await
        .assert_status(403);
    // Not granted `start` or `hide`.
    h.post("/admin/notes/start", &[]).await.assert_status(403);
    assert_eq!(h.repo.list::<Note>().await.unwrap().len(), 2);

    // The controls follow: the show page offers Publish, not Edit or Delete.
    let show = h.client.get(&format!("/admin/notes/{}", n.id)).await;
    show.assert_ok();
    assert!(!show.text().contains(">Edit<"), "{}", show.text());
    assert!(!show.text().contains(r#"value="DELETE""#));
    show.assert_text_contains("/publish");
}

#[tokio::test]
async fn a_write_as_a_non_actor_aware_resource_asks_the_policy_as_the_acting_actor() {
    let policy = Grants::all();
    let seen = policy.seen.clone();
    let h = boot(Opts {
        policy: Some(policy),
        ..Opts::default()
    })
    .await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);
    h.post("/admin/notes", &[("title", "By two")])
        .await
        .assert_status(303);
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|(r, a, actor)| r == "Note" && *a == Action::Create && *actor == Actor::user(2)),
        "{seen:?}"
    );
}

// ---- typed actions ------------------------------------------------------------------------------

#[tokio::test]
async fn typed_member_collection_and_many_actions_work_through_the_admin() {
    let h = boot(Opts::default()).await;
    let a = task(&h.repo, "A", 1).await;
    let b = task(&h.repo, "B", 1).await;
    let foreign = task(&h.repo, "Foreign", 2).await;
    h.login(1).await;

    // The show page offers a form for each member action.
    let show = h.client.get(&format!("/admin/tasks/{}", a.id)).await;
    show.assert_ok();
    show.assert_text_contains(&format!("/admin/tasks/{}/finish", a.id));
    show.assert_text_contains(&format!("/admin/tasks/{}/retitle", a.id));

    // Member.
    h.post(&format!("/admin/tasks/{}/finish", a.id), &[])
        .await
        .assert_status(303);
    assert!(h.repo.fetch::<Task>(a.id).await.unwrap().unwrap().done);
    // Member with an argument.
    h.post(
        &format!("/admin/tasks/{}/retitle", a.id),
        &[("title", "Fresh")],
    )
    .await
    .assert_status(303);
    // A foreign row: hidden, 404.
    h.post(&format!("/admin/tasks/{}/finish", foreign.id), &[])
        .await
        .assert_status(404);

    // Collection: a button on the index, a new row owned by the actor.
    let index = h.client.get("/admin/tasks").await;
    index.assert_text_contains("/admin/tasks/draft");
    index.assert_text_contains("name=\"ids[]\"");
    index.assert_text_contains("/admin/tasks/sweep");
    let before = h.repo.list::<Task>().await.unwrap().len();
    h.post("/admin/tasks/draft", &[]).await.assert_status(303);
    let rows = h.repo.list::<Task>().await.unwrap();
    assert_eq!(rows.len(), before + 1);
    let drafted = rows.iter().find(|t| t.title == "drafted").unwrap();
    assert_eq!(drafted.owner_id, 1);

    // Many: all or nothing; one foreign id rolls back the lot.
    let (ia, ib, f) = (
        b.id.to_string(),
        drafted.id.to_string(),
        foreign.id.to_string(),
    );
    h.post("/admin/tasks/sweep", &[("ids[]", &ia), ("ids[]", &f)])
        .await
        .assert_status(404);
    assert!(!h.repo.fetch::<Task>(b.id).await.unwrap().unwrap().done);
    h.post("/admin/tasks/sweep", &[("ids[]", &ia), ("ids[]", &ib)])
        .await
        .assert_status(303);
    assert!(h.repo.fetch::<Task>(b.id).await.unwrap().unwrap().done);
    assert!(
        h.repo
            .fetch::<Task>(drafted.id)
            .await
            .unwrap()
            .unwrap()
            .done
    );
}

#[tokio::test]
async fn actions_run_as_the_acting_actor() {
    let h = boot(Opts::default()).await;
    let mine = task(&h.repo, "Mine", 1).await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);
    h.post(&format!("/admin/tasks/{}/finish", mine.id), &[])
        .await
        .assert_status(404);
    h.post("/admin/tasks/draft", &[]).await.assert_status(303);
    let rows = h.repo.list::<Task>().await.unwrap();
    let drafted = rows.iter().find(|t| t.title == "drafted").unwrap();
    assert_eq!(drafted.owner_id, 2);
}

// ---- wiring --------------------------------------------------------------------------------------

#[tokio::test]
async fn a_write_outside_the_browser_pipeline_is_refused() {
    use tower::ServiceExt;
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let state = AppState::new(&config, repo.clone(), onrush_pubsub::PubSub::new());
    let app = Router::new()
        .admin_resource::<Note>("/admin/notes")
        .layer(Extension(shared(Grants::all())))
        .with_state(state);
    let request = |method: &str, body: &str| {
        axum::http::Request::builder()
            .method(method)
            .uri("/admin/notes")
            .header("host", "localhost")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    // A page can be read without a session...
    let resp = app.clone().oneshot(request("GET", "")).await.unwrap();
    assert_eq!(resp.status(), 200);
    // ...but a form write has no session and no CSRF check there, so the admin refuses it.
    let resp = app.oneshot(request("POST", "title=Sneaky")).await.unwrap();
    assert_eq!(resp.status(), 500);
    assert!(repo.list::<Note>().await.unwrap().is_empty());
}

// ---- a refusal never shows rows the policy hides --------------------------------------------------

/// A bulk action that fails re-renders the index. Outside development the index needs `List`,
/// so an actor that the policy does not grant `List` gets a `403`, never the rows. That holds for
/// a refusal before the policy is asked (a malformed id) and for one after it (a missing row).
#[tokio::test]
async fn a_refused_bulk_action_never_lists_rows_the_policy_hides() {
    // The policy grants nothing.
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(Grants::only(&[])),
        ..Opts::default()
    })
    .await;
    note(&h.repo, "Hidden note").await;
    h.login(1).await;
    h.client.get("/admin/notes").await.assert_status(403);
    let resp = h.post("/admin/notes/hide", &[("ids[]", "not-an-id")]).await;
    assert!(!resp.text().contains("Hidden note"), "{}", resp.text());
    resp.assert_status(403);

    // The policy grants the bulk action, not `List`.
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(Grants::only(&[(
            ResourceRef::is::<Note>,
            Some(Action::Custom("hide")),
        )])),
        ..Opts::default()
    })
    .await;
    note(&h.repo, "Hidden note").await;
    h.login(1).await;
    h.client.get("/admin/notes").await.assert_status(403);
    let missing = Uuid::new_v4().to_string();
    let resp = h.post("/admin/notes/hide", &[("ids[]", &missing)]).await;
    assert!(!resp.text().contains("Hidden note"), "{}", resp.text());
    resp.assert_status(403);
}

/// A member action with an invalid argument re-renders the show page. Outside development that
/// page needs `Show`: an actor granted only the action gets a `403`, never the record.
#[tokio::test]
async fn an_invalid_action_argument_never_shows_a_record_the_policy_hides() {
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        policy: Some(Grants::only(&[(
            ResourceRef::is::<Memo>,
            Some(Action::Custom("rename")),
        )])),
        ..Opts::default()
    })
    .await;
    let memo = h
        .repo
        .create_with::<Memo>(Changeset::new().put(Memo::TITLE, "Hush"))
        .await
        .unwrap();
    h.login(1).await;
    h.client
        .get(&format!("/admin/memos/{}", memo.id))
        .await
        .assert_status(403);
    let resp = h
        .post(
            &format!("/admin/memos/{}/rename", memo.id),
            &[("title", "far too long")],
        )
        .await;
    assert!(!resp.text().contains("Hush"), "{}", resp.text());
    resp.assert_status(403);
    // A valid run still works: the policy grants the action.
    h.post(
        &format!("/admin/memos/{}/rename", memo.id),
        &[("title", "Ok")],
    )
    .await
    .assert_status(303);
}

// ---- every refused write while impersonating is audited -------------------------------------------

#[tokio::test]
async fn refused_writes_while_impersonating_are_audited() {
    // An installed policy that grants nothing: the action routes ask it and it refuses.
    let h = boot(Opts {
        policy: Some(Grants::only(&[])),
        ..Opts::default()
    })
    .await;
    let n = note(&h.repo, "Locked").await;
    let theirs = task(&h.repo, "Ada task", 1).await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);

    let (sink, _guard) = capture();
    // A form page is a read: a refusal there is not a write.
    h.client.get("/admin/notes/new").await.assert_status(403);
    assert!(
        sink.audit_lines()
            .iter()
            .all(|l| !l.contains("admin write")),
        "{:#?}",
        sink.audit_lines()
    );

    h.post(&format!("/admin/notes/{}/publish", n.id), &[])
        .await
        .assert_status(403);
    h.post("/admin/notes/start", &[]).await.assert_status(403);
    h.post("/admin/notes/hide", &[("ids[]", &n.id.to_string())])
        .await
        .assert_status(403);
    // User 2 cannot see user 1's task: the update is refused before the write.
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", theirs.id),
        &[("title", "Nope")],
    )
    .await
    .assert_status(404);

    let lines = sink.audit_lines();
    let writes: Vec<&String> = lines.iter().filter(|l| l.contains("admin write")).collect();
    for (resource, operation, outcome) in [
        ("Note", "publish", "outcome=denied"),
        ("Note", "start", "outcome=denied"),
        ("Note", "hide", "outcome=denied"),
        ("Task", "update", "outcome=error:404"),
    ] {
        let line = writes
            .iter()
            .find(|l| {
                l.contains(&format!("resource={resource}"))
                    && l.contains(&format!("operation={operation}"))
            })
            .unwrap_or_else(|| panic!("no audit line for {operation}: {lines:#?}"));
        assert!(line.contains(outcome), "{line}");
        assert!(line.contains("real_actor=user:1"), "{line}");
        assert!(line.contains("acting_actor=user:2"), "{line}");
    }
}

// ---- the acting actor stays on admin routes -----------------------------------------------------

/// `Conn::actor()` returns the acting actor only on an admin route. An app route beside the
/// admin, under its base path, or the fallback still resolves the real session actor.
#[tokio::test]
async fn the_acting_actor_never_reaches_an_app_route() {
    let h = boot(Opts {
        app_routes: true,
        ..Opts::default()
    })
    .await;
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);
    h.client
        .get("/admin/tasks")
        .await
        .assert_text_contains("Acting as <strong>user 2</strong>");
    for path in ["/whoami", "/later", "/admin/tasks/report", "/no-such-page"] {
        let resp = h.client.get(path).await;
        let text = resp.text();
        assert!(
            text.contains("actor=User {") && text.contains('1'),
            "{path}: {text}"
        );
        assert!(!text.contains('2'), "{path}: {text}");
    }
}

/// The API pipeline loads a session too, but it checks CSRF and the origin only when a session
/// cookie comes with the request. A cookie-less cross-site form `POST` would pass both and act
/// as Anonymous. The admin refuses a write that the browser pipeline did not check.
#[tokio::test]
async fn a_write_under_the_api_pipeline_is_refused() {
    use tower::ServiceExt;
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state = app.state().clone();
    let raw = Router::new()
        .admin_resource::<Note>("/admin/notes")
        .layer(Extension(shared(Grants::all())));
    let router = app
        .final_router(PolicyRouter::api(raw, state))
        .await
        .unwrap();
    let request = |method: &str, body: &str| {
        axum::http::Request::builder()
            .method(method)
            .uri("/admin/notes")
            .header("host", "localhost")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    let resp = router.clone().oneshot(request("GET", "")).await.unwrap();
    assert_eq!(resp.status(), 200);
    let resp = router
        .oneshot(request("POST", "title=Sneaky"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 500);
    assert!(repo.list::<Note>().await.unwrap().is_empty());
}

// ---- an admin-only policy sees the operator -----------------------------------------------------

/// Outside development the policy answers for the acting actor, and `ctx.impersonator` names the
/// real operator. An admin-only policy lets the admin act as user 2 with user 2's rights, and
/// keeps user 2 out of the admin.
#[tokio::test]
async fn an_admin_only_policy_admits_the_operator_and_applies_the_acting_users_rights() {
    let h = boot(Opts {
        production: true,
        allow_prod: true,
        admin_only: true,
        impersonation: Some(AdminImpersonation::allow(|real: &Actor| {
            real.user_any_id() == Some(AnyId::from(1))
        })),
        ..Opts::default()
    })
    .await;
    let adas = task(&h.repo, "Ada task", 1).await;
    task(&h.repo, "Bea task", 2).await;
    let n = note(&h.repo, "Kept").await;

    // The admin acts as user 2: user 2's rows only, and user 2 owns what it creates.
    h.login(1).await;
    act_as_user(&h.client, "2").await.assert_status(303);
    let page = h.client.get("/admin/tasks").await;
    page.assert_ok();
    assert!(page.text().contains("Bea task"), "{}", page.text());
    assert!(!page.text().contains("Ada task"), "{}", page.text());
    h.post("/admin/tasks", &[("title", "By Bea")])
        .await
        .assert_status(303);
    let made = h
        .repo
        .list::<Task>()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.title == "By Bea")
        .unwrap();
    assert_eq!(made.owner_id, 2);
    h.submit(
        "patch",
        &format!("/admin/tasks/{}", adas.id),
        &[("title", "Nope")],
    )
    .await
    .assert_status(404);
    // The data question is for user 2: a note can be created, not destroyed.
    h.post("/admin/notes", &[("title", "Made")])
        .await
        .assert_status(303);
    h.submit("delete", &format!("/admin/notes/{}", n.id), &[])
        .await
        .assert_status(403);

    // As themself, the admin may destroy it.
    act(&h.client, &[("mode", "self"), ("return", "/admin/tasks")])
        .await
        .assert_status(303);
    h.submit("delete", &format!("/admin/notes/{}", n.id), &[])
        .await
        .assert_status(303);

    // User 2 cannot use the admin directly.
    h.login(2).await;
    h.client.get("/admin/tasks").await.assert_status(403);
    h.post("/admin/tasks", &[("title", "Direct")])
        .await
        .assert_status(403);
}
