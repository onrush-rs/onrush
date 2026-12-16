//! R3-B2: deleting a row that other rows still use does not end on an error page. The derived
//! destroy redirects to the record with an error flash that names what blocks it. Own binary:
//! the template engine is process-global.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dbd_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

/// A required key to the product, and no `has_many` on the product: the database refuses.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dbd_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    product: onrush_orm::BelongsTo<Product>,
}

onrush::routes! {
    resources "/products" => derived Product;
}

#[tokio::test]
async fn a_blocked_destroy_flashes_the_reason_and_redirects_to_the_record() {
    let repo = Repo::builder()
        .register::<Product>()
        .register::<Line>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let tea = repo
        .create_with(Changeset::<Product>::new().put(Product::NAME, "Tea"))
        .await
        .unwrap();
    let free = repo
        .create_with(Changeset::<Product>::new().put(Product::NAME, "Free"))
        .await
        .unwrap();
    for _ in 0..2 {
        repo.create_with(Changeset::<Line>::new().put(Line::PRODUCT_ID, tea.id))
            .await
            .unwrap();
    }
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);

    let show = format!("/products/{}", tea.id);
    client.get(&show).await.assert_ok();
    client
        .post_form(&show, &[("_method", "DELETE")])
        .await
        .assert_redirect(&show);
    client
        .get(&show)
        .await
        .assert_ok()
        .assert_text_contains("Product is still used by 2 lines. Nothing was deleted.");
    assert!(repo.fetch::<Product>(tea.id).await.unwrap().is_some());

    // An unreferenced row still deletes, and flashes success.
    let gone = format!("/products/{}", free.id);
    client
        .post_form(&gone, &[("_method", "DELETE")])
        .await
        .assert_redirect("/products");
    assert!(repo.fetch::<Product>(free.id).await.unwrap().is_none());
}
