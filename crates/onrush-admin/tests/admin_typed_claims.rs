//! The admin acts as an explicit actor, and that actor holds **its own** typed claims
//! (ADR 0049). An operator with no shop who acts as a manager of one shop sees that shop only.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

#[derive(Clone, toasty::Model, Resource)]
#[table = "atc_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    shop_id: Option<Uuid>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "atc_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    shop_id: Uuid,
}

#[onrush::actions]
impl Product {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Product> {
        Product::SHOP_ID.is_in(actor.claims_of(SHOP))
    }
}

#[tokio::test]
async fn an_impersonated_manager_holds_the_claims_of_the_acting_user() {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .claims_from::<Staff>(|staff| Claims::none().with_all(SHOP, staff.shop_id))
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

    let (north, south) = (Uuid::new_v4(), Uuid::new_v4());
    for (shop, name) in [(north, "Northtea"), (south, "Southtea")] {
        repo.create_with::<Product>(
            Changeset::new()
                .put(Product::NAME, name)
                .put(Product::SHOP_ID, shop),
        )
        .await
        .unwrap();
    }
    let operator = repo
        .create_with::<Staff>(Changeset::new().put(Staff::NAME, "op"))
        .await
        .unwrap();
    let manager = repo
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "mgr")
                .put(Staff::SHOP_ID, Some(north)),
        )
        .await
        .unwrap();

    client.log_in(operator.id);
    // The operator holds no shop, so it sees no product.
    let resp = client.get("/admin/products").await;
    let page = resp.assert_ok().text();
    assert!(!page.contains("Northtea"), "{page}");
    client
        .post_form(
            "/admin/products/_actor",
            &[
                ("mode", "user"),
                ("user_id", &manager.id.to_string()),
                ("return", "/admin/products"),
            ],
        )
        .await
        .assert_status(303);
    // Acting as the manager: its shop only.
    let resp = client.get("/admin/products").await;
    let page = resp.assert_ok().text();
    assert!(page.contains("Northtea"), "{page}");
    assert!(!page.contains("Southtea"), "{page}");
}
