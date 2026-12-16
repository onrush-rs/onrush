//! ADR 0011: customising derived pages without losing what the engine does.
//!
//! - every re-render after a refused write goes through the app's page method and template;
//! - `ResourcePages::extend_context` adds data to every page and cannot replace a built-in key;
//! - a derived parent links to its derived children;
//! - a writable `belongs_to` key and a `references` action input show as a `<select>` of the
//!   rows the viewer can read, when the target has a `#[rush(label)]`;
//! - there is no page method for an action, so an override cannot drop the edge policy.
//!
//! Own integration binary: `templating::configure_dir` writes process-global `OnceLock`s.

use std::sync::OnceLock;

use onrush::prelude::*;
use onrush::web::crud::{Extras, PageCtx, PageKind};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

// ---- a trusted resource with an extended page, a refusable action and a nested child ---------

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    lines: HasMany<OrderLine>,
}

#[derive(ActionInput)]
struct Assign {
    /// Which product.
    #[rush(references = Category)]
    category_id: Uuid,
    #[rush(min_length = 3)]
    note: String,
}

#[onrush::actions]
impl Order {
    /// Assign a category.
    #[action]
    fn assign(&self, _input: &Assign) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_order_lines"]
struct OrderLine {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    sku: String,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

struct OrderPages;

impl ResourcePages<Order> for OrderPages {
    async fn extend_context(conn: &Conn, page: PageCtx<'_>, extras: &mut Extras) -> Result<()> {
        extras.insert("extra", "EXTRA<b>")?;
        extras.insert("kind", format!("{:?}", page.kind()))?;
        extras.insert("failed", conn.page_failure().is_some())?;
        extras.insert("has_record", page.record().is_some())?;
        Ok(())
    }
}

// ---- references ------------------------------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_categories"]
struct Category {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(required)]
    #[index]
    category_id: Uuid,
    #[belongs_to(key = category_id, references = id)]
    category: BelongsTo<Category>,
}

/// A target without a `#[rush(label)]`: the key is its only name, so no select.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_bins"]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_crates"]
struct Crate {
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

/// An actor-aware target: a viewer reads only their own rows.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_shelves"]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_books"]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: BelongsTo<Shelf>,
}

/// A soft-deleted row is not an option.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_aisles"]
struct Aisle {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_lamps"]
struct Lamp {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[index]
    aisle_id: Uuid,
    #[belongs_to(key = aisle_id, references = id)]
    aisle: BelongsTo<Aisle>,
}

/// The users of the role tests: the roles are the words of `role`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    role: String,
}

/// A target whose read rule is a role: only a manager reads a vault.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_vaults"]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[onrush::actions]
impl Vault {
    #[policy(read)]
    fn managers(actor: &Actor) -> Filter<Vault> {
        if actor.has_role("manager") {
            Filter::always()
        } else {
            Filter::never()
        }
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_deposits"]
struct Deposit {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[index]
    vault_id: Uuid,
    #[belongs_to(key = vault_id, references = id)]
    vault: BelongsTo<Vault>,
}

/// A page that tries to add a key of the layout.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_chromes"]
struct Chrome {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

struct ChromePages;

impl ResourcePages<Chrome> for ChromePages {
    async fn extend_context(_: &Conn, _: PageCtx<'_>, extras: &mut Extras) -> Result<()> {
        extras.insert("csrf", "forged")
    }
}

// ---- page methods that read the refusal --------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_gadgets"]
struct Gadget {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[onrush::actions]
impl Gadget {
    /// Rename the gadget.
    #[action(args(Gadget::NAME))]
    fn rename(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

struct GadgetPages;

fn failure_line(conn: &Conn) -> String {
    match conn.page_failure() {
        Some(f) => format!(
            "FAILURE page={:?} action={:?} status={} errors={}",
            f.page(),
            f.action(),
            f.status().as_u16(),
            f.errors().iter().count()
        ),
        None => "NO FAILURE".to_string(),
    }
}

impl ResourcePages<Gadget> for GadgetPages {
    async fn show(conn: Conn) -> Result<Response> {
        let gadget: Gadget = conn.record().await?;
        Ok(Html(format!(
            "CUSTOM SHOW {} {}",
            gadget.name,
            failure_line(&conn)
        ))
        .into_response())
    }
    async fn new(conn: Conn) -> Result<Response> {
        Ok(Html(format!("CUSTOM NEW {}", failure_line(&conn))).into_response())
    }
    async fn edit(conn: Conn) -> Result<Response> {
        Ok(Html(format!("CUSTOM EDIT {}", failure_line(&conn))).into_response())
    }
}

/// A page that tries to replace a built-in key.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_clashes"]
struct Clash {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

struct ClashPages;

impl ResourcePages<Clash> for ClashPages {
    async fn extend_context(_: &Conn, _: PageCtx<'_>, extras: &mut Extras) -> Result<()> {
        extras.insert("actions", "gone")
    }
}

/// ADR 0036: `rush_ui` holds the built-in words of every page. An app cannot add it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dpc_reserved"]
struct Reserved {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

struct ReservedPages;

impl ResourcePages<Reserved> for ReservedPages {
    async fn extend_context(_: &Conn, _: PageCtx<'_>, extras: &mut Extras) -> Result<()> {
        extras.insert("rush_ui", "mine")
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/orders" => derived Order with OrderPages {
        actions assign;
        resources "/order_lines" => derived OrderLine;
    }
    resources "/categories" => derived Category;
    resources "/products" => derived Product;
    resources "/bins" => derived Bin;
    resources "/crates" => derived Crate;
    resources "/shelves" => derived Shelf;
    resources "/books" => derived Book;
    resources "/gadgets" => derived Gadget with GadgetPages { actions rename; };
    resources "/clashes" => derived Clash with ClashPages;
    resources "/reserved" => derived Reserved with ReservedPages;
    resources "/aisles" => derived Aisle;
    resources "/lamps" => derived Lamp;
    resources "/vaults" => derived Vault;
    resources "/deposits" => derived Deposit;
    resources "/chromes" => derived Chrome with ChromePages;
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

fn templates() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("dpc").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        let page = |body: &str| {
            format!(r#"{{% extends "onrush:layout" %}}{{% block content %}}{body}{{% endblock %}}"#)
        };
        for (name, body) in [
            (
                "orders_show.html",
                "SHOW extra={{ extra }} kind={{ kind }} failed={{ failed }} rec={{ has_record }} \
                 errors={{ errors | join(',') }} children={% for c in children %}{{ c.label }}@{{ c.url }};{% endfor %} \
                 {% for a in actions %}{{ a.form }}{% endfor %}",
            ),
            (
                "orders_index.html",
                "INDEX extra={{ extra }} kind={{ kind }} failed={{ failed }} rec={{ has_record }}",
            ),
            (
                "orders_form.html",
                "FORM extra={{ extra }} kind={{ kind }} failed={{ failed }} rec={{ has_record }} {{ form }}",
            ),
        ] {
            std::fs::write(dir.join(name), page(body)).unwrap();
        }
        onrush_view::templating::configure_dir(&dir);
    });
}

async fn setup() -> (TestClient, Repo) {
    templates();
    let repo = Repo::builder()
        .register::<Order>()
        .register::<OrderLine>()
        .register::<Category>()
        .register::<Product>()
        .register::<Bin>()
        .register::<Crate>()
        .register::<Shelf>()
        .register::<Book>()
        .register::<Gadget>()
        .register::<Clash>()
        .register::<Reserved>()
        .register::<Aisle>()
        .register::<Lamp>()
        .register::<Staff>()
        .register::<Vault>()
        .register::<Deposit>()
        .register::<Chrome>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn order(repo: &Repo) -> Order {
    repo.create_with::<Order>(Changeset::new().put(Order::NAME, "o1"))
        .await
        .unwrap()
}

async fn category(repo: &Repo, name: &str) -> Category {
    repo.create_with::<Category>(Changeset::new().put(Category::NAME, name))
        .await
        .unwrap()
}

// ---- extend_context ----------------------------------------------------------------------------

#[tokio::test]
async fn extend_context_reaches_every_page_and_marks_escaping() {
    let (client, repo) = setup().await;
    let o = order(&repo).await;
    client.get("/").await.assert_ok();

    // A plain string is escaped; the page kind and the record are told.
    let index = client.get("/orders").await;
    index
        .assert_ok()
        .assert_text_contains("INDEX extra=EXTRA&lt;b&gt; kind=Index failed=false rec=false");
    let show = client.get(&format!("/orders/{}", o.id)).await;
    show.assert_ok()
        .assert_text_contains("kind=Show failed=false rec=true");
    client
        .get("/orders/new")
        .await
        .assert_ok()
        .assert_text_contains("FORM extra=EXTRA&lt;b&gt; kind=New failed=false rec=false");
    client
        .get(&format!("/orders/{}/edit", o.id))
        .await
        .assert_ok()
        .assert_text_contains("kind=Edit failed=false rec=true");
}

#[tokio::test]
async fn every_re_render_after_a_refused_write_is_extended_and_carries_the_failure() {
    let (client, repo) = setup().await;
    let o = order(&repo).await;
    client.get("/").await.assert_ok();

    // A refused create: the new form, a 422, the hook ran, the input is kept.
    let created = client.post_form("/orders", &[("name", "")]).await;
    created.assert_status(422);
    created.assert_text_contains("FORM extra=EXTRA&lt;b&gt; kind=New failed=true");

    // A refused update.
    let path = format!("/orders/{}", o.id);
    let updated = client.submit("patch", &path, &[("name", "")]).await;
    updated.assert_status(422);
    updated.assert_text_contains("kind=Edit failed=true rec=true");

    // A refused action: the app's show template, extended, with the action's errors.
    let category = category(&repo, "Tools").await;
    let refused = client
        .post_form(
            &format!("{path}/assign"),
            &[("category_id", &category.id.to_string()), ("note", "x")],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains("SHOW extra=EXTRA&lt;b&gt; kind=Show failed=true rec=true");
    refused.assert_text_contains("should be at least 3 character(s)");
}

#[tokio::test]
async fn a_page_method_of_the_app_is_used_after_a_refused_write() {
    let (client, repo) = setup().await;
    let g = repo
        .create_with::<Gadget>(Changeset::new().put(Gadget::NAME, "g"))
        .await
        .unwrap();
    client.get("/").await.assert_ok();
    let path = format!("/gadgets/{}", g.id);

    // A plain GET: no failure.
    client
        .get(&path)
        .await
        .assert_ok()
        .assert_text_contains("CUSTOM SHOW g NO FAILURE");

    // A refused action re-renders through the custom `show`, with the action's status.
    let refused = client
        .post_form(&format!("{path}/rename"), &[("name", "")])
        .await;
    refused.assert_status(422);
    refused
        .assert_text_contains("CUSTOM SHOW g FAILURE page=Show action=Some(\"rename\") status=422");

    // A refused create re-renders through the custom `new`.
    let created = client.post_form("/gadgets", &[("name", "")]).await;
    created.assert_status(422);
    created.assert_text_contains("CUSTOM NEW FAILURE page=New action=None status=422");

    // A refused update re-renders through the custom `edit`.
    let updated = client.submit("patch", &path, &[("name", "")]).await;
    updated.assert_status(422);
    updated.assert_text_contains("CUSTOM EDIT FAILURE page=Edit action=None status=422");
    assert_eq!(repo.fetch::<Gadget>(g.id).await.unwrap().unwrap().name, "g");
}

#[tokio::test]
async fn extend_context_cannot_replace_a_built_in_key() {
    let (client, repo) = setup().await;
    let c = repo
        .create_with::<Clash>(Changeset::new().put(Clash::NAME, "c"))
        .await
        .unwrap();
    client
        .get(&format!("/clashes/{}", c.id))
        .await
        .assert_status(500);
    // The index has no `actions`, so the same hook is fine there.
    client.get("/clashes").await.assert_ok();
}

#[tokio::test]
async fn extend_context_cannot_add_rush_ui() {
    let (client, repo) = setup().await;
    let r = repo
        .create_with::<Reserved>(Changeset::new().put(Reserved::NAME, "r"))
        .await
        .unwrap();
    client.get("/reserved").await.assert_status(500);
    client.get("/reserved/new").await.assert_status(500);
    client
        .get(&format!("/reserved/{}", r.id))
        .await
        .assert_status(500);
}

#[test]
fn the_page_kind_is_comparable() {
    assert_eq!(PageKind::Show, PageKind::Show);
}

// ---- children ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_derived_parent_links_to_its_derived_children() {
    let (client, repo) = setup().await;
    let o = order(&repo).await;
    let show = client.get(&format!("/orders/{}", o.id)).await;
    show.assert_ok()
        .assert_text_contains(&format!("Order lines@/orders/{}/order_lines;", o.id));
    // A resource without derived children has none.
    let c = category(&repo, "x").await;
    let page = client.get(&format!("/categories/{}", c.id)).await;
    assert!(
        !page.text().contains("resource-children"),
        "{}",
        page.text()
    );
}

// ---- references --------------------------------------------------------------------------------

#[tokio::test]
async fn a_writable_foreign_key_is_a_select_of_the_labelled_rows() {
    let (client, repo) = setup().await;
    let b = category(&repo, "Beta").await;
    let a = category(&repo, "alpha").await;
    client.log_in(1_i64);

    let form = client.get("/products/new").await;
    form.assert_ok();
    let text = form.text();
    assert!(
        text.contains(r#"<select id="field_category_id" name="category_id" required>"#),
        "{text}"
    );
    // A blank option first, then the rows by label (case-insensitive).
    let blank = text.find(r#"<option value=""></option>"#).unwrap();
    let alpha = text
        .find(&format!(r#"<option value="{}">alpha</option>"#, a.id))
        .unwrap();
    let beta = text
        .find(&format!(r#"<option value="{}">Beta</option>"#, b.id))
        .unwrap();
    assert!(blank < alpha && alpha < beta, "{text}");

    // The select works: a create through it.
    let created = client
        .post_form(
            "/products",
            &[("title", "P"), ("category_id", &a.id.to_string())],
        )
        .await;
    created.assert_status(303);
    let id = created
        .redirect_target()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();

    // The edit form selects the stored row, and a refused update keeps the choice.
    let edit = client.get(&format!("/products/{id}/edit")).await;
    edit.assert_text_contains(&format!(
        r#"<option value="{}" selected>alpha</option>"#,
        a.id
    ));
    let refused = client
        .submit(
            "patch",
            &format!("/products/{id}"),
            &[("title", ""), ("category_id", &b.id.to_string())],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains(&format!(
        r#"<option value="{}" selected>Beta</option>"#,
        b.id
    ));
}

#[tokio::test]
async fn a_target_without_a_label_gets_no_select() {
    let (client, repo) = setup().await;
    repo.create_with::<Bin>(Changeset::new().put(Bin::NAME, "bin"))
        .await
        .unwrap();
    let form = client.get("/crates/new").await;
    form.assert_ok();
    assert!(!form.text().contains("bin_id"), "{}", form.text());
}

#[tokio::test]
async fn an_action_input_that_references_a_resource_is_a_select() {
    let (client, repo) = setup().await;
    let o = order(&repo).await;
    let c = category(&repo, "Tools").await;
    client.log_in(1_i64);
    let show = client.get(&format!("/orders/{}", o.id)).await;
    show.assert_ok();
    show.assert_text_contains(r#"<select id="field_category_id" name="category_id" required>"#);
    show.assert_text_contains(&format!(r#"<option value="{}">Tools</option>"#, c.id));
    // The other input is still a text box.
    show.assert_text_contains(r#"name="note""#);
}

#[tokio::test]
async fn the_options_are_the_rows_the_viewer_can_read() {
    let (client, repo) = setup().await;
    let mine = repo
        .create_with::<Shelf>(
            Changeset::new()
                .put(Shelf::NAME, "mine")
                .put(Shelf::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    repo.create_with::<Shelf>(
        Changeset::new()
            .put(Shelf::NAME, "theirs")
            .put(Shelf::OWNER_ID, 2_i64),
    )
    .await
    .unwrap();
    client.get("/").await.assert_ok();

    // Anonymous: the target is actor-aware and shows nothing, so no select.
    let anon = client.get("/books/new").await;
    anon.assert_ok();
    assert!(!anon.text().contains("shelf_id"), "{}", anon.text());

    client.log_in(1_i64);
    let form = client.get("/books/new").await;
    form.assert_ok()
        .assert_text_contains(&format!(r#"<option value="{}">mine</option>"#, mine.id));
    assert!(!form.text().contains("theirs"), "{}", form.text());
}

#[tokio::test]
async fn a_long_list_becomes_searchable_and_keeps_the_selected_key() {
    let (client, repo) = setup().await;
    let kept = category(&repo, "zebra").await;
    for i in 1..onrush_orm::CHOICES_MAX {
        category(&repo, &format!("c{i:03}")).await;
    }
    client.log_in(1_i64);
    // Exactly the cap is still a select.
    client
        .get("/products/new")
        .await
        .assert_ok()
        .assert_text_contains("<select");
    category(&repo, "one too many").await;
    client
        .get("/products/new")
        .await
        .assert_ok()
        .assert_text_contains("_rush_find_category_id");
    let found = client
        .request(
            "GET",
            &format!(
                "/products/new?_rush_find_category_id=too%20many&category_id={}",
                kept.id
            ),
            &[("hx-request", "true")],
            "",
        )
        .await;
    found
        .assert_ok()
        .assert_text_contains("one too many")
        .assert_text_contains("zebra")
        .assert_text_contains("selected");
    assert!(!found.text().contains("c003"));
}

// ---- an override cannot drop the edge policy ----------------------------------------------------

/// `GadgetPages` replaces three page methods, and the app installs an edge `Policy` that refuses
/// `rename`. The action route is the engine's: it asks the policy first. There is no page method
/// to override, so the refusal holds for every `ResourcePages` type.
#[tokio::test]
async fn an_app_with_custom_pages_still_has_its_actions_gated_by_the_edge_policy() {
    use onrush_web::authz::{Action as EdgeAction, AuthzContext, Policy, shared};

    struct NoRename;
    #[async_trait::async_trait]
    impl Policy for NoRename {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            _resource: onrush_web::authz::ResourceRef,
            action: EdgeAction,
            _id: Option<AnyId>,
        ) -> Result<()> {
            match action {
                EdgeAction::Custom("rename") => Err(Error::forbidden("renaming is closed")),
                _ => Ok(()),
            }
        }
    }

    templates();
    let repo = Repo::builder()
        .register::<Gadget>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes()
        .layer(Extension(shared(NoRename)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let g = repo
        .create_with::<Gadget>(Changeset::new().put(Gadget::NAME, "g"))
        .await
        .unwrap();
    client.get("/").await.assert_ok();
    client
        .post_form(&format!("/gadgets/{}/rename", g.id), &[("name", "new")])
        .await
        .assert_status(403);
    assert_eq!(repo.fetch::<Gadget>(g.id).await.unwrap().unwrap().name, "g");
}

// ---- adversarial checks (validation of ADR 0011) ----------------------------------------------

#[tokio::test]
async fn an_anonymous_viewer_gets_the_select_of_a_mounted_trusted_target_without_an_edge_policy() {
    let (client, repo) = setup().await;
    category(&repo, "Open supplier").await;
    client.get("/").await.assert_ok();
    // The pages of the target are mounted and open to this viewer: the same rows, so the
    // select adds nothing that the viewer could not read (R4-6).
    client
        .get("/categories")
        .await
        .assert_ok()
        .assert_text_contains("Open supplier");
    let form = client.get("/products/new").await;
    form.assert_ok();
    assert!(form.text().contains("<select"), "{}", form.text());
    assert!(form.text().contains("Open supplier"), "{}", form.text());
    let o = order(&repo).await;
    let show = client.get(&format!("/orders/{}", o.id)).await;
    show.assert_ok();
    // The action input is a select of the same rows.
    show.assert_text_contains(r#"name="category_id""#);
    assert!(show.text().contains("<select"), "{}", show.text());
}

#[tokio::test]
async fn an_edge_policy_that_refuses_list_hides_the_select() {
    use onrush_web::authz::{Action as EdgeAction, AuthzContext, Policy, shared};

    struct NoCategoryList;
    #[async_trait::async_trait]
    impl Policy for NoCategoryList {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            resource: onrush_web::authz::ResourceRef,
            action: EdgeAction,
            _id: Option<AnyId>,
        ) -> Result<()> {
            if resource.is::<Category>() && action == EdgeAction::List {
                Err(Error::forbidden("no"))
            } else {
                Ok(())
            }
        }
    }

    let (_, repo) = setup().await;
    category(&repo, "Hidden").await;
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes()
        .layer(Extension(shared(NoCategoryList)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.log_in(1_i64);
    let form = client.get("/products/new").await;
    form.assert_ok();
    assert!(!form.text().contains("Hidden"), "{}", form.text());
}

#[tokio::test]
async fn a_soft_deleted_target_row_is_not_an_option() {
    let (client, repo) = setup().await;
    let kept = repo
        .create_with::<Aisle>(Changeset::new().put(Aisle::NAME, "kept"))
        .await
        .unwrap();
    let gone = repo
        .create_with::<Aisle>(Changeset::new().put(Aisle::NAME, "gone"))
        .await
        .unwrap();
    assert!(repo.destroy::<Aisle>(gone.id).await.unwrap());
    client.log_in(1_i64);
    let form = client.get("/lamps/new").await;
    form.assert_ok()
        .assert_text_contains(&format!(r#"<option value="{}">kept</option>"#, kept.id));
    assert!(
        !form.text().contains(&gone.id.to_string()),
        "{}",
        form.text()
    );
}

async fn staff(repo: &Repo, role: &str) -> Staff {
    repo.create_with::<Staff>(
        Changeset::new()
            .put(Staff::NAME, "s")
            .put(Staff::ROLE, role),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_target_with_a_role_rule_lists_rows_by_the_roles_of_the_request() {
    let (client, repo) = setup().await;
    // `System` writes the seed rows; the read rule is for the viewers.
    let vault = repo
        .create_with::<Vault>(Changeset::new().put(Vault::NAME, "Main vault"))
        .await
        .unwrap();
    let (boss, till) = (staff(&repo, "manager").await, staff(&repo, "cashier").await);

    client.log_in(till.id);
    let form = client.get("/deposits/new").await;
    form.assert_ok();
    assert!(!form.text().contains("Main vault"), "{}", form.text());

    // The roles are read for each request: the page is not a 500 (an unresolved actor), and a
    // manager sees the row.
    client.log_in(boss.id);
    client
        .get("/deposits/new")
        .await
        .assert_ok()
        .assert_text_contains(&format!(
            r#"<option value="{}">Main vault</option>"#,
            vault.id
        ));

    // A demotion applies at the next request.
    repo.query::<Staff>()
        .filter(Staff::ID.eq(boss.id))
        .update_all(Changeset::new().put(Staff::ROLE, "cashier"))
        .await
        .unwrap();
    let form = client.get("/deposits/new").await;
    form.assert_ok();
    assert!(!form.text().contains("Main vault"), "{}", form.text());
}

#[tokio::test]
async fn an_edit_form_keeps_a_stored_reference_that_the_viewer_cannot_read() {
    let (client, repo) = setup().await;
    let theirs = repo
        .create_with::<Shelf>(
            Changeset::new()
                .put(Shelf::NAME, "theirs")
                .put(Shelf::OWNER_ID, 2_i64),
        )
        .await
        .unwrap();
    let mine = repo
        .create_with::<Shelf>(
            Changeset::new()
                .put(Shelf::NAME, "mine")
                .put(Shelf::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let book = repo
        .create_with::<Book>(
            Changeset::new()
                .put(Book::TITLE, "b")
                .put(Book::SHELF_ID, theirs.id),
        )
        .await
        .unwrap();
    client.log_in(1_i64);
    let edit = client.get(&format!("/books/{}/edit", book.id)).await;
    edit.assert_ok();
    let text = edit.text();
    // The stored key is kept as an option, named by its key only: its label stays hidden.
    assert!(
        text.contains(&format!(
            r#"<option value="{0}" selected>{0}</option>"#,
            theirs.id
        )),
        "{text}"
    );
    assert!(!text.contains("theirs"), "{text}");
    assert!(text.contains(&format!(r#"<option value="{}">mine</option>"#, mine.id)));
    // Saving the form unchanged keeps the reference.
    client
        .submit(
            "patch",
            &format!("/books/{}", book.id),
            &[("title", "renamed"), ("shelf_id", &theirs.id.to_string())],
        )
        .await
        .assert_status(303);
    let stored = repo.fetch::<Book>(book.id).await.unwrap().unwrap();
    assert_eq!(
        (stored.title.as_str(), stored.shelf_id),
        ("renamed", theirs.id)
    );
}

#[tokio::test]
async fn extend_context_cannot_add_a_key_of_the_layout() {
    let (client, repo) = setup().await;
    let c = repo
        .create_with::<Chrome>(Changeset::new().put(Chrome::NAME, "c"))
        .await
        .unwrap();
    client
        .get(&format!("/chromes/{}", c.id))
        .await
        .assert_status(500);
}

#[tokio::test]
async fn a_re_render_carries_a_csrf_token_and_the_failure_ends_with_the_request() {
    let (client, repo) = setup().await;
    let o = order(&repo).await;
    client.get("/").await.assert_ok();
    let refused = client
        .submit("patch", &format!("/orders/{}", o.id), &[("name", "")])
        .await;
    refused.assert_status(422);
    refused.assert_text_contains(r#"name="_csrf_token""#);
    refused.assert_text_contains("failed=true");
    // The next request is a plain page: the failure lived in that request's `Conn` only.
    client
        .get(&format!("/orders/{}/edit", o.id))
        .await
        .assert_ok()
        .assert_text_contains("failed=false");
}
