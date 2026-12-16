//! Typed claims through the JSON API (ADR 0049): a read rule limits a user to the shops in its
//! claims. The claims source reads them from the `Staff` table once for each request. An edge
//! `Policy` sees the same claims in `ctx.actor`.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, ClaimKey, Claims, Config};
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, shared};
use serde_json::Value;
use tower::ServiceExt;

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

#[derive(Clone, toasty::Model, Resource)]
#[table = "tj_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    // The shop uuids of the user, separated by spaces.
    #[rush(readonly)]
    shops: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "tj_goods"]
struct Good {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    shop_id: Uuid,
}

#[actions]
impl Good {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Good> {
        Good::SHOP_ID.is_in(actor.claims_of(SHOP))
    }
}

/// An edge gate that reads a claim from the context: the shop "closed" is off limits.
struct Closed(Uuid);

#[async_trait::async_trait]
impl Policy for Closed {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        if ctx.actor.has_claim(SHOP, self.0) {
            Err(onrush_core::Error::forbidden("that shop is closed"))
        } else {
            Ok(())
        }
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Good>()
        .claims_from::<Staff>(|staff| {
            Claims::none().with_all(
                SHOP,
                staff
                    .shops
                    .split_whitespace()
                    .filter_map(|s| s.parse::<Uuid>().ok()),
            )
        })
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState, closed: Option<Uuid>) -> axum::Router {
    let router = JsonApi::new().resource::<Good>("/api/goods").into_router();
    let router = match closed {
        Some(shop) => router.layer(axum::Extension(shared(Closed(shop)))),
        None => router,
    };
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state)
}

async fn staff(state: &AppState, shops: &[Uuid]) -> String {
    let shops: Vec<String> = shops.iter().map(Uuid::to_string).collect();
    let row = state
        .repo()
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "x")
                .put(Staff::SHOPS, shops.join(" ")),
        )
        .await
        .unwrap();
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, row.id.to_string());
    format!(
        "{}={}",
        onrush_web::session::cookie_name(false),
        s.sign(&Config::for_test().secret_key_base)
    )
}

async fn get(app: &axum::Router, cookie: &str, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .uri(uri)
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn good(st: &AppState, shop: Uuid, name: &str) -> Uuid {
    st.repo()
        .create_with::<Good>(
            Changeset::new()
                .put(Good::NAME, name)
                .put(Good::SHOP_ID, shop),
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn a_claim_limits_the_json_reads() {
    let st = state().await;
    let app = app(st.clone(), None);
    let (north, south) = (Uuid::new_v4(), Uuid::new_v4());
    good(&st, north, "n").await;
    let hidden = good(&st, south, "s").await;
    let manager = staff(&st, &[north]).await;
    let nobody = staff(&st, &[]).await;

    let (code, list) = get(&app, &manager, "/api/goods").await;
    assert_eq!(code, StatusCode::OK, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{list}");
    assert_eq!(items[0]["name"], "n");
    // A row of another shop is hidden: 404, never 403.
    let (code, _) = get(&app, &manager, &format!("/api/goods/{hidden}")).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    // No claim, no row.
    let (code, list) = get(&app, &nobody, "/api/goods").await;
    assert_eq!(code, StatusCode::OK);
    assert!(list["items"].as_array().unwrap().is_empty(), "{list}");
}

#[tokio::test]
async fn an_edge_policy_reads_the_claims_from_the_context() {
    let st = state().await;
    let shop = Uuid::new_v4();
    let app = app(st.clone(), Some(shop));
    let closed = staff(&st, &[shop]).await;
    let open = staff(&st, &[Uuid::new_v4()]).await;
    let (code, body) = get(&app, &closed, "/api/goods").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{body}");
    let (code, _) = get(&app, &open, "/api/goods").await;
    assert_eq!(code, StatusCode::OK);
}
