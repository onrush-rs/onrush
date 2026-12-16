//! Nested admin pages: a `#[rush(parent)]` child under its parent, end to end through the real
//! pipeline. Every read and write runs as the acting actor through `under::<Parent>(id)`.

use std::sync::{Arc, Mutex};

use axum::{Extension, Router};
use onrush::prelude::*;
use onrush_admin::{AdminResources, allow_in_production};
use onrush_core::{Action, AnyId, Environment};
use onrush_orm::uuid::Uuid;
use onrush_test::{TestClient, TestResponse};
use onrush_web::AppState;
use onrush_web::authz::{AuthzContext, Policy, shared};

/// A project. Actor-aware: its owner reads it, nobody else does.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nest_projects"]
struct Project {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

/// A remark on a project. Not actor-aware: the edge policy gates its writes.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nest_remarks"]
struct Remark {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    body: String,
    #[rush(readonly)]
    resolved: bool,
    #[rush(parent)]
    #[index]
    project_id: Uuid,
    #[belongs_to(key = project_id, references = id)]
    project: BelongsTo<Project>,
}

#[onrush::actions]
impl Remark {
    /// Resolve the remark.
    #[action(many)]
    fn resolve(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Remark::RESOLVED, true))
    }

    /// Note a remark.
    #[action]
    fn note() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Remark::BODY, "noted"))
    }
}

/// A parent-scoped child with an owner rule of its own.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nest_todos"]
struct Todo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
    #[rush(parent)]
    #[index]
    project_id: Uuid,
    #[belongs_to(key = project_id, references = id)]
    project: BelongsTo<Project>,
}

/// A second parent type, to prove a child names exactly one parent.
#[derive(Clone, toasty::Model, Resource)]
#[table = "nest_others"]
struct Other {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

/// Grants everything and records the acting actor and the impersonator it was asked about.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<Asked>>>);

/// Resource, action, acting actor, impersonator.
type Asked = (String, Action, Actor, Option<Actor>);

#[async_trait::async_trait]
impl Policy for Seen {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: onrush_web::authz::ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .push((resource.to_string(), action, ctx.actor, ctx.impersonator));
        Ok(())
    }
}

/// Grants everything except the listed (resource, action) pairs.
#[derive(Clone, Default)]
struct Deny(Vec<(&'static str, Action)>);

#[async_trait::async_trait]
impl Policy for Deny {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        resource: onrush_web::authz::ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        if self
            .0
            .iter()
            .any(|(r, a)| *r == resource.name() && *a == action)
        {
            return Err(Error::forbidden("denied by the test policy"));
        }
        Ok(())
    }
}

struct H {
    client: TestClient,
    repo: Repo,
}

async fn boot(policy: Option<Seen>, production: bool) -> H {
    boot_with(policy.map(shared), production).await
}

async fn boot_with(policy: Option<onrush_web::authz::SharedPolicy>, production: bool) -> H {
    let repo = Repo::builder()
        .register::<Project>()
        .register::<Remark>()
        .register::<Todo>()
        .register::<Other>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    // A production config must use the system clock.
    config.clock = onrush_core::Clock::system();
    config.environment = if production {
        Environment::Production
    } else {
        Environment::Development
    };
    let mut app = Onrush::new(config, repo.clone());
    if production {
        app = app.manage(allow_in_production());
    }
    let app = app.startup().await.unwrap();
    let state: AppState = app.state().clone();
    let mut raw = Router::new().admin_resource_nested::<Project>("/admin/projects", |nest| {
        nest.child::<Remark>("/remarks").child::<Todo>("/todos")
    });
    if let Some(p) = policy {
        raw = raw.layer(Extension(p));
    }
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let router = router.layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.headers_mut()
                .entry(axum::http::header::HOST)
                .or_insert(axum::http::HeaderValue::from_static("localhost"));
            next.run(req).await
        },
    ));
    H {
        client: TestClient::from_final(router, state),
        repo,
    }
}

impl H {
    async fn login(&self, id: i64) {
        self.client.log_in(id);
        self.client.get("/admin/projects").await;
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.client.post_form(path, fields).await
    }

    async fn submit(&self, method: &str, path: &str, fields: &[(&str, &str)]) -> TestResponse {
        self.client.submit(method, path, fields).await
    }

    async fn project(&self, name: &str, owner: i64) -> Project {
        self.repo
            .create_with::<Project>(
                Changeset::new()
                    .put(Project::NAME, name)
                    .put(Project::OWNER_ID, owner),
            )
            .await
            .unwrap()
    }

    async fn remark(&self, project: &Project, body: &str) -> Remark {
        self.repo
            .create_with::<Remark>(
                Changeset::new()
                    .put(Remark::BODY, body)
                    .put(Remark::PROJECT_ID, project.id),
            )
            .await
            .unwrap()
    }

    async fn remarks(&self) -> Vec<Remark> {
        let mut all = self.repo.list::<Remark>().await.unwrap();
        all.sort_by(|a, b| a.body.cmp(&b.body));
        all
    }
}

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

#[tokio::test]
async fn a_child_is_listed_created_edited_and_destroyed_under_its_parent() {
    let h = boot(Some(Seen::default()), false).await;
    let p = h.project("Alpha", 1).await;
    let seeded = h.remark(&p, "first").await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/remarks", p.id);

    h.client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains("first");
    h.client.get(&format!("{base}/new")).await.assert_ok();
    h.post(&base, &[("body", "second")])
        .await
        .assert_status(303);
    assert_eq!(h.remarks().await.len(), 2);

    h.client
        .get(&format!("{base}/{}", seeded.id))
        .await
        .assert_ok()
        .assert_text_contains("first");
    h.client
        .get(&format!("{base}/{}/edit", seeded.id))
        .await
        .assert_ok();
    h.submit(
        "patch",
        &format!("{base}/{}", seeded.id),
        &[("body", "edited")],
    )
    .await
    .assert_status(303);
    assert_eq!(
        h.repo
            .fetch::<Remark>(seeded.id)
            .await
            .unwrap()
            .unwrap()
            .body,
        "edited"
    );
    // A bad value re-renders with a 422.
    h.submit(
        "patch",
        &format!("{base}/{}", seeded.id),
        &[("body", "this body is far too long to fit")],
    )
    .await
    .assert_status(422);

    h.submit("delete", &format!("{base}/{}", seeded.id), &[])
        .await
        .assert_status(303);
    assert_eq!(h.remarks().await.len(), 1);
}

#[tokio::test]
async fn another_parents_child_is_404_on_every_route() {
    let h = boot(Some(Seen::default()), false).await;
    let mine = h.project("Mine", 1).await;
    let other = h.project("Other", 1).await;
    let theirs = h.remark(&other, "theirs").await;
    h.login(1).await;
    let wrong = format!("/admin/projects/{}/remarks/{}", mine.id, theirs.id);

    h.client.get(&wrong).await.assert_status(404);
    h.client
        .get(&format!("{wrong}/edit"))
        .await
        .assert_status(404);
    h.submit("patch", &wrong, &[("body", "hijack")])
        .await
        .assert_status(404);
    h.submit("delete", &wrong, &[]).await.assert_status(404);
    h.post(&format!("{wrong}/resolve"), &[])
        .await
        .assert_status(404);
    let row = h.repo.fetch::<Remark>(theirs.id).await.unwrap().unwrap();
    assert_eq!((row.body.as_str(), row.resolved), ("theirs", false));
    // The child index of `mine` does not list it either.
    let list = h
        .client
        .get(&format!("/admin/projects/{}/remarks", mine.id))
        .await;
    assert!(!list.text().contains("theirs"));
}

#[tokio::test]
async fn a_hidden_or_missing_parent_is_404_before_the_child_is_touched() {
    let h = boot(Some(Seen::default()), false).await;
    let hidden = h.project("Bea's", 2).await;
    let child = h.remark(&hidden, "secret remark").await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/remarks", hidden.id);

    let index = h.client.get(&base).await;
    index.assert_status(404);
    assert!(!index.text().contains("secret remark"));
    // The 404 renders inside the admin chrome, so the banner and reset control stay.
    index.assert_text_contains("Acting as");
    h.client
        .get(&format!("{base}/new"))
        .await
        .assert_status(404);
    h.client
        .get(&format!("{base}/{}", child.id))
        .await
        .assert_status(404);
    h.post(&base, &[("body", "nope")]).await.assert_status(404);
    h.submit("delete", &format!("{base}/{}", child.id), &[])
        .await
        .assert_status(404);
    assert_eq!(h.remarks().await.len(), 1);
    h.client
        .get(&format!("/admin/projects/{}/remarks", Uuid::nil()))
        .await
        .assert_status(404);
    h.client
        .get("/admin/projects/not-a-uuid/remarks")
        .await
        .assert_status(404);
}

#[tokio::test]
async fn create_stamps_the_parent_and_ignores_a_submitted_key() {
    let h = boot(Some(Seen::default()), false).await;
    let p = h.project("Alpha", 1).await;
    let q = h.project("Beta", 1).await;
    h.login(1).await;
    let forged = q.id.to_string();
    h.post(
        &format!("/admin/projects/{}/remarks", p.id),
        &[("body", "stamped"), ("project_id", forged.as_str())],
    )
    .await
    .assert_status(303);
    let rows = h.remarks().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].project_id, p.id);
    // An update cannot move the child to another parent either.
    h.submit(
        "patch",
        &format!("/admin/projects/{}/remarks/{}", p.id, rows[0].id),
        &[("body", "still here"), ("project_id", forged.as_str())],
    )
    .await;
    let row = h.repo.fetch::<Remark>(rows[0].id).await.unwrap().unwrap();
    assert_eq!(row.project_id, p.id);
}

#[tokio::test]
async fn a_child_action_runs_under_the_parent() {
    let h = boot(Some(Seen::default()), false).await;
    let p = h.project("Alpha", 1).await;
    let r = h.remark(&p, "open").await;
    h.login(1).await;
    h.client
        .get(&format!("/admin/projects/{}/remarks/{}", p.id, r.id))
        .await
        .assert_ok()
        .assert_text_contains("Resolve");
    h.post(
        &format!("/admin/projects/{}/remarks/{}/resolve", p.id, r.id),
        &[],
    )
    .await
    .assert_status(303);
    assert!(
        h.repo
            .fetch::<Remark>(r.id)
            .await
            .unwrap()
            .unwrap()
            .resolved
    );
}

#[tokio::test]
async fn pages_link_between_parent_and_child_and_the_picker_returns_to_the_child() {
    let h = boot(Some(Seen::default()), false).await;
    let p = h.project("Alpha", 1).await;
    h.login(1).await;
    let show = h.client.get(&format!("/admin/projects/{}", p.id)).await;
    show.assert_ok()
        .assert_text_contains(&format!("/admin/projects/{}/remarks", p.id))
        .assert_text_contains(&format!("/admin/projects/{}/todos", p.id));
    let child = h
        .client
        .get(&format!("/admin/projects/{}/remarks", p.id))
        .await;
    child
        .assert_ok()
        .assert_text_contains(&format!("href=\"/admin/projects/{}\"", p.id))
        .assert_text_contains("action=\"/admin/projects/_actor\"")
        .assert_text_contains(&format!(
            "name=\"return\" value=\"/admin/projects/{}/remarks\"",
            p.id
        ));
    // A page other than the index returns to the child index, not to the parent list.
    h.client
        .get(&format!("/admin/projects/{}/remarks/new", p.id))
        .await
        .assert_ok()
        .assert_text_contains(&format!(
            "name=\"return\" value=\"/admin/projects/{}/remarks\"",
            p.id
        ));
}

#[tokio::test]
async fn impersonating_a_user_who_cannot_see_the_parent_hides_the_child() {
    let h = boot(Some(Seen::default()), false).await;
    let p = h.project("Alpha", 1).await;
    h.remark(&p, "visible to one").await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/remarks", p.id);
    h.client.get(&base).await.assert_ok();
    h.post(
        "/admin/projects/_actor",
        &[("mode", "user"), ("user_id", "2"), ("return", &base)],
    )
    .await
    .assert_status(303);
    let page = h.client.get(&base).await;
    page.assert_status(404);
    assert!(!page.text().contains("visible to one"));
    h.post(
        "/admin/projects/_actor",
        &[("mode", "self"), ("return", &base)],
    )
    .await
    .assert_status(303);
    h.client.get(&base).await.assert_ok();
}

#[tokio::test]
async fn a_non_actor_aware_child_needs_the_edge_policy_and_the_policy_sees_the_actors() {
    // No policy: the write is refused, the read is not (development).
    let h = boot(None, false).await;
    let p = h.project("Alpha", 1).await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/remarks", p.id);
    let index = h.client.get(&base).await;
    index.assert_ok();
    // The index does not offer `New`, since the create would be refused.
    assert!(!index.text().contains("New remark"), "{}", index.text());
    h.post(&base, &[("body", "x")]).await.assert_status(403);
    assert!(h.remarks().await.is_empty());

    // With a policy, it sees the acting actor and the real operator, and the write is audited.
    let seen = Seen::default();
    let h = boot(Some(seen.clone()), false).await;
    let p = h.project("Bea's", 2).await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/remarks", p.id);
    h.post(
        "/admin/projects/_actor",
        &[("mode", "user"), ("user_id", "2"), ("return", &base)],
    )
    .await
    .assert_status(303);
    let (sink, _guard) = capture();
    h.post(&base, &[("body", "by bea")])
        .await
        .assert_status(303);
    let seen = seen.0.lock().unwrap();
    assert!(
        seen.iter().any(|(r, a, actor, by)| {
            r == "Remark"
                && *a == Action::Create
                && *actor == Actor::user(2)
                && *by == Some(Actor::user(1))
        }),
        "{seen:?}"
    );
    let audit: Vec<String> = sink
        .0
        .lock()
        .unwrap()
        .split(|b| *b == b'\n')
        .map(|l| String::from_utf8_lossy(l).replace('"', ""))
        .filter(|l| l.contains("admin write"))
        .collect();
    assert!(
        audit.iter().any(|l| l.contains("resource=Remark")
            && l.contains("operation=create")
            && l.contains("real_actor=user:1")
            && l.contains("acting_actor=user:2")
            && l.contains("outcome=ok")),
        "{audit:#?}"
    );
}

#[tokio::test]
async fn an_actor_aware_child_keeps_its_owner_rule_under_the_parent() {
    let h = boot(None, false).await;
    let p = h.project("Shared", 1).await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/todos", p.id);
    h.post(&base, &[("title", "mine")]).await.assert_status(303);
    let todos = h.repo.list::<Todo>().await.unwrap();
    assert_eq!(todos.len(), 1);
    assert_eq!((todos[0].owner_id, todos[0].project_id), (1, p.id));
    // Another user cannot read the parent (owned by 1), so the child is hidden as well.
    h.client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains("mine");
    h.post(
        "/admin/projects/_actor",
        &[("mode", "user"), ("user_id", "2"), ("return", &base)],
    )
    .await;
    h.client.get(&base).await.assert_status(404);
}

#[tokio::test]
async fn production_gates_nested_pages_like_flat_ones() {
    let h = boot(Some(Seen::default()), true).await;
    let p = h.project("Alpha", 1).await;
    h.login(1).await;
    // The admin is open (opt-in) and the policy grants: pages work.
    h.client
        .get(&format!("/admin/projects/{}/remarks", p.id))
        .await
        .assert_ok();
    // Without the opt-in the nested route is 404, as the flat ones are.
    let repo = h.repo.clone();
    let app = Onrush::new(
        {
            let mut c = Config::for_test();
            c.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
            c.environment = Environment::Production;
            c.clock = onrush_core::Clock::system();
            c
        },
        repo,
    )
    .startup()
    .await
    .unwrap();
    let state = app.state().clone();
    let raw = Router::new()
        .admin_resource_nested::<Project>("/admin/projects", |n| n.child::<Remark>("/remarks"))
        .layer(Extension(shared(Seen::default())));
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let client = TestClient::from_final(router, state);
    client.log_in(1);
    client
        .get(&format!("/admin/projects/{}/remarks", p.id))
        .await
        .assert_status(404);
}

fn panic_message(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let err = std::panic::catch_unwind(f).unwrap_err();
    err.downcast_ref::<String>()
        .cloned()
        .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

#[test]
fn a_flat_mount_of_a_child_is_refused_and_points_to_the_nested_form() {
    let msg = panic_message(|| {
        let _ = Router::<AppState>::new().admin_resource::<Remark>("/admin/remarks");
    });
    assert!(
        msg.contains("project_id") && msg.contains("admin_resource_nested"),
        "{msg}"
    );
}

#[test]
fn a_child_must_name_the_parent_it_is_mounted_under() {
    let msg = panic_message(|| {
        let _ = Router::<AppState>::new()
            .admin_resource_nested::<Other>("/admin/others", |n| n.child::<Remark>("/remarks"));
    });
    assert!(msg.contains("Project") && msg.contains("Other"), "{msg}");
    let msg = panic_message(|| {
        let _ = Router::<AppState>::new()
            .admin_resource_nested::<Project>("/admin/projects", |n| n.child::<Other>("/others"));
    });
    assert!(msg.contains("no #[rush(parent)]"), "{msg}");
}

#[test]
fn only_one_level_is_mounted() {
    // A parent that is itself a child cannot be a parent: it refuses the flat mount first.
    let msg = panic_message(|| {
        let _ = Router::<AppState>::new()
            .admin_resource_nested::<Remark>("/admin/remarks", |n| n.child::<Todo>("/todos"));
    });
    assert!(msg.contains("#[rush(parent)]"), "{msg}");
}

#[tokio::test]
async fn production_asks_the_policy_about_the_parent_and_the_child_reads() {
    // The policy refuses `Show` on the parent: every child page is refused, reads included.
    let h = boot_with(Some(shared(Deny(vec![("Project", Action::Show)]))), true).await;
    let p = h.project("Alpha", 1).await;
    let r = h.remark(&p, "kept").await;
    h.login(1).await;
    let base = format!("/admin/projects/{}/remarks", p.id);
    let page = h.client.get(&base).await;
    page.assert_status(403);
    assert!(!page.text().contains("kept"));
    h.client
        .get(&format!("{base}/{}", r.id))
        .await
        .assert_status(403);
    h.post(&base, &[("body", "x")]).await.assert_status(403);
    h.post(&format!("{base}/{}/resolve", r.id), &[])
        .await
        .assert_status(403);
    assert_eq!(h.remarks().await.len(), 1);
    assert!(!h.remarks().await[0].resolved);

    // The policy refuses `List` on the child: its index is refused in production.
    let h = boot_with(Some(shared(Deny(vec![("Remark", Action::List)]))), true).await;
    let p = h.project("Alpha", 1).await;
    h.remark(&p, "listed").await;
    h.login(1).await;
    let page = h
        .client
        .get(&format!("/admin/projects/{}/remarks", p.id))
        .await;
    page.assert_status(403);
    assert!(!page.text().contains("listed"));
}

#[tokio::test]
async fn a_refused_write_hides_its_control_on_a_nested_page() {
    let h = boot_with(
        Some(shared(Deny(vec![
            ("Remark", Action::Update),
            ("Remark", Action::Destroy),
        ]))),
        false,
    )
    .await;
    let p = h.project("Alpha", 1).await;
    let r = h.remark(&p, "open").await;
    h.login(1).await;
    let member = format!("/admin/projects/{}/remarks/{}", p.id, r.id);
    let show = h.client.get(&member).await;
    show.assert_ok();
    let text = show.text();
    assert!(!text.contains(">Edit</a>"), "{text}");
    assert!(!text.contains("_method\" value=\"DELETE\""), "{text}");
    h.submit("delete", &member, &[]).await.assert_status(403);
    assert_eq!(h.remarks().await.len(), 1);
}

#[tokio::test]
async fn collection_and_bulk_actions_stay_under_the_parent() {
    let h = boot(Some(Seen::default()), false).await;
    let mine = h.project("Mine", 1).await;
    let other = h.project("Other", 1).await;
    let hidden = h.project("Bea's", 2).await;
    let a = h.remark(&mine, "a").await;
    let theirs = h.remark(&other, "theirs").await;
    h.login(1).await;
    // A page with a form caches the CSRF token. A flash renews the session cookie, so each
    // post below reads the page again first.
    let index = format!("/admin/projects/{}/remarks", mine.id);
    let prime = || async {
        h.client.get(&index).await.assert_ok();
    };
    prime().await;

    // The collection action stamps the parent; a hidden parent is a 404 and creates nothing.
    h.post(&format!("/admin/projects/{}/remarks/note", mine.id), &[])
        .await
        .assert_status(303);
    let noted: Vec<_> = h
        .remarks()
        .await
        .into_iter()
        .filter(|r| r.body == "noted")
        .collect();
    assert_eq!(noted.len(), 1);
    assert_eq!(noted[0].project_id, mine.id);
    prime().await;
    h.post(&format!("/admin/projects/{}/remarks/note", hidden.id), &[])
        .await
        .assert_status(404);
    assert_eq!(h.remarks().await.len(), 3);

    // The bulk action refuses a row of another parent, all or nothing.
    let bulk = format!("/admin/projects/{}/remarks/resolve", mine.id);
    let (a_id, theirs_id) = (a.id.to_string(), theirs.id.to_string());
    prime().await;
    h.post(
        &bulk,
        &[("ids[]", a_id.as_str()), ("ids[]", theirs_id.as_str())],
    )
    .await
    .assert_status(404);
    assert!(h.remarks().await.iter().all(|r| !r.resolved));
    prime().await;
    h.post(&bulk, &[("ids[]", a_id.as_str())])
        .await
        .assert_status(303);
    let a = h.repo.fetch::<Remark>(a.id).await.unwrap().unwrap();
    assert!(a.resolved);
    // A hidden parent is a 404 for the bulk route too.
    prime().await;
    h.post(
        &format!("/admin/projects/{}/remarks/resolve", hidden.id),
        &[("ids[]", theirs_id.as_str())],
    )
    .await
    .assert_status(404);
    assert!(
        !h.repo
            .fetch::<Remark>(theirs.id)
            .await
            .unwrap()
            .unwrap()
            .resolved
    );
}

#[test]
#[should_panic(expected = "child segment must start with `/`")]
fn a_malformed_child_segment_panics_at_boot() {
    let _ = Router::<AppState>::new()
        .admin_resource_nested::<Project>("/admin/projects", |n| n.child::<Remark>("remarks"));
}

#[test]
fn a_child_segment_that_overlaps_a_parent_route_panics_at_boot() {
    for segment in ["/edit", "/remarks"] {
        let msg = panic_message(move || {
            let _ = Router::<AppState>::new()
                .admin_resource_nested::<Project>("/admin/projects", |n| {
                    n.child::<Remark>("/remarks").child::<Remark>(segment)
                });
        });
        assert!(msg.contains("already a route"), "{segment}: {msg}");
    }
}

/// `sign_in_required` on a resource that no actor scope reaches: the admin would read it
/// trusted (under the edge `Policy`), so the flag would refuse nobody. Refused at boot.
#[derive(Clone, toasty::Model, Resource)]
#[table = "admin_plain_gated"]
#[rush(sign_in_required)]
struct PlainGated {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[test]
#[should_panic(expected = "has #[rush(sign_in_required)] but is not actor-aware")]
fn sign_in_required_on_a_trusted_resource_panics_at_boot() {
    let _ = Router::<AppState>::new().admin_resource::<PlainGated>("/admin/plain");
}
