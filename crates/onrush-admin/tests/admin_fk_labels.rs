//! The admin prints a `belongs_to` key as the label of its target and offers a `<select>` on the
//! forms (R6-9), both read as the **acting** actor, like the derived pages.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "afl_categories"]
struct Category {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[has_many]
    products: HasMany<Product>,
}

#[onrush::actions]
impl Category {
    // Only a signed-in actor reads a category: an anonymous one sees `(hidden)`.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Category> {
        if actor.is_authenticated() {
            Filter::always()
        } else {
            Filter::never()
        }
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "afl_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[index]
    category_id: Uuid,
    #[belongs_to(key = category_id, references = id)]
    category: BelongsTo<Category>,
}

#[onrush::actions]
impl Product {
    // A policy makes the product actor-aware: the admin runs it as the acting actor.
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Product> {
        Filter::always()
    }

    #[policy(create)]
    fn may_create(actor: &Actor, _row: &Product) -> Access {
        Access::from(actor.is_authenticated())
    }

    #[policy(update)]
    fn may_update(actor: &Actor, _row: &Product) -> Access {
        Access::from(actor.is_authenticated())
    }
}

#[tokio::test]
async fn the_admin_labels_a_foreign_key_as_the_acting_actor() {
    let repo = Repo::builder()
        .register::<Category>()
        .register::<Product>()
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
        .admin_resource::<Category>("/admin/categories")
        .admin_resource::<Product>("/admin/products");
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
    let general = repo
        .create_with::<Category>(Changeset::new().put(Category::NAME, "General"))
        .await
        .unwrap();
    let milk = repo
        .create_with::<Product>(
            Changeset::new()
                .put(Product::NAME, "Milk")
                .put(Product::CATEGORY_ID, general.id),
        )
        .await
        .unwrap();
    let show = format!("/admin/products/{}", milk.id);
    let key = general.id.to_string();

    // Signed in: the label (a link to the admin page of the category), never the key.
    client.log_in(Uuid::new_v4());
    for path in ["/admin/products", show.as_str()] {
        let page = client.get(path).await;
        page.assert_ok();
        let text = page.text();
        assert!(text.contains("General"), "{path}: {text}");
        assert!(
            text.contains(&format!("/admin/categories/{key}")),
            "{path}: {text}"
        );
        assert!(!text.contains(&format!(">{key}<")), "{path}: {text}");
    }
    // The form offers a `<select>` of the readable categories.
    for path in ["/admin/products/new", &format!("{show}/edit")] {
        let form = client.get(path).await;
        form.assert_ok();
        let text = form.text();
        assert!(text.contains("<select"), "{path}: {text}");
        assert!(text.contains("General"), "{path}: {text}");
    }

    // Acting as Anonymous: the category is hidden, so no label, no key, no option.
    client
        .post_form(
            "/admin/products/_actor",
            &[("mode", "anonymous"), ("return", "/admin/products")],
        )
        .await
        .assert_status(303);
    for path in ["/admin/products", show.as_str()] {
        let page = client.get(path).await;
        page.assert_ok();
        let text = page.text();
        assert!(!text.contains("General"), "{path}: {text}");
        assert!(!text.contains(&key), "{path}: {text}");
        assert!(text.contains(">(hidden)<"), "{path}: {text}");
    }
    let form = client.get("/admin/products/new").await;
    assert!(!form.text().contains("General"), "{}", form.text());
}

/// A bin belongs to one user: only its owner reads it (the owner rule).
#[derive(Clone, toasty::Model, Resource)]
#[table = "afl_bins"]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(actor)]
    owner_id: Uuid,
    #[has_many]
    items: HasMany<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "afl_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[index]
    bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    bin: BelongsTo<Bin>,
}

#[derive(ActionInput)]
struct Relocate {
    #[rush(references = Bin)]
    to: Uuid,
}

#[onrush::actions]
impl Item {
    /// Move the item to another bin: the action form offers the bins as a `<select>`.
    #[action(edges(html))]
    fn relocate(&self, input: &Relocate) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::BIN_ID, input.to))
    }

    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Item> {
        Filter::always()
    }

    #[policy(create)]
    fn may_create(actor: &Actor, _row: &Item) -> Access {
        Access::from(actor.is_authenticated())
    }

    #[policy(update)]
    fn may_update(actor: &Actor, _row: &Item) -> Access {
        Access::from(actor.is_authenticated())
    }
}

/// The labels and the picker follow the **acting** actor, not the operator: acting as the owner
/// of the other bin shows that bin and hides the operator's own. A derived page of the same
/// resource never links to an admin-only mount of the target.
#[tokio::test]
async fn the_admin_reads_labels_and_options_as_the_acting_actor_not_the_operator() {
    let repo = Repo::builder()
        .register::<Bin>()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.secret_key_base = "test-secret-0123456789-abcdefghijklmnopqrstuvwxyz".to_string();
    config.environment = Environment::Development;
    let app = Onrush::new(config, repo.clone()).startup().await.unwrap();
    let state: AppState = app.state().clone();
    // Bins have an admin mount only; items have derived pages and an admin mount.
    let raw = Router::new()
        .admin_resource::<Bin>("/admin/bins")
        .admin_resource::<Item>("/admin/items")
        .derived_resources::<Item, onrush::web::crud::DefaultPages>("/items", &[]);
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let client = TestClient::from_final(router, state);
    let (operator, other) = (Uuid::new_v4(), Uuid::new_v4());
    let alpha = repo
        .create_with::<Bin>(
            Changeset::new()
                .put(Bin::NAME, "Alpha")
                .put(Bin::OWNER_ID, operator),
        )
        .await
        .unwrap();
    let bravo = repo
        .create_with::<Bin>(
            Changeset::new()
                .put(Bin::NAME, "Bravo")
                .put(Bin::OWNER_ID, other),
        )
        .await
        .unwrap();
    let nut = repo
        .create_with::<Item>(
            Changeset::new()
                .put(Item::NAME, "Nut")
                .put(Item::BIN_ID, bravo.id),
        )
        .await
        .unwrap();
    let show = format!("/admin/items/{}", nut.id);
    client.log_in(operator);

    // As the operator: Bravo is not readable, Alpha is the only option.
    for path in ["/admin/items", show.as_str()] {
        let text = client.get(path).await.assert_ok().text();
        assert!(!text.contains("Bravo"), "{path}: {text}");
        assert!(text.contains(">(hidden)<"), "{path}: {text}");
    }
    let form = client.get("/admin/items/new").await.assert_ok().text();
    assert!(form.contains("<select"), "{form}");
    assert!(form.contains("Alpha") && !form.contains("Bravo"), "{form}");
    // The form of the action offers the bins of the acting actor too (its `references` input).
    let page = client.get(&show).await.assert_ok().text();
    assert!(page.contains("name=\"to\""), "{page}");
    assert!(page.contains(&format!("value=\"{}\"", alpha.id)), "{page}");

    // Acting as the other user: Bravo shows and links to its admin page; Alpha is gone.
    client
        .post_form(
            "/admin/items/_actor",
            &[
                ("mode", "user"),
                ("user_id", &other.to_string()),
                ("return", "/admin/items"),
            ],
        )
        .await
        .assert_status(303);
    for path in ["/admin/items", show.as_str()] {
        let text = client.get(path).await.assert_ok().text();
        assert!(text.contains("Bravo"), "{path}: {text}");
        assert!(
            text.contains(&format!("/admin/bins/{}", bravo.id)),
            "{path}: {text}"
        );
        assert!(!text.contains(">(hidden)<"), "{path}: {text}");
        assert!(!text.contains(&alpha.id.to_string()), "{path}: {text}");
    }
    for path in ["/admin/items/new".to_string(), format!("{show}/edit")] {
        let form = client.get(&path).await.assert_ok().text();
        assert!(form.contains("<select"), "{path}: {form}");
        assert!(form.contains("Bravo"), "{path}: {form}");
        assert!(!form.contains("Alpha"), "{path}: {form}");
        assert!(!form.contains(&alpha.id.to_string()), "{path}: {form}");
    }

    // The derived page reads as the session user and never links to the admin mount of bins.
    let derived = client.new_browser();
    derived.log_in(other);
    let text = derived.get("/items").await.assert_ok().text();
    assert!(text.contains("Bravo"), "{text}");
    assert!(!text.contains("/admin/bins"), "{text}");
}
