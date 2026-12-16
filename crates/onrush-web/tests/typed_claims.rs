//! Typed claims on the derived HTML pages (ADR 0049). A manager reads and changes the products
//! of its shops only. A row of another shop is a 404 for it, and a typed claim in a handler
//! comes from the same claims source as the roles.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

const SHOP: ClaimKey<Uuid> = ClaimKey::new("shop_id");

#[derive(Clone, toasty::Model, Resource)]
#[table = "tw_staff"]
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
#[table = "tw_products"]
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

    #[policy(update)]
    fn may_update(actor: &Actor) -> Filter<Product> {
        Product::SHOP_ID.is_in(actor.claims_of(SHOP))
    }

    #[policy(destroy)]
    fn may_destroy(actor: &Actor, product: &Product) -> Access {
        Access::from(actor.has_claim(SHOP, product.shop_id))
    }

    #[policy(create)]
    fn may_create(_actor: &Actor, _new: &Product) -> Access {
        Access::deny()
    }
}

onrush::routes! {
    get "/" => blank;
    get "/whoami" => whoami;
    resources "/products" => derived Product;
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

async fn whoami(conn: Conn) -> Result<Response> {
    let shops = conn.actor().await.claims_of(SHOP).len();
    Ok(Html(format!("shops={shops}")).into_response())
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .claims_from::<Staff>(|staff| Claims::none().with_all(SHOP, staff.shop_id))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn product(repo: &Repo, shop: Uuid, name: &str) -> Product {
    repo.create_with::<Product>(
        Changeset::new()
            .put(Product::NAME, name)
            .put(Product::SHOP_ID, shop),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_manager_sees_and_changes_only_the_products_of_its_shop() {
    let (client, repo) = setup().await;
    let (north, south) = (Uuid::new_v4(), Uuid::new_v4());
    let tea = product(&repo, north, "Northtea").await;
    let coffee = product(&repo, south, "Southcoffee").await;
    let manager = repo
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "m")
                .put(Staff::SHOP_ID, Some(north)),
        )
        .await
        .unwrap();
    let nobody = repo
        .create_with::<Staff>(Changeset::new().put(Staff::NAME, "n"))
        .await
        .unwrap();

    client.log_in(manager.id);
    client.get("/").await.assert_ok();
    client.get("/whoami").await.assert_text_contains("shops=1");
    let list = client.get("/products").await;
    list.assert_ok().assert_text_contains("Northtea");
    assert!(!list.text().contains("Southcoffee"));
    client
        .get(&format!("/products/{}", coffee.id))
        .await
        .assert_status(404);
    // The write on the own shop passes. On another shop the row is hidden: 404.
    client
        .post_form(
            &format!("/products/{}", tea.id),
            &[("_method", "patch"), ("name", "Renamed")],
        )
        .await
        .assert_status(303);
    client
        .post_form(
            &format!("/products/{}", coffee.id),
            &[("_method", "patch"), ("name", "Stolen")],
        )
        .await
        .assert_status(404);
    assert_eq!(
        repo.fetch::<Product>(coffee.id)
            .await
            .unwrap()
            .unwrap()
            .name,
        "Southcoffee"
    );
    client
        .post_form(&format!("/products/{}", tea.id), &[("_method", "delete")])
        .await
        .assert_status(303);

    // A user with no claim sees an empty catalogue.
    client.log_in(nobody.id);
    client.get("/whoami").await.assert_text_contains("shops=0");
    let list = client.get("/products").await;
    assert!(!list.text().contains("Southcoffee"));
}
