//! B5: derived HTML for a parent-scoped resource, nested under its parent.
//!
//! `routes!` mounts `Book` (actor-aware, `#[rush(parent)] shelf_id`) under `Shelf` (actor-aware),
//! `Item` (plain) under `Bin` (plain), and `Tool` under a *controller* parent (`Drawer`). The
//! tests drive them through `browser_pipeline` with `TestClient`, and pin the parent protections:
//! a hidden or missing parent is a `404` on every child route before the child is touched, a
//! child of another parent is a `404`, the parent key is never read from input, and a flat
//! mount is refused.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_shelves"]
#[rush(workspace)]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    books: HasMany<Book>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_books"]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 30)]
    title: String,
    #[rush(readonly)]
    shelved: bool,
    #[rush(parent)]
    #[index]
    shelf_id: Uuid,
    #[rush(actor)]
    reader_id: i64,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: BelongsTo<Shelf>,
}

#[onrush::actions]
impl Book {
    /// Put the book on the shelf.
    #[action]
    fn shelve(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Book::SHELVED, true))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_bins"]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[has_many]
    items: HasMany<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_items"]
#[rush(title = "Spare part")]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(parent)]
    #[index]
    bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    bin: BelongsTo<Bin>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_drawers"]
struct Drawer {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[has_many]
    tools: HasMany<Tool>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_tools"]
struct Tool {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(parent)]
    #[index]
    drawer_id: Uuid,
    #[belongs_to(key = drawer_id, references = id)]
    drawer: BelongsTo<Drawer>,
}

/// A parent whose visibility is a `#[policy(read)]` filter: its owner's, or anyone's once public.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_boards"]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    public: bool,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    pins: HasMany<Pin>,
}

#[onrush::actions]
impl Board {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Board> {
        Filter::owned_by(actor).or(Board::PUBLIC.eq(true))
    }
}

/// A plain (not actor-aware) child: the parent's read policy is its only protection.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_pins"]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(readonly)]
    starred: bool,
    #[rush(parent)]
    #[index]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    board: BelongsTo<Board>,
}

#[onrush::actions]
impl Pin {
    /// Star the pin.
    #[action]
    fn star(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Pin::STARRED, true))
    }
}

/// A chain `Rack (owned) -> Tray (plain, parent-scoped) -> Cup (plain)`: a tray is only as
/// visible as its rack, so a cup under a tray on someone else's rack is hidden too.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_racks"]
struct Rack {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    trays: HasMany<Tray>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_trays"]
struct Tray {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(parent)]
    #[index]
    rack_id: Uuid,
    #[belongs_to(key = rack_id, references = id)]
    rack: BelongsTo<Rack>,
    #[has_many]
    cups: HasMany<Cup>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dn_cups"]
struct Cup {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(parent)]
    #[index]
    tray_id: Uuid,
    #[belongs_to(key = tray_id, references = id)]
    tray: BelongsTo<Tray>,
}

struct TraysController;

impl Controller for TraysController {
    fn base_path() -> &'static str {
        "/trays"
    }
}

/// A hand-written nested child: `conn.parent::<Tray>()` must follow the tray up to its rack.
struct LidsController;

impl Controller for LidsController {
    fn base_path() -> &'static str {
        "/lids"
    }
    async fn index(conn: Conn) -> Result<Response> {
        let tray: Tray = conn.parent().await?;
        Ok(Html(format!("lids of {}", tray.name)).into_response())
    }
}

struct DrawersController;

impl Controller for DrawersController {
    fn base_path() -> &'static str {
        "/drawers"
    }
    async fn index(_conn: Conn) -> Result<Response> {
        Ok(Html("drawers".to_string()).into_response())
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/shelves" => derived Shelf {
        resources "/books" => derived Book { actions shelve; };
    }
    resources "/bins" => derived Bin {
        resources "/items" => derived Item;
    }
    resources "/boards" => derived Board {
        resources "/pins" => derived Pin { actions star; };
    }
    resources "/trays" => TraysController {
        resources "/cups" => derived Cup;
        resources "/lids" => LidsController;
    }
    resources "/drawers" => DrawersController {
        resources "/tools" => derived Tool;
    }
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Shelf>()
        .register::<Book>()
        .register::<Bin>()
        .register::<Item>()
        .register::<Drawer>()
        .register::<Tool>()
        .register::<Board>()
        .register::<Pin>()
        .register::<Rack>()
        .register::<Tray>()
        .register::<Cup>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn shelf(repo: &Repo, name: &str, owner: i64) -> Shelf {
    repo.create_with::<Shelf>(
        Changeset::new()
            .put(Shelf::NAME, name)
            .put(Shelf::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn book(repo: &Repo, shelf: &Shelf, title: &str, reader: i64) -> Book {
    repo.create_with::<Book>(
        Changeset::new()
            .put(Book::TITLE, title)
            .put(Book::SHELF_ID, shelf.id)
            .put(Book::READER_ID, reader),
    )
    .await
    .unwrap()
}

fn id_from(path: &str) -> Uuid {
    path.rsplit('/').next().unwrap().parse().unwrap()
}

type Call = (&'static str, String, Vec<(&'static str, &'static str)>);

/// Every child route of `Book`, as (verb, path, form fields), for a given shelf/book pair.
fn book_routes(shelf: Uuid, book: Uuid) -> Vec<Call> {
    let base = format!("/shelves/{shelf}/books");
    vec![
        ("get", base.clone(), vec![]),
        ("get", format!("{base}/new"), vec![]),
        ("post", base.clone(), vec![("title", "Sneaky")]),
        ("get", format!("{base}/{book}"), vec![]),
        ("get", format!("{base}/{book}/edit"), vec![]),
        ("patch", format!("{base}/{book}"), vec![("title", "Sneaky")]),
        ("delete", format!("{base}/{book}"), vec![]),
        ("post", format!("{base}/{book}/shelve"), vec![]),
    ]
}

async fn send(
    client: &TestClient,
    verb: &str,
    path: &str,
    fields: &[(&str, &str)],
) -> onrush_test::TestResponse {
    match verb {
        "get" => client.get(path).await,
        "post" => client.post_form(path, fields).await,
        v => client.submit(v, path, fields).await,
    }
}

#[tokio::test]
async fn a_nested_resource_round_trips_under_its_parent_with_nested_links() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client.log_in(1i64);
    let s = shelf(&repo, "mine", 1).await;
    let base = format!("/shelves/{}/books", s.id);

    client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains("No books yet")
        .assert_text_contains(&format!(r#"<a href="{base}/new">New book</a>"#));
    let new = client.get(&format!("{base}/new")).await;
    new.assert_ok()
        .assert_text_contains(&format!(r#"action="{base}""#));
    // The parent key is never an input.
    assert!(!new.text().contains(r#"name="shelf_id""#));

    let created = client.post_form(&base, &[("title", "Dune")]).await;
    created.assert_status(303);
    let show_path = created.redirect_target().unwrap().to_string();
    assert!(show_path.starts_with(&format!("{base}/")), "{show_path}");
    let id = id_from(&show_path);
    let stored = repo.fetch::<Book>(id).await.unwrap().unwrap();
    assert_eq!(stored.shelf_id, s.id, "stamped from the path");
    assert_eq!(stored.reader_id, 1, "the actor owns the child as well");

    client
        .get(&show_path)
        .await
        .assert_ok()
        .assert_text_contains("Book created.")
        .assert_text_contains(&format!(r#"href="{base}/{id}/edit""#))
        .assert_text_contains(&format!(r#"action="{base}/{id}/shelve""#));
    client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains(&format!(r#"<a href="{base}/{id}">Dune</a>"#));
    client
        .get(&format!("{base}/{id}/edit"))
        .await
        .assert_ok()
        .assert_text_contains(&format!(r#"action="{base}/{id}""#));

    client
        .submit("patch", &show_path, &[("title", "Dune II")])
        .await
        .assert_redirect(&show_path);
    client
        .post_form(&format!("{base}/{id}/shelve"), &[])
        .await
        .assert_redirect(&show_path);
    let after = repo.fetch::<Book>(id).await.unwrap().unwrap();
    assert_eq!((after.title.as_str(), after.shelved), ("Dune II", true));

    // An invalid create re-renders the nested form with a 422.
    client
        .post_form(&base, &[("title", "")])
        .await
        .assert_status(422)
        .assert_text_contains(&format!(r#"action="{base}""#));

    client
        .submit("delete", &show_path, &[])
        .await
        .assert_redirect(&base);
    assert!(repo.fetch::<Book>(id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_hidden_or_missing_parent_is_a_404_on_every_child_route() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client.log_in(1i64);
    let theirs = shelf(&repo, "bob's", 2).await;
    let their_book = book(&repo, &theirs, "private", 2).await;

    // Someone else's shelf: nothing under it exists for me, not even its own book.
    for (verb, path, fields) in book_routes(theirs.id, their_book.id) {
        send(&client, verb, &path, &fields).await.assert_status(404);
    }
    // A missing parent and a malformed one answer the same.
    for ghost in [Uuid::now_v7().to_string(), "nope".to_string()] {
        for (verb, path, fields) in book_routes_str(&ghost, their_book.id) {
            send(&client, verb, &path, &fields).await.assert_status(404);
        }
    }
    // Nothing was written under the hidden parent.
    assert_eq!(
        repo.query::<Book>().all().await.unwrap().len(),
        1,
        "no child was created, changed or destroyed"
    );
    assert_eq!(
        repo.fetch::<Book>(their_book.id)
            .await
            .unwrap()
            .unwrap()
            .title,
        "private"
    );
}

fn book_routes_str(shelf: &str, book: Uuid) -> Vec<Call> {
    book_routes(Uuid::nil(), book)
        .into_iter()
        .map(|(v, p, f)| (v, p.replace(&Uuid::nil().to_string(), shelf), f))
        .collect()
}

#[tokio::test]
async fn another_parents_child_is_a_404_even_when_both_parents_are_visible() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client.log_in(1i64);
    let a = shelf(&repo, "a", 1).await;
    let b = shelf(&repo, "b", 1).await;
    let in_b = book(&repo, &b, "belongs to b", 1).await;

    // Through shelf A, B's book is invisible and untouchable on every member route.
    for (verb, path, fields) in book_routes(a.id, in_b.id)
        .into_iter()
        .filter(|(_, p, _)| p.contains(&in_b.id.to_string()))
    {
        send(&client, verb, &path, &fields).await.assert_status(404);
    }
    let still = repo.fetch::<Book>(in_b.id).await.unwrap().unwrap();
    assert_eq!(
        (still.title.as_str(), still.shelf_id, still.shelved),
        ("belongs to b", b.id, false)
    );
    // The index of A does not list it; B's does.
    client
        .get(&format!("/shelves/{}/books", a.id))
        .await
        .assert_ok()
        .assert_text_contains("No books yet");
    client
        .get(&format!("/shelves/{}/books", b.id))
        .await
        .assert_ok()
        .assert_text_contains("belongs to b");
}

#[tokio::test]
async fn a_submitted_parent_key_is_ignored_on_create_and_update() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client.log_in(1i64);
    let a = shelf(&repo, "a", 1).await;
    let b = shelf(&repo, "b", 1).await;
    let base = format!("/shelves/{}/books", a.id);
    let forged = b.id.to_string();

    let created = client
        .post_form(&base, &[("title", "forged"), ("shelf_id", &forged)])
        .await;
    created.assert_status(303);
    let id = id_from(created.redirect_target().unwrap());
    assert_eq!(
        repo.fetch::<Book>(id).await.unwrap().unwrap().shelf_id,
        a.id
    );

    client
        .submit(
            "patch",
            &format!("{base}/{id}"),
            &[("title", "still a"), ("shelf_id", &forged)],
        )
        .await
        .assert_status(303);
    let moved = repo.fetch::<Book>(id).await.unwrap().unwrap();
    assert_eq!(moved.shelf_id, a.id, "an update cannot move a child");
    assert_eq!(moved.title, "still a");
}

#[tokio::test]
async fn a_plain_child_and_a_controller_parent_nest_too() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    let bin = repo
        .create_with::<Bin>(Changeset::new().put(Bin::LABEL, "bin"))
        .await
        .unwrap();
    let other = repo
        .create_with::<Bin>(Changeset::new().put(Bin::LABEL, "other"))
        .await
        .unwrap();
    let base = format!("/bins/{}/items", bin.id);
    let made = client.post_form(&base, &[("name", "hammer")]).await;
    made.assert_status(303);
    let id = id_from(made.redirect_target().unwrap());
    assert_eq!(
        repo.fetch::<Item>(id).await.unwrap().unwrap().bin_id,
        bin.id
    );
    // ADR 0036: the index of a nested resource that has a `title` is headed by the plural of the
    // title, not by the mount (`Items`).
    client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains("hammer")
        .assert_text_contains("<h1>Spare parts</h1>");
    client
        .get(&format!("/bins/{}/items/{id}", other.id))
        .await
        .assert_status(404);

    // Under a hand-written controller parent (placeholder from the path: `drawer_id`).
    let drawer = repo
        .create_with::<Drawer>(Changeset::new().put(Drawer::LABEL, "d"))
        .await
        .unwrap();
    let made = client
        .post_form(&format!("/drawers/{}/tools", drawer.id), &[("name", "saw")])
        .await;
    made.assert_status(303);
    let tool = id_from(made.redirect_target().unwrap());
    assert_eq!(
        repo.fetch::<Tool>(tool).await.unwrap().unwrap().drawer_id,
        drawer.id
    );
    client
        .get(&format!("/drawers/{}/tools", Uuid::now_v7()))
        .await
        .assert_status(404);
}

#[test]
fn a_flat_mount_of_a_parent_scoped_resource_is_refused_at_boot() {
    let result = std::panic::catch_unwind(|| {
        let _ = onrush_web::router::AppRouter::new()
            .derived_resources::<Book, DefaultPages>("/books", &[]);
    });
    let msg = result
        .unwrap_err()
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        msg.contains("#[rush(parent)]") && msg.contains("shelf_id"),
        "{msg}"
    );
    // The page functions themselves refuse a flat call too (a hand-written `ResourcePages`).
}

/// Every child route of `Pin` under `board`, for `pin`.
fn pin_routes(board: Uuid, pin: Uuid) -> Vec<Call> {
    let base = format!("/boards/{board}/pins");
    vec![
        ("get", base.clone(), vec![]),
        ("get", format!("{base}/new"), vec![]),
        ("post", base.clone(), vec![("note", "sneaky")]),
        ("get", format!("{base}/{pin}"), vec![]),
        ("get", format!("{base}/{pin}/edit"), vec![]),
        ("patch", format!("{base}/{pin}"), vec![("note", "sneaky")]),
        ("delete", format!("{base}/{pin}"), vec![]),
        ("post", format!("{base}/{pin}/star"), vec![]),
    ]
}

// The child's own scope must not be what hides it: here the child is *mine* (reader 1) but its
// shelf is not (owner 2), so only the parent read can turn every route into a 404.
#[tokio::test]
async fn my_own_child_under_a_parent_i_cannot_read_is_a_404_on_every_route() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client.log_in(1i64);
    let theirs = shelf(&repo, "bob's", 2).await;
    let mine = book(&repo, &theirs, "mine", 1).await;
    for (verb, path, fields) in book_routes(theirs.id, mine.id) {
        send(&client, verb, &path, &fields).await.assert_status(404);
    }
    let still = repo.fetch::<Book>(mine.id).await.unwrap().unwrap();
    assert_eq!((still.title.as_str(), still.shelved), ("mine", false));
    assert_eq!(repo.count::<Book>().await.unwrap(), 1);
}

// A parent's `#[policy(read)]` (not just an owner column) decides, for a plain child that has
// no scope of its own: a private board's pins are a 404 to everyone else, anonymous included;
// a public board's are reachable.
#[tokio::test]
async fn a_parent_read_policy_guards_a_plain_child_on_every_route() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    let board = |name: &'static str, public: bool| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Board>(
                Changeset::new()
                    .put(Board::NAME, name)
                    .put(Board::PUBLIC, public)
                    .put(Board::OWNER_ID, 2i64),
            )
            .await
            .unwrap()
        }
    };
    let private = board("private", false).await;
    let public = board("public", true).await;
    let pin = |b: Uuid, note: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Pin>(Changeset::new().put(Pin::NOTE, note).put(Pin::BOARD_ID, b))
                .await
                .unwrap()
        }
    };
    let hidden = pin(private.id, "hidden").await;
    let open = pin(public.id, "open").await;

    for who in [None, Some(1i64)] {
        if let Some(id) = who {
            client.log_in(id);
        }
        for (verb, path, fields) in pin_routes(private.id, hidden.id) {
            send(&client, verb, &path, &fields).await.assert_status(404);
        }
    }
    let still = repo.fetch::<Pin>(hidden.id).await.unwrap().unwrap();
    assert_eq!((still.note.as_str(), still.starred), ("hidden", false));
    assert_eq!(repo.count::<Pin>().await.unwrap(), 2);

    // The public board is readable, and its pins with it; the private board's pin is still
    // another parent's child through it.
    client
        .get(&format!("/boards/{}/pins/{}", public.id, open.id))
        .await
        .assert_ok()
        .assert_text_contains("open");
    client
        .get(&format!("/boards/{}/pins/{}", public.id, hidden.id))
        .await
        .assert_status(404);
    // Its owner sees the private one.
    client.log_in(2i64);
    client
        .get(&format!("/boards/{}/pins/{}", private.id, hidden.id))
        .await
        .assert_ok()
        .assert_text_contains("hidden");
}

// A parent that is itself parent-scoped is read under its own parent's scope too: a tray on
// someone else's rack hides its cups on every derived route and from `conn.parent()`.
#[tokio::test]
async fn a_parent_scoped_parent_is_only_as_visible_as_its_own_parent() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client.log_in(1i64);
    let rack = |owner: i64| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Rack>(
                Changeset::new()
                    .put(Rack::NAME, "r")
                    .put(Rack::OWNER_ID, owner),
            )
            .await
            .unwrap()
        }
    };
    let tray = |r: Uuid, name: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Tray>(Changeset::new().put(Tray::NAME, name).put(Tray::RACK_ID, r))
                .await
                .unwrap()
        }
    };
    let mine = tray(rack(1).await.id, "mine").await;
    let theirs = tray(rack(2).await.id, "theirs").await;
    let cup = repo
        .create_with::<Cup>(
            Changeset::new()
                .put(Cup::NAME, "hidden")
                .put(Cup::TRAY_ID, theirs.id),
        )
        .await
        .unwrap();

    let base = format!("/trays/{}/cups", theirs.id);
    let member = format!("{base}/{}", cup.id);
    for (verb, path, fields) in [
        ("get", base.clone(), vec![]),
        ("get", format!("{base}/new"), vec![]),
        ("post", base.clone(), vec![("name", "sneaky")]),
        ("get", member.clone(), vec![]),
        ("get", format!("{member}/edit"), vec![]),
        ("patch", member.clone(), vec![("name", "sneaky")]),
        ("delete", member.clone(), vec![]),
    ] {
        send(&client, verb, &path, &fields).await.assert_status(404);
    }
    assert_eq!(repo.count::<Cup>().await.unwrap(), 1);
    client
        .get(&format!("/trays/{}/lids", theirs.id))
        .await
        .assert_status(404);

    // My own tray (on my rack) works through both.
    client
        .get(&format!("/trays/{}/cups", mine.id))
        .await
        .assert_ok();
    client
        .get(&format!("/trays/{}/lids", mine.id))
        .await
        .assert_ok()
        .assert_text_contains("lids of mine");
}
