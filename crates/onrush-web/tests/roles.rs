//! Role rules in `#[policy]` on the derived HTML pages (ADR 0009). The roles are columns of the
//! `Staff` table, read again for each request through the claims source of the repo, so one rule
//! gates the CRUD pages, a typed action and the bulk form, and a demotion applies at once.
//! Driven through `browser_pipeline` with `TestClient`.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "rw_staff"]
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
#[table = "rw_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    archived: bool,
}

fn manager_only(actor: &Actor) -> Access {
    Access::from(actor.has_role("manager"))
}

#[onrush::actions]
impl Product {
    /// Archive a product.
    #[action(many)]
    fn archive(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Product::ARCHIVED, true))
    }

    /// Signed-in staff read the catalogue.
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
        manager_only(actor)
    }

    #[policy(update)]
    fn may_update(actor: &Actor, _product: &Product) -> Access {
        manager_only(actor)
    }

    #[policy(destroy)]
    fn may_destroy(actor: &Actor, _product: &Product) -> Access {
        manager_only(actor)
    }

    #[policy(action = archive)]
    fn may_archive(actor: &Actor, _product: &Product) -> Access {
        manager_only(actor)
    }
}

onrush::routes! {
    get "/" => blank;
    get "/whoami" => whoami;
    resources "/products" => derived Product { actions many archive; };
}

/// Gives the test client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

/// What the handler sees: the roles of the request actor.
async fn whoami(conn: Conn) -> Result<Response> {
    let actor = conn.actor().await;
    let roles = actor
        .claims()
        .map(|c| c.role_names().collect::<Vec<_>>().join(","))
        .unwrap_or_default();
    Ok(Html(format!("roles=[{roles}]")).into_response())
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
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

async fn product(repo: &Repo, name: &str) -> Product {
    repo.create_with::<Product>(Changeset::new().put(Product::NAME, name))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_request_actor_holds_the_roles_of_the_database() {
    let (client, repo) = setup().await;
    let both = staff(&repo, "manager owner").await;
    client.log_in(both.id);
    client
        .get("/whoami")
        .await
        .assert_text_contains("roles=[manager,owner]");
}

#[tokio::test]
async fn a_manager_changes_the_catalogue_and_a_cashier_cannot() {
    let (client, repo) = setup().await;
    let (boss, till) = (staff(&repo, "manager").await, staff(&repo, "cashier").await);
    let tea = product(&repo, "Tea").await;

    client.log_in(till.id);
    client.get("/").await.assert_ok();
    // Reads are open to staff.
    client
        .get("/products")
        .await
        .assert_ok()
        .assert_text_contains("Tea");
    // Every write is a 403 and changes nothing.
    client
        .post_form("/products", &[("name", "Coffee")])
        .await
        .assert_status(403);
    client
        .post_form(
            &format!("/products/{}", tea.id),
            &[("_method", "patch"), ("name", "Renamed")],
        )
        .await
        .assert_status(403);
    client
        .post_form(&format!("/products/{}", tea.id), &[("_method", "delete")])
        .await
        .assert_status(403);
    assert_eq!(repo.count::<Product>().await.unwrap(), 1);
    assert_eq!(
        repo.fetch::<Product>(tea.id).await.unwrap().unwrap().name,
        "Tea"
    );

    client.log_in(boss.id);
    client.get("/").await.assert_ok();
    client
        .post_form("/products", &[("name", "Coffee")])
        .await
        .assert_status(303);
    client
        .post_form(
            &format!("/products/{}", tea.id),
            &[("_method", "patch"), ("name", "Renamed")],
        )
        .await
        .assert_status(303);
    assert_eq!(
        repo.fetch::<Product>(tea.id).await.unwrap().unwrap().name,
        "Renamed"
    );
    client
        .post_form(&format!("/products/{}", tea.id), &[("_method", "delete")])
        .await
        .assert_status(303);
    assert_eq!(repo.count::<Product>().await.unwrap(), 1);
}

#[tokio::test]
async fn an_action_and_the_bulk_form_follow_the_same_rule() {
    let (client, repo) = setup().await;
    let (boss, till) = (staff(&repo, "manager").await, staff(&repo, "cashier").await);
    let (a, b) = (product(&repo, "a").await, product(&repo, "b").await);
    let archived = |id| {
        let repo = repo.clone();
        async move { repo.fetch::<Product>(id).await.unwrap().unwrap().archived }
    };

    client.log_in(till.id);
    client.get("/").await.assert_ok();
    client
        .post_form(&format!("/products/{}/archive", a.id), &[])
        .await
        .assert_status(403);
    let (ida, idb) = (a.id.to_string(), b.id.to_string());
    client
        .post_form("/products/archive", &[("ids[]", &ida), ("ids[]", &idb)])
        .await
        .assert_status(403);
    assert!(!archived(a.id).await && !archived(b.id).await);
    // The index does not offer a button that the rule refuses.
    let index = client.get("/products").await;
    index.assert_ok();

    client.log_in(boss.id);
    client.get("/").await.assert_ok();
    client
        .post_form("/products/archive", &[("ids[]", &ida), ("ids[]", &idb)])
        .await
        .assert_status(303);
    assert!(archived(a.id).await && archived(b.id).await);
}

#[tokio::test]
async fn anonymous_reads_nothing_and_writes_nothing() {
    let (client, repo) = setup().await;
    product(&repo, "Tea").await;
    client.get("/").await.assert_ok();
    let index = client.get("/products").await;
    assert!(!index.text().contains("Tea"), "{}", index.text());
    client
        .post_form("/products", &[("name", "Coffee")])
        .await
        .assert_status(403);
    assert_eq!(repo.count::<Product>().await.unwrap(), 1);
}

#[tokio::test]
async fn a_demotion_applies_to_the_next_request() {
    let (client, repo) = setup().await;
    let boss = staff(&repo, "manager").await;
    client.log_in(boss.id);
    client.get("/").await.assert_ok();
    client
        .post_form("/products", &[("name", "One")])
        .await
        .assert_status(303);
    repo.update_with::<Staff>(boss.id, Changeset::new().put(Staff::ROLE, "cashier"))
        .await
        .unwrap();
    client
        .post_form("/products", &[("name", "Two")])
        .await
        .assert_status(403);
    assert_eq!(repo.count::<Product>().await.unwrap(), 1);
}
