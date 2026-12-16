//! Every derived page of a `#[rush(sign_in_required)]` resource refuses an anonymous browser
//! the way the index does (303 to the login page, else 401, htmx keeps 401). A page whose
//! create is refused before any row exists (`may_create` false) shows no form either.

use onrush::crud::LoginPage;
use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// An order that only signed-in viewers use.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sip_orders"]
#[rush(sign_in_required)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    lines: HasMany<Line>,
}

#[onrush::actions]
impl Order {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Order> {
        Filter::always()
    }
    #[policy(update)]
    fn everyone_updates(_actor: &Actor, _row: &Order) -> Access {
        Access::allow()
    }
}

/// A child of `Order`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sip_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

#[onrush::actions]
impl Line {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Line> {
        Filter::always()
    }
    #[policy(create)]
    fn anyone_adds(_actor: &Actor, _l: &Line, _o: &Order) -> Access {
        Access::allow()
    }
    #[policy(update)]
    fn anyone_edits(_actor: &Actor, _l: &Line, _o: &Order) -> Access {
        Access::allow()
    }
}

/// No `sign_in_required`: the owner column alone makes an anonymous create impossible.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sip_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Note {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Note> {
        Filter::always()
    }
}

/// A trusted resource (no owner column, no `#[policy]`): its pages are open to everyone.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sip_vendors"]
struct Vendor {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    shelves: HasMany<Shelf>,
}

/// A trusted child of the open `Vendor` that only signed-in viewers use. It has no owner column
/// and no `#[policy]`: `sign_in_required` is its only rule.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sip_shelves"]
#[rush(sign_in_required)]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(parent)]
    #[index]
    vendor_id: Uuid,
    #[belongs_to(key = vendor_id, references = id)]
    vendor: BelongsTo<Vendor>,
}

/// Everyone reads a rate, and nobody may create one: a read policy and no create rule (and no
/// owner column) refuse every create before any row exists.
#[derive(Clone, toasty::Model, Resource)]
#[table = "sip_rates"]
struct Rate {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[onrush::actions]
impl Rate {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Rate> {
        Filter::always()
    }
}

onrush::routes! {
    resources "/orders" => derived Order {
        resources "/lines" => derived Line;
    }
    resources "/notes" => derived Note;
    resources "/vendors" => derived Vendor {
        resources "/shelves" => derived Shelf;
    }
    resources "/rates" => derived Rate;
}

async fn setup(login: bool) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Line>()
        .register::<Note>()
        .register::<Vendor>()
        .register::<Shelf>()
        .register::<Rate>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    if login {
        state = state.manage(LoginPage::at("/vendors"));
    }
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn order(repo: &Repo) -> Order {
    repo.create_with::<Order>(
        Changeset::new()
            .put(Order::TITLE, "o")
            .put(Order::OWNER_ID, 1_i64),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn an_anonymous_browser_is_sent_to_log_in_from_every_order_page() {
    let (client, repo) = setup(true).await;
    let o = order(&repo).await;
    // Fetch a page that anonymous may open, so the jar has a CSRF token.
    client.get("/vendors").await.assert_ok();
    for path in [
        "/orders".to_string(),
        "/orders/new".to_string(),
        format!("/orders/{}", o.id),
        format!("/orders/{}/edit", o.id),
    ] {
        let resp = client.get(&path).await;
        resp.assert_status(303);
        assert_eq!(resp.redirect_target(), Some("/vendors"), "{path}");
    }
    // htmx keeps the status.
    client
        .request("GET", "/orders/new", &[("hx-request", "true")], "")
        .await
        .assert_status(401);
    // The writes are refused too, and nothing is written.
    let before = repo.count::<Order>().await.unwrap();
    let created = client.post_form("/orders", &[("title", "x")]).await;
    assert!(
        matches!(created.status().as_u16(), 303 | 401),
        "{}",
        created.status()
    );
    assert_eq!(created.redirect_target().unwrap_or("/vendors"), "/vendors");
    let patched = client
        .post_form(
            &format!("/orders/{}", o.id),
            &[("_method", "PATCH"), ("title", "hijacked")],
        )
        .await;
    assert!(matches!(patched.status().as_u16(), 303 | 401));
    assert_eq!(repo.count::<Order>().await.unwrap(), before);
    assert_eq!(repo.fetch::<Order>(o.id).await.unwrap().unwrap().title, "o");
    // A signed-in viewer sees the form.
    client.log_in(1_i64);
    client.get("/orders/new").await.assert_ok();
    client
        .get(&format!("/orders/{}/edit", o.id))
        .await
        .assert_ok();
}

#[tokio::test]
async fn without_a_login_page_the_order_pages_are_401() {
    let (client, repo) = setup(false).await;
    let o = order(&repo).await;
    client.get("/orders/new").await.assert_status(401);
    client
        .get(&format!("/orders/{}/edit", o.id))
        .await
        .assert_status(401);
}

#[tokio::test]
async fn the_nested_child_pages_of_a_sign_in_order_refuse_anonymous() {
    let (client, repo) = setup(true).await;
    let o = order(&repo).await;
    client.get("/vendors").await.assert_ok();
    let line = repo
        .as_actor(Actor::user(1_i64))
        .under::<Order>(o.id)
        .await
        .unwrap()
        .create_with::<Line>(Changeset::new().put(Line::NOTE, "n"))
        .await
        .unwrap();
    for path in [
        format!("/orders/{}/lines", o.id),
        format!("/orders/{}/lines/new", o.id),
        format!("/orders/{}/lines/{}", o.id, line.id),
        format!("/orders/{}/lines/{}/edit", o.id, line.id),
    ] {
        let resp = client.get(&path).await;
        resp.assert_status(303);
        assert_eq!(resp.redirect_target(), Some("/vendors"), "{path}");
    }
    let posted = client
        .post_form(&format!("/orders/{}/lines", o.id), &[("note", "x")])
        .await;
    assert!(matches!(posted.status().as_u16(), 303 | 401));
    assert_eq!(repo.count::<Line>().await.unwrap(), 1);
    client.log_in(1_i64);
    client
        .get(&format!("/orders/{}/lines/new", o.id))
        .await
        .assert_ok();
}

#[tokio::test]
async fn a_new_page_that_no_create_can_follow_shows_no_form() {
    let (client, _) = setup(true).await;
    client.get("/vendors").await.assert_ok();
    // An owner resource: an anonymous actor cannot create, so the page goes to the login page.
    let anon = client.get("/notes/new").await;
    anon.assert_status(303);
    assert_eq!(anon.redirect_target(), Some("/vendors"));
    // A signed-in viewer gets the form.
    client.log_in(1_i64);
    client.get("/notes/new").await.assert_ok();
}

#[tokio::test]
async fn a_signed_in_viewer_who_cannot_create_gets_a_403_not_a_form() {
    let (client, _) = setup(true).await;
    client.get("/vendors").await.assert_ok();
    // Anonymous: the login page.
    let anon = client.get("/rates/new").await;
    anon.assert_status(303);
    assert_eq!(anon.redirect_target(), Some("/vendors"));
    // Signed in: the create would be a 403, so the page is a 403, with no form.
    client.log_in(1_i64);
    let page = client.get("/rates/new").await;
    page.assert_status(403);
    assert!(!page.text().contains("name=\"name\""), "{}", page.text());
    // The index shows no `New` link for the same viewer (`can.create`).
    let index = client.get("/rates").await;
    index.assert_ok();
    assert!(!index.text().contains("/rates/new"), "{}", index.text());
}

#[tokio::test]
async fn the_new_page_of_a_trusted_sign_in_child_refuses_anonymous() {
    let (client, repo) = setup(true).await;
    let vendor = repo
        .create_with::<Vendor>(Changeset::new().put(Vendor::NAME, "v"))
        .await
        .unwrap();
    client.get("/vendors").await.assert_ok();
    for path in [
        format!("/vendors/{}/shelves", vendor.id),
        format!("/vendors/{}/shelves/new", vendor.id),
    ] {
        let resp = client.get(&path).await;
        resp.assert_status(303);
        assert_eq!(resp.redirect_target(), Some("/vendors"), "{path}");
    }
    let posted = client
        .post_form(
            &format!("/vendors/{}/shelves", vendor.id),
            &[("label", "x")],
        )
        .await;
    assert!(matches!(posted.status().as_u16(), 303 | 401));
    assert_eq!(repo.count::<Shelf>().await.unwrap(), 0);
    client.log_in(1_i64);
    client
        .get(&format!("/vendors/{}/shelves/new", vendor.id))
        .await
        .assert_ok();
}
