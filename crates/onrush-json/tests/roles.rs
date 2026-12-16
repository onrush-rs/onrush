//! Role rules in `#[policy]` through the JSON API (ADR 0009). The roles are read from the
//! `Staff` table by the claims source of the repo, once for each request. The data layer decides,
//! so a resource with role policies needs no edge `Policy`. An installed edge `Policy` sees the
//! same roles (`ctx.actor.has_role`), with no database read of its own.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Claims, Config};
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "rj_staff"]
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
#[table = "rj_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    archived: bool,
}

#[actions]
impl Product {
    /// Archive a product.
    #[action(many)]
    fn archive(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Product::ARCHIVED, true))
    }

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

    #[policy(destroy)]
    fn may_destroy(actor: &Actor, _product: &Product) -> Access {
        Access::from(actor.has_role("manager"))
    }

    #[policy(action = archive)]
    fn may_archive(actor: &Actor, _product: &Product) -> Access {
        Access::from(actor.has_role("manager"))
    }
}

/// An edge gate that reads the roles from the context: no managers on the weekend.
struct NoOwners;

#[async_trait::async_trait]
impl Policy for NoOwners {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        if ctx.actor.has_role("owner") {
            Err(onrush_core::Error::forbidden("owners use the back office"))
        } else {
            Ok(())
        }
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState, edge: bool) -> axum::Router {
    let router = JsonApi::new()
        .resource::<Product>("/api/products")
        .into_router();
    let router = if edge {
        router.layer(axum::Extension(shared(NoOwners)))
    } else {
        router
    };
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state)
}

async fn staff(state: &AppState, role: &str) -> (String, String) {
    let row = state
        .repo()
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "x")
                .put(Staff::ROLE, role),
        )
        .await
        .unwrap();
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, row.id.to_string());
    let token = s.csrf_token();
    (
        format!(
            "{}={}",
            onrush_web::session::cookie_name(false),
            s.sign(&Config::for_test().secret_key_base)
        ),
        token,
    )
}

async fn send(
    app: &axum::Router,
    who: &(String, String),
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", &who.0)
        .header("X-CSRF-Token", &who.1);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn one_role_rule_gates_crud_and_actions_with_no_edge_policy() {
    let st = state().await;
    let app = app(st.clone(), false);
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);

    // A cashier cannot create (403) and sees nothing new.
    let (code, _) = send(
        &app,
        &till,
        "POST",
        "/api/products",
        Some(json!({"name": "Tea"})),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, made) = send(
        &app,
        &boss,
        "POST",
        "/api/products",
        Some(json!({"name": "Tea"})),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_string();

    // Reads are open to staff. Writes by role.
    let (code, list) = send(&app, &till, "GET", "/api/products", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (code, _) = send(
        &app,
        &till,
        "POST",
        &format!("/api/products/{id}/archive"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, _) = send(&app, &till, "DELETE", &format!("/api/products/{id}"), None).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let (code, _) = send(
        &app,
        &till,
        "POST",
        "/api/products/archive",
        Some(json!({"ids": [id]})),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let archived = |st: &AppState, id: &str| {
        let (st, id) = (st.clone(), id.parse::<Uuid>().unwrap());
        async move {
            st.repo()
                .fetch::<Product>(id)
                .await
                .unwrap()
                .unwrap()
                .archived
        }
    };
    assert!(!archived(&st, &id).await);

    let (code, row) = send(
        &app,
        &boss,
        "POST",
        &format!("/api/products/{id}/archive"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{row}");
    assert!(archived(&st, &id).await);
    let (code, _) = send(&app, &boss, "DELETE", &format!("/api/products/{id}"), None).await;
    assert_eq!(code, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_edge_policy_reads_the_roles_from_the_context() {
    let st = state().await;
    let app = app(st.clone(), true);
    let (owner, boss) = (
        staff(&st, "owner manager").await,
        staff(&st, "manager").await,
    );
    let (code, body) = send(&app, &owner, "GET", "/api/products", None).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, _) = send(&app, &boss, "GET", "/api/products", None).await;
    assert_eq!(code, StatusCode::OK);
}
