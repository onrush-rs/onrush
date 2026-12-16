//! The admin under `Config::for_test()`: the recipe of `docs/src/testing.md`.
//!
//! Nothing here adds a `Host` header, a CSRF shim or a `refs()` helper. `TestClient` sends
//! `Host: localhost`, keeps the CSRF token, and takes owned pairs.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use onrush_web::AppState;

/// A chore.
#[derive(Clone, toasty::Model, Resource)]
#[table = "te_chores"]
#[rush(audited)]
struct Chore {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

async fn boot(configure: impl FnOnce(&mut Config)) -> (TestClient, Repo) {
    boot_with(configure, false).await
}

async fn boot_with(configure: impl FnOnce(&mut Config), allow_prod: bool) -> (TestClient, Repo) {
    boot_full(configure, allow_prod, false).await
}

/// Only user 1 operates the admin (the operator, not the acting actor).
struct OnlyUserOne;

#[async_trait::async_trait]
impl onrush_web::authz::Policy for OnlyUserOne {
    async fn authorize(
        &self,
        ctx: &onrush_web::authz::AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        let operator = ctx.impersonator.as_ref().unwrap_or(&ctx.actor);
        if operator.is(1_i64) {
            Ok(())
        } else {
            Err(Error::forbidden("admins only"))
        }
    }
}

async fn boot_full(
    configure: impl FnOnce(&mut Config),
    allow_prod: bool,
    with_policy: bool,
) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Chore>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    configure(&mut config);
    let mut app = Onrush::new(config, repo.clone());
    if allow_prod {
        app = app.manage(onrush_admin::allow_in_production());
    }
    let app = app.startup().await.unwrap();
    let state: AppState = app.state().clone();
    let mut raw = Router::new().admin_resource::<Chore>("/admin/chores");
    if with_policy {
        raw = raw.layer(axum::Extension(onrush_web::authz::shared(OnlyUserOne)));
    }
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    (TestClient::from_final(router, state), repo)
}

#[tokio::test]
async fn the_admin_opens_under_the_test_environment() {
    let (client, _) = boot(|_| {}).await;
    client.log_in(1);
    client
        .get("/admin/chores")
        .await
        .assert_ok()
        .assert_text_contains("Acting as");
}

/// An installed edge `Policy` is asked under `Config::for_test()`, as in production, so a test can
/// check that only admins open the back office. With no `Policy` the admin stays open (the test above).
#[tokio::test]
async fn an_installed_edge_policy_decides_the_admin_in_a_test() {
    let (client, _) = boot_full(|_| {}, false, true).await;
    client.log_in(1);
    client.get("/admin/chores").await.assert_ok();
    let other = client.new_browser();
    other.log_in(2);
    other.get("/admin/chores").await.assert_status(403);
    other
        .post_form("/admin/chores", &[("title", "Sneaky")])
        .await
        .assert_status(403);
}

#[tokio::test]
async fn a_test_environment_request_with_a_foreign_host_is_refused_with_a_reason() {
    let (client, _) = boot(|_| {}).await;
    let client = client.with_host("attacker.invalid");
    let resp = client.get("/admin/chores").await;
    resp.assert_status(403);
    assert!(resp.text().contains("Host"), "{}", resp.text());
    assert!(resp.text().contains("localhost"), "{}", resp.text());
}

#[tokio::test]
async fn production_still_answers_404() {
    let (client, _) = boot(|c| {
        c.environment = Environment::Production;
        c.clock = onrush_core::Clock::system();
        c.secret_key_base = "prod-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
        c.database_url = "sqlite:prod-never-opened.db".to_string();
    })
    .await;
    client.get("/admin/chores").await.assert_status(404);
}

/// `RUSH_ENV=test` without `Config::for_test()` (a deployed staging server): the admin stays
/// closed. A loopback `Host` does not open it, because a remote client can send one.
#[tokio::test]
async fn the_test_environment_without_the_harness_marker_answers_404() {
    let (client, _) = boot(|c| c.test_harness = false).await;
    client.log_in(1);
    client.get("/admin/chores").await.assert_status(404);
    client
        .request("GET", "/admin/chores", &[("host", "127.0.0.1")], "")
        .await
        .assert_status(404);
}

/// With the production opt-in, such a server follows the production rules: no impersonation
/// without `AdminImpersonation`, and no page without an edge `Policy`.
#[tokio::test]
async fn the_test_environment_without_the_marker_follows_the_production_rules() {
    let (client, _) = boot_with(|c| c.test_harness = false, true).await;
    client.log_in(1);
    let page = client.get("/admin/chores").await;
    assert_ne!(
        page.status(),
        200,
        "no edge Policy, no page: {}",
        page.text()
    );
    client
        .post_form(
            "/admin/chores/_actor",
            &[
                ("mode", "user"),
                ("user_id", "2"),
                ("return", "/admin/chores"),
            ],
        )
        .await
        .assert_status(403);
}

/// The recipe: sign in, open the admin, act as another user, submit an admin form with owned
/// pairs, and read the real operator from the audit trail.
#[tokio::test]
async fn open_act_as_another_user_submit_and_read_the_impersonator() {
    let (client, repo) = boot(|_| {}).await;
    client.log_in(1);
    client.get("/admin/chores").await.assert_ok();

    // Act as user 2. The reply is a redirect; `post_form` works right after, with no refresh.
    client
        .post_form(
            "/admin/chores/_actor",
            &[
                ("mode", "user"),
                ("user_id", "2"),
                ("return", "/admin/chores"),
            ],
        )
        .await
        .assert_status(303);
    client
        .get("/admin/chores")
        .await
        .assert_text_contains("Acting as");

    let fields = vec![("title".to_string(), format!("Chore {}", 1))];
    client
        .post_fields("/admin/chores", fields)
        .await
        .assert_status(303);

    let chores = repo.list::<Chore>().await.unwrap();
    assert_eq!(chores.len(), 1);
    assert_eq!(chores[0].owner_id, 2, "the row belongs to the acting user");
    let log = repo.audit_log::<Chore>(chores[0].id).await.unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].actor.user_id(), Some("2"));
    assert_eq!(log[0].impersonator.as_deref(), Some("1"));
}
