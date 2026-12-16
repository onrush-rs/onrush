//! `#[rush(read_if = path::fn)]` (ADR 0042) in the admin: the pages read as the **acting** actor.
//! An operator who is a manager and acts as a cashier sees what a cashier sees: no column in the
//! table, the show page or the form, and no value in the history.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "arr_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    role: String,
}

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "arr_products"]
#[rush(audited)]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(read_if = managers)]
    supplier_note: String,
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

    #[policy(update)]
    fn may_update(actor: &Actor, _row: &Product) -> Access {
        Access::from(actor.is_authenticated())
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
async fn the_admin_reads_as_the_acting_actor() {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .audit_trail()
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
    let tea = repo
        .create_with::<Product>(
            Changeset::new()
                .put(Product::NAME, "Tea")
                .put(Product::SUPPLIER_NOTE, "pays late"),
        )
        .await
        .unwrap();
    repo.update_with::<Product>(
        tea.id,
        Changeset::new().put(Product::SUPPLIER_NOTE, "pays later"),
    )
    .await
    .unwrap();
    let show = format!("/admin/products/{}", tea.id);

    // As the manager: the column, the value, the input and the history values.
    client.log_in(boss.id);
    let page = client.get("/admin/products").await;
    page.assert_ok();
    page.assert_text_contains("Supplier note");
    page.assert_text_contains("pays later");
    let page = client.get(&show).await;
    page.assert_text_contains("pays later");
    page.assert_text_contains("pays late &rarr; pays later");
    client
        .get(&format!("{show}/edit"))
        .await
        .assert_text_contains("name=\"supplier_note\"");
    // `?sort=` takes the column for the manager.
    client
        .get("/admin/products?sort=-supplier_note")
        .await
        .assert_ok();

    // Acting as the cashier: nothing of it, though the operator is a manager.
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
    let page = client.get("/admin/products").await;
    page.assert_ok();
    assert!(!page.text().contains("Supplier note"), "{}", page.text());
    assert!(!page.text().contains("pays late"), "{}", page.text());
    let page = client.get(&show).await;
    page.assert_ok();
    page.assert_text_contains("Tea");
    assert!(!page.text().contains("pays late"), "{}", page.text());
    assert!(!page.text().contains("Supplier note"), "{}", page.text());
    // The acting cashier cannot sort on it: the same 400 as an unknown column (no probing).
    client
        .get("/admin/products?sort=-supplier_note")
        .await
        .assert_status(400);
    // The history still lists the change, with no value.
    page.assert_text_contains("supplier_note: changed (value not recorded)");
    let form = client.get(&format!("{show}/edit")).await;
    form.assert_ok();
    assert!(!form.text().contains("supplier_note"), "{}", form.text());
    // A write of the column by the cashier is dropped.
    client
        .post_form(
            &show,
            &[
                ("_method", "PATCH"),
                ("name", "Tea2"),
                ("supplier_note", "forged"),
            ],
        )
        .await
        .assert_status(303);
    let stored = repo.fetch::<Product>(tea.id).await.unwrap().unwrap();
    assert_eq!(stored.name, "Tea2");
    assert_eq!(stored.supplier_note, "pays later");
}
