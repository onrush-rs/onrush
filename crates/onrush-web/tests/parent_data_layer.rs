//! `#[rush(parent)]` at the data layer, from the web edge: a hand-written controller reaches a
//! parent-scoped child only through its parent. `conn.record`, `conn.as_actor()` and a trusted
//! `conn.record` of a plain child are refused loudly (a `500` naming the way in), and
//! `conn.under` / `conn.child_record` give the parent check in the data layer.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "pdl_shelves"]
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
#[table = "pdl_books"]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 30)]
    title: String,
    #[rush(parent)]
    #[index]
    shelf_id: Uuid,
    #[rush(actor)]
    reader_id: i64,
    #[rush(attachment)]
    cover: Option<String>,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: BelongsTo<Shelf>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "pdl_bins"]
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
#[table = "pdl_items"]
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

onrush::routes! {
    get "/" => blank;
    get "/raw/record/{id}" => raw_record;
    get "/raw/actor/{id}" => raw_actor;
    get "/raw/plain/{id}" => raw_plain;
    get "/shelves/{shelf_id}/under/{id}" => via_under;
    get "/shelves/{shelf_id}/child/{id}" => via_child_record;
    get "/shelves/{shelf_id}/list" => via_child_query;
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

/// A flat read of a parent-scoped, actor-aware child by `conn.record`.
async fn raw_record(conn: Conn) -> Result<Response> {
    let book: Book = conn.record().await?;
    Ok(Html(book.title).into_response())
}

/// The same through `conn.as_actor()`.
async fn raw_actor(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<Book>()?;
    let book = conn.as_actor().await.fetch_or_404::<Book>(id).await?;
    Ok(Html(book.title).into_response())
}

/// A plain (not actor-aware) child by `conn.record`: a trusted read, but still not without its parent.
async fn raw_plain(conn: Conn) -> Result<Response> {
    let item: Item = conn.record().await?;
    Ok(Html(item.name).into_response())
}

async fn via_under(conn: Conn) -> Result<Response> {
    let books = conn.under::<Shelf>().await?;
    let book = books.fetch_or_404::<Book>(conn.id_for::<Book>()?).await?;
    Ok(Html(book.title).into_response())
}

async fn via_child_record(conn: Conn) -> Result<Response> {
    let shelf: Shelf = conn.parent().await?;
    let book: Book = conn.child_record(Book::SHELF_ID, &shelf).await?;
    Ok(Html(book.title).into_response())
}

async fn via_child_query(conn: Conn) -> Result<Response> {
    let shelf: Shelf = conn.parent().await?;
    let books = conn
        .child_query(Book::SHELF_ID, &shelf)
        .await?
        .all()
        .await?;
    Ok(Html(format!("{} books", books.len())).into_response())
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Shelf>()
        .register::<Book>()
        .register::<Bin>()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn shelf(repo: &Repo, owner: i64) -> Shelf {
    repo.create_with::<Shelf>(
        Changeset::new()
            .put(Shelf::NAME, "s")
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

#[tokio::test]
async fn a_hand_written_controller_cannot_read_a_child_without_its_parent() {
    let (client, repo) = setup().await;
    client.log_in(1i64);
    // Alice reads a book of hers that sits on bob's shelf (hidden from her): the owner rule
    // alone would show it. Without the parent the read is a loud 500, never the book.
    let bobs = shelf(&repo, 2).await;
    let leak = book(&repo, &bobs, "leaked", 1).await;
    for path in [
        format!("/raw/record/{}", leak.id),
        format!("/raw/actor/{}", leak.id),
    ] {
        let resp = client.get(&path).await;
        resp.assert_status(500);
        assert!(!resp.text().contains("leaked"), "{path}");
    }
    // A plain child too (trusted by `conn.record` until now).
    let bin = repo
        .create_with::<Bin>(Changeset::new().put(Bin::LABEL, "b"))
        .await
        .unwrap();
    let item = repo
        .create_with::<Item>(
            Changeset::new()
                .put(Item::NAME, "hammer")
                .put(Item::BIN_ID, bin.id),
        )
        .await
        .unwrap();
    let resp = client.get(&format!("/raw/plain/{}", item.id)).await;
    resp.assert_status(500);
    assert!(!resp.text().contains("hammer"));
}

#[tokio::test]
async fn under_and_child_record_carry_the_parent_check() {
    let (client, repo) = setup().await;
    client.log_in(1i64);
    let mine = shelf(&repo, 1).await;
    let other = shelf(&repo, 1).await;
    let bobs = shelf(&repo, 2).await;
    let on_mine = book(&repo, &mine, "on-mine", 1).await;
    let on_other = book(&repo, &other, "on-other", 1).await;
    let leak = book(&repo, &bobs, "leaked", 1).await;
    for style in ["under", "child"] {
        let ok = client
            .get(&format!("/shelves/{}/{style}/{}", mine.id, on_mine.id))
            .await;
        ok.assert_ok().assert_text_contains("on-mine");
        // Another (visible) parent's book, and a book on a hidden parent: 404.
        client
            .get(&format!("/shelves/{}/{style}/{}", mine.id, on_other.id))
            .await
            .assert_status(404);
        client
            .get(&format!("/shelves/{}/{style}/{}", bobs.id, leak.id))
            .await
            .assert_status(404);
    }
    client
        .get(&format!("/shelves/{}/list", mine.id))
        .await
        .assert_ok()
        .assert_text_contains("1 books");
    client
        .get(&format!("/shelves/{}/list", bobs.id))
        .await
        .assert_status(404);
}

/// The attachment helpers take an actor and a record id alone, so they cannot check the parent:
/// refused for a parent-scoped resource (the owner rule alone would let alice touch her book on
/// bob's hidden shelf), and open to `System` (after the caller checked the parent).
#[tokio::test]
async fn attachment_helpers_refuse_a_parent_scoped_record_for_an_actor() {
    use onrush_web::attachments;
    use onrush_web::storage::MemoryStorage;
    let (_client, repo) = setup().await;
    let bobs = shelf(&repo, 2).await;
    let leak = book(&repo, &bobs, "leaked", 1).await;
    let storage = MemoryStorage::new();
    let file = || {
        UploadedFile::from_bytes(
            "cover",
            "c.png",
            Some("image/png".into()),
            onrush_web::axum::body::Bytes::from_static(b"png"),
        )
    };
    let alice = Actor::user(1i64);
    let e = attachments::store_as_actor::<Book>(&repo, &storage, alice, leak.id, "cover", &file())
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    assert!(e.to_string().contains("under::<Shelf>"), "{e}");
    let e = attachments::purge_as_actor::<Book>(&repo, &storage, alice, leak.id)
        .await
        .unwrap_err();
    assert_eq!(e.status_code(), 500, "{e}");
    assert!(
        repo.fetch::<Book>(leak.id)
            .await
            .unwrap()
            .unwrap()
            .cover
            .is_none()
    );
    attachments::store_as_actor::<Book>(&repo, &storage, Actor::System, leak.id, "cover", &file())
        .await
        .unwrap();
    assert_eq!(
        attachments::purge_as_actor::<Book>(&repo, &storage, Actor::System, leak.id)
            .await
            .unwrap(),
        1
    );
}
