//! `#[rush(read_if = path::fn)]` (ADR 0042) on the derived pages: the index table, the show page,
//! the forms, the CSV file and the `filter[..]` and `sort` keys all follow the read rule of the
//! viewer, and a write of the column by a viewer who may not read it is dropped. Own binary: the
//! template engine is process-global.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "drif_staff"]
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
#[table = "drif_products"]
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
    /// Set the note.
    #[action(args(Product::SUPPLIER_NOTE))]
    fn annotate(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::unchanged())
    }
}

/// A hand-written page with the three form helpers: the plain ones read as `Anonymous`, the
/// `_as` one as the actor of the request.
async fn forms(conn: Conn) -> Result<Response> {
    let product: Product = conn.record().await?;
    let viewer = conn.actor().await;
    let html = format!(
        "<plain>{}</plain><record>{}</record><as>{}</as>",
        conn.form_for::<Product>("/x").render(),
        conn.form_for_record("/x", &product).render(),
        conn.form_for_record_as("/x", &product, &onrush::web::Choices::default(), &viewer)
            .render(),
    );
    Ok(Html(html).into_response())
}

onrush::routes! {
    resources "/products" => derived Product { actions annotate; };
    get "/forms/{id}" => forms;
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

async fn as_role(client: &TestClient, role: &str) -> TestClient {
    let browser = client.new_browser();
    browser
        .log_in_new(
            Changeset::<Staff>::new()
                .put(Staff::NAME, "x")
                .put(Staff::ROLE, role),
        )
        .await;
    browser
}

#[tokio::test]
async fn pages_forms_and_files_follow_the_read_rule_of_the_viewer() {
    let (client, repo) = setup().await;
    let tea = repo
        .create_with(
            Changeset::<Product>::new()
                .put(Product::NAME, "Tea")
                .put(Product::SUPPLIER_NOTE, "pays late"),
        )
        .await
        .unwrap();
    let (boss, till) = (
        as_role(&client, "manager").await,
        as_role(&client, "cashier").await,
    );
    let show = format!("/products/{}", tea.id);

    // The manager reads it everywhere.
    let page = boss.get("/products").await;
    page.assert_text_contains("Supplier note");
    page.assert_text_contains("pays late");
    boss.get(&show).await.assert_text_contains("pays late");
    boss.get(&format!("{show}/edit"))
        .await
        .assert_text_contains("name=\"supplier_note\"");
    boss.get("/products/new")
        .await
        .assert_text_contains("name=\"supplier_note\"");
    let csv = boss.get("/products?format=csv").await;
    csv.assert_text_contains("Supplier note");
    csv.assert_text_contains("pays late");
    boss.get("/products?format=csv&filter[supplier_note][contains]=late")
        .await
        .assert_ok();
    boss.get("/products?format=csv&sort=supplier_note")
        .await
        .assert_ok();

    // The cashier, and an anonymous visitor, read none of it.
    for who in [&till, &client] {
        for path in ["/products".to_string(), show.clone()] {
            let page = who.get(&path).await;
            page.assert_ok();
            page.assert_text_contains("Tea");
            assert!(
                !page.text().contains("pays late"),
                "{path}: {}",
                page.text()
            );
            assert!(
                !page.text().contains("Supplier note"),
                "{path}: {}",
                page.text()
            );
        }
        for path in [format!("{show}/edit"), "/products/new".to_string()] {
            let page = who.get(&path).await;
            assert!(
                !page.text().contains("supplier_note"),
                "{path}: {}",
                page.text()
            );
        }
        let csv = who.get("/products?format=csv").await;
        csv.assert_ok();
        assert!(
            !csv.text().contains("pays late") && !csv.text().contains("Supplier"),
            "{}",
            csv.text()
        );
        // The HTML table takes no `filter` or `sort`, so it is no oracle. The file takes both: a
        // probe is the unknown-field error, and it leaks nothing.
        for path in [
            "/products?format=csv&filter[supplier_note][contains]=late",
            "/products?format=csv&filter[supplier_note]=pays%20late",
            "/products?format=csv&sort=supplier_note",
        ] {
            let page = who.get(path).await;
            page.assert_status(400);
            assert!(
                !page.text().contains("pays late"),
                "{path}: {}",
                page.text()
            );
        }
    }
}

#[tokio::test]
async fn a_viewer_who_cannot_read_a_column_cannot_write_it_through_the_pages() {
    let (client, repo) = setup().await;
    let till = as_role(&client, "cashier").await;
    let boss = as_role(&client, "manager").await;

    till.post_form("/products", &[("name", "Jam"), ("supplier_note", "forged")])
        .await
        .assert_status(303);
    let jam = repo.list::<Product>().await.unwrap().pop().unwrap();
    assert_eq!(jam.supplier_note, "");
    let show = format!("/products/{}", jam.id);
    boss.post_form(&show, &[("_method", "PATCH"), ("supplier_note", "real")])
        .await
        .assert_status(303);
    till.post_form(
        &show,
        &[
            ("_method", "PATCH"),
            ("name", "Jam2"),
            ("supplier_note", "forged"),
        ],
    )
    .await
    .assert_status(303);
    let jam = repo.fetch::<Product>(jam.id).await.unwrap().unwrap();
    assert_eq!(
        (jam.name.as_str(), jam.supplier_note.as_str()),
        ("Jam2", "real")
    );
}

#[tokio::test]
async fn hand_built_forms_and_action_inputs_follow_the_read_rule() {
    let (client, repo) = setup().await;
    let tea = repo
        .create_with(
            Changeset::<Product>::new()
                .put(Product::NAME, "Tea")
                .put(Product::SUPPLIER_NOTE, "pays late"),
        )
        .await
        .unwrap();
    let (boss, till) = (
        as_role(&client, "manager").await,
        as_role(&client, "cashier").await,
    );
    let forms = format!("/forms/{}", tea.id);
    // `form_for` and `form_for_record` have no actor: they read as `Anonymous`.
    let page = boss.get(&forms).await;
    page.assert_ok();
    let text = page.text();
    let plain = &text[..text.find("<as>").unwrap()];
    assert!(!plain.contains("supplier_note"), "{plain}");
    // `form_for_record_as` shows the column, with its value, to a viewer who may read it.
    let with_actor = &text[text.find("<as>").unwrap()..];
    assert!(
        with_actor.contains("name=\"supplier_note\""),
        "{with_actor}"
    );
    assert!(with_actor.contains("pays late"), "{with_actor}");
    let page = till.get(&forms).await;
    assert!(!page.text().contains("supplier_note"), "{}", page.text());
    assert!(!page.text().contains("pays late"), "{}", page.text());

    // The action form of the show page has no input for an argument the viewer cannot read.
    let show = format!("/products/{}", tea.id);
    boss.get(&show)
        .await
        .assert_text_contains("name=\"supplier_note\"");
    let page = till.get(&show).await;
    page.assert_ok();
    page.assert_text_contains("/annotate");
    assert!(!page.text().contains("supplier_note"), "{}", page.text());
}
