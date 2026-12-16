//! ADR 0017: the derived pages for related data. A `belongs_to` key is labelled by its relation,
//! prints the label of its target (a link, read as the viewer, `(hidden)` when unreadable), and a
//! required key never vanishes from the form. An anonymous browser is sent to the login page.
//! An action button follows the state of the row, and the flash text reads naturally.

use onrush::crud::LoginPage;
use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// Actor-aware target: the owner reads it, nobody else.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_customers"]
struct Customer {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

/// Not actor-aware: trusted on the derived pages.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
    #[rush(required)]
    #[index]
    customer_id: Uuid,
    #[belongs_to(key = customer_id, references = id)]
    customer: BelongsTo<Customer>,
}

impl Order {
    fn is_open(&self) -> bool {
        self.status != "closed"
    }

    fn is_closed(&self) -> bool {
        self.status == "closed"
    }
}

#[onrush::actions]
impl Order {
    /// Close the order.
    #[action(available = Self::is_open, done = "Order closed.")]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "closed"))
    }

    /// Open it again.
    #[action(available = Self::is_closed)]
    fn reopen(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::STATUS, "open"))
    }
}

/// A trusted target with a label, and no edge policy.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_vendors"]
struct Vendor {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_purchases"]
struct Purchase {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(required)]
    #[index]
    vendor_id: Uuid,
    #[belongs_to(key = vendor_id, references = id)]
    vendor: BelongsTo<Vendor>,
}

fn gizmo_label(g: &Gizmo) -> String {
    g.name.clone()
}

/// The picker adds the live price, which the page does not print.
fn gizmo_picker(g: &Gizmo) -> String {
    format!("{} (price {})", g.name, g.price)
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_gizmos"]
#[rush(label_with = gizmo_label, picker_label_with = gizmo_picker)]
struct Gizmo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(required)]
    price: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_fittings"]
struct Fitting {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(required)]
    #[index]
    gizmo_id: Uuid,
    #[belongs_to(key = gizmo_id, references = id)]
    gizmo: BelongsTo<Gizmo>,
}

/// A trusted target with a label that the app does not mount: its pages do not exist, so an
/// anonymous viewer reads no label of it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_warehouses"]
struct Warehouse {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_shipments"]
struct Shipment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(required)]
    #[index]
    warehouse_id: Uuid,
    #[belongs_to(key = warehouse_id, references = id)]
    warehouse: BelongsTo<Warehouse>,
}

/// A target without `#[rush(label)]`: its key stays raw.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_depots"]
struct Depot {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_crates"]
struct Crate {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    depot_id: Option<Uuid>,
    #[belongs_to(key = depot_id, references = id)]
    depot: BelongsTo<Option<Depot>>,
}

/// Actor-aware: an anonymous viewer is a `401`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    owner_id: i64,
}

/// Actor-aware, with a read policy and soft delete: the owner, or anyone for a public shop.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_shops"]
struct Shop {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(readonly)]
    public: bool,
    #[rush(actor)]
    owner_id: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

#[onrush::actions]
impl Shop {
    /// The owner reads its shops; anyone reads a public one.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Shop> {
        Filter::owned_by(actor).or(Shop::PUBLIC.eq(true))
    }
}

/// Trusted, with a key into the policy-read target.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_visits"]
struct Visit {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(required)]
    #[index]
    shop_id: Uuid,
    #[belongs_to(key = shop_id, references = id)]
    shop: BelongsTo<Shop>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_halls"]
struct Hall {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[has_many]
    rooms: HasMany<Room>,
}

/// A parent-scoped target: its read needs `under`, which a reference does not carry.
#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_rooms"]
struct Room {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(parent)]
    #[index]
    hall_id: Uuid,
    #[belongs_to(key = hall_id, references = id)]
    hall: BelongsTo<Hall>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_bookings"]
struct Booking {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    room_id: Option<Uuid>,
    #[belongs_to(key = room_id, references = id)]
    room: BelongsTo<Option<Room>>,
}

/// A target without a show page: its label prints, with no link.
#[derive(Clone, toasty::Model, Resource)]
#[rush(operations(list, create))]
#[table = "drel_brands"]
struct Brand {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "drel_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    brand_id: Option<Uuid>,
    #[belongs_to(key = brand_id, references = id)]
    brand: BelongsTo<Option<Brand>>,
}

onrush::routes! {
    resources "/customers" => derived Customer;
    resources "/orders" => derived Order { actions close, reopen; };
    resources "/vendors" => derived Vendor;
    resources "/purchases" => derived Purchase;
    resources "/shipments" => derived Shipment;
    resources "/gizmos" => derived Gizmo;
    resources "/fittings" => derived Fitting;
    resources "/depots" => derived Depot;
    resources "/crates" => derived Crate;
    resources "/notes" => derived Note;
    resources "/shops" => derived Shop;
    resources "/visits" => derived Visit;
    resources "/halls" => derived Hall { resources "/rooms" => derived Room; };
    resources "/bookings" => derived Booking;
    resources "/brands" => derived Brand;
    resources "/products" => derived Product;
}

async fn setup() -> (TestClient, Repo) {
    setup_with(None).await
}

/// An app; `login` is the [`LoginPage`] it manages, if any.
async fn setup_with(login: Option<&str>) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Customer>()
        .register::<Order>()
        .register::<Vendor>()
        .register::<Purchase>()
        .register::<Warehouse>()
        .register::<Shipment>()
        .register::<Gizmo>()
        .register::<Fitting>()
        .register::<Depot>()
        .register::<Crate>()
        .register::<Note>()
        .register::<Shop>()
        .register::<Visit>()
        .register::<Hall>()
        .register::<Room>()
        .register::<Booking>()
        .register::<Brand>()
        .register::<Product>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    if let Some(path) = login {
        state = state.manage(LoginPage::at(path));
    }
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn customer(repo: &Repo, name: &str, owner: i64) -> Customer {
    repo.create_with::<Customer>(
        Changeset::new()
            .put(Customer::NAME, name)
            .put(Customer::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn order(repo: &Repo, title: &str, customer_id: Uuid) -> Order {
    repo.create_with::<Order>(
        Changeset::new()
            .put(Order::TITLE, title)
            .put(Order::CUSTOMER_ID, customer_id),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_key_is_labelled_by_its_relation_on_every_derived_page() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let mine = customer(&repo, "Mine", 1).await;
    let o = order(&repo, "First", mine.id).await;

    let form = client.get("/orders/new").await;
    form.assert_ok();
    assert!(
        form.text().contains(">Customer</label>"),
        "form: {}",
        form.text()
    );
    assert!(!form.text().contains("Customer id"), "{}", form.text());

    let index = client.get("/orders").await;
    index.assert_ok();
    assert!(index.text().contains(r#"<th scope="col">Customer</th>"#));
    assert!(!index.text().contains("Customer id"));

    let show = client.get(&format!("/orders/{}", o.id)).await;
    show.assert_ok();
    assert!(show.text().contains("<dt>Customer</dt>"), "{}", show.text());
    assert!(!show.text().contains("Customer id"));

    let edit = client.get(&format!("/orders/{}/edit", o.id)).await;
    edit.assert_ok();
    assert!(edit.text().contains(">Customer</label>"));
}

#[tokio::test]
async fn show_and_index_print_the_label_as_a_link_read_as_the_viewer() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let mine = customer(&repo, "Mine Ltd", 1).await;
    let secret = customer(&repo, "Secret Corp", 2).await;
    let ghost = Uuid::new_v4();
    let o_mine = order(&repo, "Mine order", mine.id).await;
    let o_secret = order(&repo, "Secret order", secret.id).await;
    // A key that names no row: the database refuses one since 0.30, so the row is written
    // with the keys off, as a database from before 0.30 could hold it.
    let o_ghost = {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement("PRAGMA foreign_keys = OFF")
            .exec(&mut conn)
            .await
            .unwrap();
        let row = Order::create()
            .title("Ghost order")
            .status("")
            .customer_id(ghost)
            .exec(&mut conn)
            .await
            .unwrap();
        toasty::sql::statement("PRAGMA foreign_keys = ON")
            .exec(&mut conn)
            .await
            .unwrap();
        row
    };

    let index = client.get("/orders").await;
    index.assert_ok();
    let html = index.text();
    assert!(
        html.contains(&format!(r#"<a href="/customers/{}">Mine Ltd</a>"#, mine.id)),
        "{html}"
    );
    // The key of a readable row is replaced by its label; an unreadable or missing row
    // prints the neutral marker, and neither its label nor its key reaches the page.
    assert!(!html.contains(&format!("<td>{}</td>", mine.id)), "{html}");
    assert!(html.contains("(hidden)"), "{html}");
    assert!(!html.contains("Secret Corp"), "{html}");
    assert!(!html.contains(&secret.id.to_string()), "{html}");
    assert!(!html.contains(&ghost.to_string()), "{html}");

    let show = client.get(&format!("/orders/{}", o_mine.id)).await;
    show.assert_ok();
    assert!(
        show.text().contains(&format!(
            r#"<dd><a href="/customers/{}">Mine Ltd</a></dd>"#,
            mine.id
        )),
        "{}",
        show.text()
    );

    for hidden in [o_secret.id, o_ghost.id] {
        let page = client.get(&format!("/orders/{hidden}")).await;
        page.assert_ok();
        let html = page.text();
        assert!(html.contains("<dd>(hidden)</dd>"), "{html}");
        assert!(!html.contains("Secret Corp"), "{html}");
        assert!(!html.contains(&secret.id.to_string()), "{html}");
        assert!(!html.contains(&ghost.to_string()), "{html}");
    }
}

#[tokio::test]
async fn a_page_of_many_rows_resolves_every_label() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    for i in 0..20 {
        let c = customer(&repo, &format!("Client {i:02}"), 1).await;
        order(&repo, &format!("Order {i:02}"), c.id).await;
    }
    let index = client.get("/orders").await;
    index.assert_ok();
    for i in 0..20 {
        assert!(
            index.text().contains(&format!("Client {i:02}</a>")),
            "client {i}"
        );
    }
    assert!(!index.text().contains("(hidden)"));
}

#[tokio::test]
async fn a_target_without_a_label_keeps_the_raw_key() {
    let (client, repo) = setup().await;
    let depot = repo
        .create_with::<Depot>(Changeset::new().put(Depot::NAME, "North"))
        .await
        .unwrap();
    let c = repo
        .create_with::<Crate>(
            Changeset::new()
                .put(Crate::TITLE, "box")
                .put(Crate::DEPOT_ID, depot.id),
        )
        .await
        .unwrap();
    let show = client.get(&format!("/crates/{}", c.id)).await;
    show.assert_ok();
    assert!(
        show.text().contains(&depot.id.to_string()),
        "{}",
        show.text()
    );
    assert!(show.text().contains("<dt>Depot</dt>"));
}

#[tokio::test]
async fn an_anonymous_viewer_follows_what_it_can_read_of_a_trusted_target() {
    let (client, repo) = setup().await;
    let vendor = repo
        .create_with::<Vendor>(Changeset::new().put(Vendor::NAME, "Acme"))
        .await
        .unwrap();
    let p = repo
        .create_with::<Purchase>(
            Changeset::new()
                .put(Purchase::TITLE, "bolts")
                .put(Purchase::VENDOR_ID, vendor.id),
        )
        .await
        .unwrap();

    // Anonymous, and the app mounts the pages of `Vendor` (open to the same viewer): the form
    // has the select, the show page the label and its link (R4-6).
    let form = client.get("/purchases/new").await;
    form.assert_ok();
    let html = form.text();
    assert!(html.contains(r#"name="vendor_id""#), "{html}");
    assert!(html.contains("<select"), "{html}");
    assert!(html.contains("Acme"), "{html}");
    assert!(html.contains(">Vendor</label>"), "{html}");
    let show = client.get(&format!("/purchases/{}", p.id)).await;
    assert!(
        show.text()
            .contains(&format!(r#"<a href="/vendors/{}">Acme</a>"#, vendor.id)),
        "{}",
        show.text()
    );
    // The same viewer opens the page that the label links to.
    client
        .get(&format!("/vendors/{}", vendor.id))
        .await
        .assert_ok();

    // A signed-in viewer reads the same.
    client.log_in(1_i64);
    let form = client.get("/purchases/new").await;
    assert!(form.text().contains("<select"), "{}", form.text());
    assert!(form.text().contains("Acme"));
}

#[tokio::test]
async fn an_anonymous_viewer_reads_nothing_of_a_trusted_target_without_pages() {
    let (client, repo) = setup().await;
    let warehouse = repo
        .create_with::<Warehouse>(Changeset::new().put(Warehouse::NAME, "Dock 9"))
        .await
        .unwrap();
    let s = repo
        .create_with::<Shipment>(
            Changeset::new()
                .put(Shipment::TITLE, "crate")
                .put(Shipment::WAREHOUSE_ID, warehouse.id),
        )
        .await
        .unwrap();
    // No pages of `Warehouse`: the viewer could not open it, so no select and `(hidden)`.
    let form = client.get("/shipments/new").await;
    let html = form.text();
    assert!(html.contains(r#"name="warehouse_id""#), "{html}");
    assert!(
        !html.contains("<select") && !html.contains("Dock 9"),
        "{html}"
    );
    let show = client.get(&format!("/shipments/{}", s.id)).await;
    assert!(show.text().contains("<dd>(hidden)</dd>"), "{}", show.text());
    assert!(!show.text().contains("Dock 9"));
    // A signed-in viewer reads it, as before.
    client.log_in(1_i64);
    let form = client.get("/shipments/new").await;
    assert!(form.text().contains("Dock 9"), "{}", form.text());
}

async fn note(repo: &Repo) -> Note {
    repo.create_with::<Note>(
        Changeset::new()
            .put(Note::BODY, "n")
            .put(Note::OWNER_ID, 1_i64),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn an_anonymous_browser_is_sent_to_the_login_page_of_its_own_app() {
    // Two apps in one process: the login page is state of one app, never process-wide. The
    // vendors index stands in for a login page here: anonymous viewers can open it.
    let (with_login, repo) = setup_with(Some("/vendors")).await;
    let n = note(&repo).await;
    let (without, other) = setup().await;
    let m = note(&other).await;

    let browser = with_login.get("/notes").await;
    browser.assert_status(303);
    assert_eq!(browser.redirect_target(), Some("/vendors"));
    let page = with_login.follow_redirect(&browser).await;
    assert!(
        page.text().contains("You must log in to access this page."),
        "{}",
        page.text()
    );
    // A member page of an actor-aware resource hides a row as `404`: the anonymous browser is
    // sent to log in for a readable, a hidden and a missing key alike, so nothing is told apart.
    for key in [n.id, Uuid::new_v4()] {
        let away = with_login.get(&format!("/notes/{key}")).await;
        away.assert_status(303);
        assert_eq!(away.redirect_target(), Some("/vendors"));
    }
    // A trusted resource keeps its `404` for a missing key.
    with_login
        .get(&format!("/vendors/{}", Uuid::new_v4()))
        .await
        .assert_status(404);
    // The app without a login page keeps the `401`, before and after the other one answered.
    without.get("/notes").await.assert_status(401);
    with_login
        .get(&format!("/notes/{}", n.id))
        .await
        .assert_status(303);
    without
        .get(&format!("/notes/{}", m.id))
        .await
        .assert_status(404);

    // An htmx fragment request and a JSON client keep the `401`. A boosted navigation is a page,
    // and htmx gets the redirect as `HX-Redirect`.
    let htmx = with_login
        .request("GET", "/notes", &[("hx-request", "true")], "")
        .await;
    htmx.assert_status(401);
    let json = with_login
        .request("GET", "/notes", &[("accept", "application/json")], "")
        .await;
    json.assert_status(401);
    let boosted = with_login
        .request(
            "GET",
            "/notes",
            &[("hx-request", "true"), ("hx-boosted", "true")],
            "",
        )
        .await;
    // htmx navigates on `HX-Redirect` (a `200`: it never sees a `3xx`).
    boosted.assert_ok();
    assert_eq!(boosted.header("hx-redirect"), Some("/vendors"));

    // A signed-in viewer is not redirected: its hidden row stays a `404`.
    with_login.log_in(2_i64);
    with_login.get("/notes").await.assert_ok();
    with_login
        .get(&format!("/notes/{}", n.id))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn the_login_page_itself_is_never_redirected_to_itself() {
    // A misconfigured app whose login page is a derived page that needs a user: a `401`, no loop.
    let (client, repo) = setup_with(Some("/notes")).await;
    let n = note(&repo).await;
    client.get("/notes").await.assert_status(401);
    let away = client.get(&format!("/notes/{}", n.id)).await;
    away.assert_status(303);
    assert_eq!(away.redirect_target(), Some("/notes"));
}

#[test]
#[should_panic(expected = "local path")]
fn a_login_page_off_the_origin_is_refused_at_boot() {
    let _ = LoginPage::at("//evil.example/login");
}

#[tokio::test]
async fn an_action_button_follows_the_state_of_the_row() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let mine = customer(&repo, "Mine", 1).await;
    let o = order(&repo, "First", mine.id).await;
    let close = format!(r#"action="/orders/{}/close""#, o.id);
    let reopen = format!(r#"action="/orders/{}/reopen""#, o.id);

    let open = client.get(&format!("/orders/{}", o.id)).await;
    assert!(open.text().contains(&close), "{}", open.text());
    assert!(!open.text().contains(&reopen), "{}", open.text());

    // The flash is the action's own text.
    let done = client
        .post_form(&format!("/orders/{}/close", o.id), &[])
        .await;
    done.assert_status(303);
    let shown = client.follow_redirect(&done).await;
    assert!(shown.text().contains("Order closed."), "{}", shown.text());
    assert!(!shown.text().contains(&close), "{}", shown.text());
    assert!(shown.text().contains(&reopen), "{}", shown.text());

    // The default text: the label, then "done".
    let done = client
        .post_form(&format!("/orders/{}/reopen", o.id), &[])
        .await;
    let shown = client.follow_redirect(&done).await;
    assert!(shown.text().contains("Done: reopen."), "{}", shown.text());
    assert!(!shown.text().contains("Order: reopen"), "{}", shown.text());

    // The hint is cosmetic: the route still runs an action that the page hides.
    let again = client
        .post_form(&format!("/orders/{}/reopen", o.id), &[])
        .await;
    again.assert_status(303);
}

#[tokio::test]
async fn a_policy_read_target_prints_only_the_rows_the_viewer_reads() {
    let (client, repo) = setup().await;
    let shop = async |name: &str, owner: i64, public: bool| {
        repo.create_with::<Shop>(
            Changeset::new()
                .put(Shop::NAME, name)
                .put(Shop::OWNER_ID, owner)
                .put(Shop::PUBLIC, public),
        )
        .await
        .unwrap()
    };
    let visit = async |title: &str, shop: Uuid| {
        repo.create_with::<Visit>(
            Changeset::new()
                .put(Visit::TITLE, title)
                .put(Visit::SHOP_ID, shop),
        )
        .await
        .unwrap()
    };
    let open = shop("Open Market", 2, true).await;
    let private = shop("Private Den", 2, false).await;
    let mine = shop("My Corner", 1, false).await;
    let gone = shop("Gone Store", 1, true).await;
    repo.destroy::<Shop>(gone.id).await.unwrap();
    let v_open = visit("a", open.id).await;
    let v_private = visit("b", private.id).await;
    let v_mine = visit("c", mine.id).await;
    let v_gone = visit("d", gone.id).await;

    // Anonymous: the read policy lets anyone read a public shop, and nothing else.
    let index = client.get("/visits").await;
    index.assert_ok();
    let html = index.text();
    assert!(
        html.contains(&format!(r#"<a href="/shops/{}">Open Market</a>"#, open.id)),
        "{html}"
    );
    for (hidden, label) in [
        (&private, "Private Den"),
        (&mine, "My Corner"),
        (&gone, "Gone Store"),
    ] {
        assert!(!html.contains(label), "{label}: {html}");
        assert!(!html.contains(&hidden.id.to_string()), "{label}: {html}");
    }

    // The owner reads its own private shop; a soft-deleted shop stays hidden.
    client.log_in(1_i64);
    let show = client.get(&format!("/visits/{}", v_mine.id)).await;
    assert!(
        show.text()
            .contains(&format!(r#"<a href="/shops/{}">My Corner</a>"#, mine.id)),
        "{}",
        show.text()
    );
    for v in [&v_private, &v_gone] {
        let show = client.get(&format!("/visits/{}", v.id)).await;
        let html = show.text();
        assert!(html.contains("<dd>(hidden)</dd>"), "{html}");
        assert!(
            !html.contains("Private Den") && !html.contains("Gone Store"),
            "{html}"
        );
    }
    let show = client.get(&format!("/visits/{}", v_open.id)).await;
    assert!(show.text().contains("Open Market"));
}

#[tokio::test]
async fn a_forged_key_through_the_plain_input_is_refused() {
    let (client, repo) = setup().await;
    let vendor = repo
        .create_with::<Vendor>(Changeset::new().put(Vendor::NAME, "Acme"))
        .await
        .unwrap();
    // Anonymous: the form has the plain input. A key that names no row is a field error.
    let forged = client
        .post_form(
            "/purchases",
            &[("title", "x"), ("vendor_id", &Uuid::new_v4().to_string())],
        )
        .await;
    forged.assert_status(422);
    assert!(
        forged.text().contains("is not a valid choice"),
        "{}",
        forged.text()
    );
    assert_eq!(repo.count::<Purchase>().await.unwrap(), 0);
    // A real key is accepted, as the JSON edge accepts it.
    client
        .post_form(
            "/purchases",
            &[("title", "x"), ("vendor_id", &vendor.id.to_string())],
        )
        .await
        .assert_status(303);

    // A key of a shop that the viewer cannot read is refused too (ADR 0015), with the same
    // message as a missing row.
    let private = repo
        .create_with::<Shop>(
            Changeset::new()
                .put(Shop::NAME, "Private Den")
                .put(Shop::OWNER_ID, 2_i64),
        )
        .await
        .unwrap();
    client.log_in(1_i64);
    let refused = client
        .post_form(
            "/visits",
            &[("title", "x"), ("shop_id", &private.id.to_string())],
        )
        .await;
    refused.assert_status(422);
    assert!(
        refused.text().contains("is not a valid choice"),
        "{}",
        refused.text()
    );
    assert!(
        !refused.text().contains("Private Den"),
        "{}",
        refused.text()
    );
    assert_eq!(repo.count::<Visit>().await.unwrap(), 0);
}

#[tokio::test]
async fn a_parent_scoped_target_keeps_the_raw_key_and_a_target_without_show_has_no_link() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    let hall = repo
        .create_with::<Hall>(Changeset::new().put(Hall::NAME, "Main"))
        .await
        .unwrap();
    let room = repo
        .create_with::<Room>(
            Changeset::new()
                .put(Room::NAME, "Blue Room")
                .put(Room::HALL_ID, hall.id),
        )
        .await
        .unwrap();
    let booking = repo
        .create_with::<Booking>(
            Changeset::new()
                .put(Booking::TITLE, "b")
                .put(Booking::ROOM_ID, room.id),
        )
        .await
        .unwrap();
    let show = client.get(&format!("/bookings/{}", booking.id)).await;
    show.assert_ok();
    assert!(
        show.text().contains(&room.id.to_string()),
        "{}",
        show.text()
    );
    assert!(!show.text().contains("Blue Room"), "{}", show.text());
    assert!(!show.text().contains("(hidden)"), "{}", show.text());

    let brand = repo
        .create_with::<Brand>(Changeset::new().put(Brand::NAME, "Zest"))
        .await
        .unwrap();
    let product = repo
        .create_with::<Product>(
            Changeset::new()
                .put(Product::TITLE, "p")
                .put(Product::BRAND_ID, brand.id),
        )
        .await
        .unwrap();
    let show = client.get(&format!("/products/{}", product.id)).await;
    show.assert_ok();
    assert!(show.text().contains("<dd>Zest</dd>"), "{}", show.text());
    assert!(!show.text().contains("/brands/"), "{}", show.text());
}

#[tokio::test]
async fn an_edge_policy_that_refuses_show_hides_the_label() {
    use onrush_web::authz::{Action, AuthzContext, Policy, shared};

    struct NoVendorShow;
    #[async_trait::async_trait]
    impl Policy for NoVendorShow {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            resource: onrush_web::authz::ResourceRef,
            action: Action,
            _id: Option<AnyId>,
        ) -> Result<()> {
            if resource.is::<Vendor>() && action == Action::Show {
                Err(Error::forbidden("no"))
            } else {
                Ok(())
            }
        }
    }

    let (_, repo) = setup().await;
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes()
        .layer(Extension(shared(NoVendorShow)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.log_in(1_i64);
    let vendor = repo
        .create_with::<Vendor>(Changeset::new().put(Vendor::NAME, "Acme"))
        .await
        .unwrap();
    let p = repo
        .create_with::<Purchase>(
            Changeset::new()
                .put(Purchase::TITLE, "bolts")
                .put(Purchase::VENDOR_ID, vendor.id),
        )
        .await
        .unwrap();
    let show = client.get(&format!("/purchases/{}", p.id)).await;
    show.assert_ok();
    assert!(show.text().contains("<dd>(hidden)</dd>"), "{}", show.text());
    assert!(!show.text().contains("Acme"), "{}", show.text());
}

#[tokio::test]
async fn the_picker_has_its_own_label_and_the_pages_keep_theirs() {
    let (client, repo) = setup().await;
    let gizmo = repo
        .create_with::<Gizmo>(
            Changeset::new()
                .put(Gizmo::NAME, "Cog")
                .put(Gizmo::PRICE, 1250_i64),
        )
        .await
        .unwrap();
    let fitting = repo
        .create_with::<Fitting>(
            Changeset::new()
                .put(Fitting::TITLE, "mount")
                .put(Fitting::GIZMO_ID, gizmo.id),
        )
        .await
        .unwrap();
    client.log_in(1_i64);
    // The option has the picker text.
    let form = client.get("/fittings/new").await;
    assert!(
        form.text().contains(">Cog (price 1250)</option>"),
        "{}",
        form.text()
    );
    // The page and its link keep the page label.
    let show = client.get(&format!("/fittings/{}", fitting.id)).await;
    assert!(
        show.text()
            .contains(&format!(r#"<a href="/gizmos/{}">Cog</a>"#, gizmo.id)),
        "{}",
        show.text()
    );
    assert!(!show.text().contains("price 1250"), "{}", show.text());
}
