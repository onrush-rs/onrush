//! The admin runs every read and write as an explicit actor, and that actor holds **its own**
//! roles (ADR 0009). An operator who is a manager and acts as a cashier is refused what a cashier
//! is refused: the roles of the operator never leak into the acting actor.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "ar_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    role: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ar_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[onrush::actions]
impl Product {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Product> {
        if actor.is_authenticated() {
            Filter::always()
        } else {
            Filter::never()
        }
    }

    #[policy(create)]
    fn may_create(actor: &Actor, _new: &Product) -> Access {
        Access::from(actor.has_role("manager"))
    }
}

async fn staff(repo: &Repo, role: &str) -> Staff {
    repo.create_with::<Staff>(
        Changeset::new()
            .put(Staff::NAME, "x")
            .put(Staff::ROLE, role),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn an_impersonated_cashier_does_not_inherit_the_role_of_the_operator() {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state: AppState = app.state().clone();
    let raw = Router::new().admin_resource::<Product>("/admin/products");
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
    let client = TestClient::from_final(router, state);

    let (boss, till) = (staff(&repo, "manager").await, staff(&repo, "cashier").await);
    client.log_in(boss.id);
    client.get("/admin/products").await.assert_ok();
    // As the manager: allowed.
    client
        .post_form("/admin/products", &[("name", "Tea")])
        .await
        .assert_status(303);
    // Act as the cashier: the same create is refused.
    client.get("/admin/products").await.assert_ok();
    client
        .post_form(
            "/admin/products/_actor",
            &[
                ("mode", "user"),
                ("user_id", &till.id.to_string()),
                ("return", "/admin/products"),
            ],
        )
        .await
        .assert_status(303);
    client.get("/admin/products").await.assert_ok();
    client
        .post_form("/admin/products", &[("name", "Coffee")])
        .await
        .assert_status(403);
    assert_eq!(repo.count::<Product>().await.unwrap(), 1);
}

/// A note that is not actor-aware: the edge `Policy` is its only gate for a write.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ar_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

/// Only an `admin` operates the admin. The data question is for the acting actor: only a
/// `cashier` writes a note.
struct AdminRoleOnly;

#[async_trait::async_trait]
impl onrush_web::authz::Policy for AdminRoleOnly {
    async fn authorize(
        &self,
        ctx: &onrush_web::authz::AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        let operator = ctx.impersonator.as_ref().unwrap_or(&ctx.actor);
        if !operator.has_role("admin") {
            return Err(Error::forbidden("admins only"));
        }
        if !ctx.actor.has_role("cashier") {
            return Err(Error::forbidden("cashiers only"));
        }
        Ok(())
    }
}

/// The edge `Policy` gets the roles of both actors: `ctx.impersonator` holds the roles of the
/// operator, and `ctx.actor` holds the roles of the acting user. Neither one is unresolved.
#[tokio::test]
async fn the_edge_policy_sees_the_roles_of_the_operator_and_of_the_acting_user() {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Note>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state: AppState = app.state().clone();
    let raw = Router::new()
        .admin_resource::<Note>("/admin/notes")
        .layer(axum::Extension(onrush_web::authz::shared(AdminRoleOnly)));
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
    let client = TestClient::from_final(router, state);

    let (admin, till) = (staff(&repo, "admin").await, staff(&repo, "cashier").await);
    // The admin as itself is no cashier: refused.
    client.log_in(admin.id);
    client.get("/admin/notes").await.assert_ok();
    client
        .post_form("/admin/notes", &[("title", "Mine")])
        .await
        .assert_status(403);
    // The admin acts as the cashier: the operator is an admin, the acting actor a cashier.
    client
        .post_form(
            "/admin/notes/_actor",
            &[
                ("mode", "user"),
                ("user_id", &till.id.to_string()),
                ("return", "/admin/notes"),
            ],
        )
        .await
        .assert_status(303);
    client.get("/admin/notes").await.assert_ok();
    client
        .post_form("/admin/notes", &[("title", "Till")])
        .await
        .assert_status(303);
    assert_eq!(repo.count::<Note>().await.unwrap(), 1);
    // The cashier alone is no admin: refused.
    client.log_in(till.id);
    client.get("/admin/notes").await.assert_ok();
    client
        .post_form("/admin/notes", &[("title", "Direct")])
        .await
        .assert_status(403);
    assert_eq!(repo.count::<Note>().await.unwrap(), 1);
}
