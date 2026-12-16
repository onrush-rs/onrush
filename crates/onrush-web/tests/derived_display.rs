//! ADR 0028: display names, hidden columns and richer pickers on the derived pages.
//!
//! `#[rush(title = "..")]` names a column on every derived page and a resource in headings and
//! flash text. `#[rush(hide(..))]` leaves a column out of the index, the show page or the forms,
//! and never changes what the record serializes. `label_with` builds the text of a `<select>`
//! option and of a link. `choices` narrows the rows of a `<select>`, and the write path does not
//! apply it.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

fn product_label(p: &Product) -> String {
    format!("{} — {} ({} in stock)", p.sku, p.name, p.stock)
}

fn note_hook(cs: Changeset<Product>) -> Changeset<Product> {
    if cs.get(Product::NOTE).as_deref() == Some("bad") {
        cs.add_error(Product::NOTE, "must not say bad")
    } else {
        cs
    }
}

/// A product with a display name for the resource, for two columns and a composite label.
#[derive(Clone, toasty::Model, Resource)]
#[rush(title = "Catalog item", label_with = product_label, validate = note_hook)]
#[table = "ddisp_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 8, title = "SKU")]
    sku: String,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    stock: i64,
    #[rush(default = true, hide(show))]
    active: bool,
    #[rush(title = "Internal note", hide(index, form))]
    note: Option<String>,
}

/// A line with a resource title, and a picker that offers active products only.
#[derive(Clone, toasty::Model, Resource)]
#[rush(title = "Order line")]
#[table = "ddisp_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 1)]
    quantity: i64,
    #[rush(required, choices = active_products)]
    #[index]
    product_id: Uuid,
    #[belongs_to(key = product_id, references = id)]
    product: BelongsTo<Product>,
}

fn active_products(_: &Actor) -> Filter<Product> {
    Product::ACTIVE.eq(true)
}

#[derive(ActionInput)]
struct Swap {
    #[rush(references = Product, choices = active_products, title = "Replacement item")]
    item: Uuid,
}

#[onrush::actions]
impl Line {
    /// Swap the product of the line.
    #[action(edges(html))]
    fn swap(&self, input: &Swap) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Line::PRODUCT_ID, input.item))
    }
}

/// An owned target that names its rows by a function: the probes of the viewer's scope.
#[derive(Clone, toasty::Model, Resource)]
#[rush(label_with = gadget_label)]
#[table = "ddisp_gadgets"]
struct Gadget {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(default = true)]
    active: bool,
    #[rush(actor)]
    owner_id: i64,
}

fn gadget_label(g: &Gadget) -> String {
    format!("{} (gadget)", g.name)
}

/// A picker filter that matches every row: it must never widen the read scope of the viewer.
fn every_gadget(_: &Actor) -> Filter<Gadget> {
    Gadget::ACTIVE.eq(true).or(Gadget::ACTIVE.eq(false))
}

/// A trusted resource that points at an owned one. Its title has markup, to check escaping.
#[derive(Clone, toasty::Model, Resource)]
#[rush(title = "Slot <i>x</i>")]
#[table = "ddisp_slots"]
struct Slot {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "Note <b>y</b>")]
    note: String,
    #[rush(required, choices = every_gadget)]
    #[index]
    gadget_id: Uuid,
    #[belongs_to(key = gadget_id, references = id)]
    gadget: BelongsTo<Gadget>,
}

onrush::routes! {
    resources "/products" => derived Product;
    resources "/lines" => derived Line { actions swap; };
    resources "/slots" => derived Slot;
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Product>()
        .register::<Line>()
        .register::<Gadget>()
        .register::<Slot>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn product(repo: &Repo, sku: &str, name: &str, stock: i64, active: bool) -> Product {
    repo.create_with::<Product>(
        Changeset::new()
            .put(Product::SKU, sku)
            .put(Product::NAME, name)
            .put(Product::STOCK, stock)
            .put(Product::ACTIVE, active)
            .put(Product::NOTE, "secret shelf"),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_title_names_the_column_on_every_derived_page() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let p = product(&repo, "AB-1", "Widget", 12, true).await;

    let index = client.get("/products").await;
    index.assert_ok();
    assert!(
        index.text().contains(r#"<th scope="col">SKU</th>"#),
        "{}",
        index.text()
    );
    assert!(!index.text().contains(">Sku<"), "{}", index.text());

    let form = client.get("/products/new").await;
    form.assert_ok();
    assert!(form.text().contains(">SKU</label>"), "{}", form.text());

    let show = client.get(&format!("/products/{}", p.id)).await;
    show.assert_ok();
    assert!(show.text().contains("<dt>SKU</dt>"), "{}", show.text());

    // The edit form too.
    let edit = client.get(&format!("/products/{}/edit", p.id)).await;
    edit.assert_ok();
    assert!(edit.text().contains(">SKU</label>"), "{}", edit.text());
}

#[tokio::test]
async fn a_resource_title_names_the_headings_and_the_flash() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let p = product(&repo, "AB-1", "Widget", 12, true).await;

    let new = client.get("/lines/new").await;
    new.assert_ok().assert_text_contains("New order line");

    let created = client
        .post_form(
            "/lines",
            &[("quantity", "2"), ("product_id", &p.id.to_string())],
        )
        .await;
    created.assert_status(303);
    let shown = client.follow_redirect(&created).await;
    shown
        .assert_ok()
        .assert_text_contains("Order line created.");
}

#[tokio::test]
async fn hide_leaves_a_column_out_of_one_page_and_never_out_of_the_record() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let p = product(&repo, "AB-1", "Widget", 12, true).await;

    // `note`: hidden in the index and the forms, shown on the show page.
    let index = client.get("/products").await;
    assert!(!index.text().contains("Internal note"), "{}", index.text());
    assert!(!index.text().contains("secret shelf"), "{}", index.text());
    let form = client.get("/products/new").await;
    assert!(!form.text().contains("Internal note"), "{}", form.text());
    assert!(!form.text().contains(r#"name="note""#), "{}", form.text());
    let show = client.get(&format!("/products/{}", p.id)).await;
    show.assert_text_contains("Internal note")
        .assert_text_contains("secret shelf");

    // `active`: hidden on the show page, shown in the index and the form.
    assert!(!show.text().contains("<dt>Active</dt>"), "{}", show.text());
    assert!(
        index.text().contains(r#"<th scope="col">Active</th>"#),
        "{}",
        index.text()
    );
    assert!(form.text().contains(r#"name="active""#), "{}", form.text());

    // Presentation only: the record still serializes every column.
    let json = serde_json::to_value(&p).unwrap();
    assert_eq!(json["note"], "secret shelf");
    assert_eq!(json["active"], true);
}

#[tokio::test]
async fn an_error_on_a_column_the_form_hides_is_named_by_its_title() {
    let (client, _repo) = setup().await;
    client.log_in(1_i64);
    let refused = client
        .post_form(
            "/products",
            &[("sku", "AB-2"), ("name", "Gadget"), ("note", "bad")],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains("Internal note must not say bad");
}

#[tokio::test]
async fn label_with_names_the_options_and_the_links() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let p = product(&repo, "AB-1", "Widget", 12, true).await;

    let form = client.get("/lines/new").await;
    form.assert_ok();
    assert!(
        form.text().contains("AB-1 — Widget (12 in stock)"),
        "{}",
        form.text()
    );

    // An index prints the same text for the key.
    let created = client
        .post_form(
            "/lines",
            &[("quantity", "2"), ("product_id", &p.id.to_string())],
        )
        .await;
    created.assert_status(303);
    let index = client.get("/lines").await;
    index
        .assert_ok()
        .assert_text_contains("AB-1 — Widget (12 in stock)");
    // The cell shows the label, never the raw key.
    assert!(
        !index.text().contains(&format!(">{}<", p.id)),
        "{}",
        index.text()
    );
}

#[tokio::test]
async fn choices_narrows_the_picker_and_never_the_write() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let live = product(&repo, "AB-1", "Widget", 12, true).await;
    let retired = product(&repo, "ZZ-9", "Relic", 0, false).await;

    let form = client.get("/lines/new").await;
    form.assert_ok().assert_text_contains("AB-1");
    assert!(!form.text().contains("ZZ-9"), "{}", form.text());
    assert!(form.text().contains(&live.id.to_string()));
    assert!(
        !form.text().contains(&retired.id.to_string()),
        "{}",
        form.text()
    );

    // UX only: a client that names the retired product still writes the row.
    let forced = client
        .post_form(
            "/lines",
            &[("quantity", "1"), ("product_id", &retired.id.to_string())],
        )
        .await;
    forced.assert_status(303);
}

#[tokio::test]
async fn an_action_input_takes_a_title_and_a_picker_filter() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let live = product(&repo, "AB-1", "Widget", 12, true).await;
    let retired = product(&repo, "ZZ-9", "Relic", 0, false).await;
    let line = repo
        .create_with::<Line>(
            Changeset::new()
                .put(Line::QUANTITY, 1)
                .put(Line::PRODUCT_ID, live.id),
        )
        .await
        .unwrap();

    let show = client.get(&format!("/lines/{}", line.id)).await;
    show.assert_ok().assert_text_contains("Replacement item");
    assert!(
        show.text().contains("AB-1 — Widget (12 in stock)"),
        "{}",
        show.text()
    );
    assert!(!show.text().contains("ZZ-9"), "{}", show.text());
    assert!(
        !show.text().contains(&retired.id.to_string()),
        "{}",
        show.text()
    );
}

async fn gadget(repo: &Repo, owner: i64, name: &str) -> Gadget {
    repo.create_with::<Gadget>(
        Changeset::new()
            .put(Gadget::NAME, name)
            .put(Gadget::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn choices_is_anded_with_the_read_scope_of_the_viewer() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let mine = gadget(&repo, 1, "Mine").await;
    let theirs = gadget(&repo, 2, "Theirs").await;

    // The filter matches both rows, but the viewer reads only its own.
    let form = client.get("/slots/new").await;
    form.assert_ok()
        .assert_text_contains("Mine (gadget)")
        .assert_text_contains(&mine.id.to_string());
    assert!(!form.text().contains("Theirs"), "{}", form.text());
    assert!(
        !form.text().contains(&theirs.id.to_string()),
        "{}",
        form.text()
    );
}

#[tokio::test]
async fn label_with_never_names_a_row_that_the_viewer_cannot_read() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let theirs = gadget(&repo, 2, "Theirs").await;
    // A trusted write points a slot at a gadget of another user.
    let slot = repo
        .create_with::<Slot>(
            Changeset::new()
                .put(Slot::NOTE, "n")
                .put(Slot::GADGET_ID, theirs.id),
        )
        .await
        .unwrap();

    for page in ["/slots".to_string(), format!("/slots/{}", slot.id)] {
        let resp = client.get(&page).await;
        resp.assert_ok().assert_text_contains("(hidden)");
        assert!(!resp.text().contains("Theirs"), "{page}: {}", resp.text());
        assert!(
            !resp.text().contains(&theirs.id.to_string()),
            "{page}: {}",
            resp.text()
        );
    }
}

#[tokio::test]
async fn a_title_with_markup_is_escaped_in_headings_labels_and_the_flash() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let mine = gadget(&repo, 1, "Mine").await;

    let form = client.get("/slots/new").await;
    form.assert_ok();
    assert!(!form.text().contains("<i>x</i>"), "{}", form.text());
    assert!(!form.text().contains("<b>y</b>"), "{}", form.text());
    assert!(
        form.text().contains("&lt;b&gt;y&lt;/b&gt;"),
        "{}",
        form.text()
    );

    let created = client
        .post_form(
            "/slots",
            &[("note", "n"), ("gadget_id", &mine.id.to_string())],
        )
        .await;
    created.assert_status(303);
    let shown = client.follow_redirect(&created).await;
    shown.assert_ok();
    assert!(!shown.text().contains("<i>x</i>"), "{}", shown.text());
    assert!(!shown.text().contains("<b>y</b>"), "{}", shown.text());
    assert!(
        shown
            .text()
            .contains("Slot &lt;i&gt;x&lt;&#x2f;i&gt; created."),
        "{}",
        shown.text()
    );
}

#[tokio::test]
async fn a_column_that_the_form_hides_is_still_writable() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    // `note` is `hide(index, form)`: the form has no input for it, but a client can send it.
    let created = client
        .post_form(
            "/products",
            &[("sku", "AB-3"), ("name", "Gizmo"), ("note", "sent anyway")],
        )
        .await;
    created.assert_status(303);
    let stored = repo
        .query::<Product>()
        .filter(Product::SKU.eq("AB-3"))
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.note.as_deref(), Some("sent anyway"));
}
