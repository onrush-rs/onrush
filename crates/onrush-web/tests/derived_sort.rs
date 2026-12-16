//! `?sort=field` and `?sort=-field` on the derived HTML index (R8-6). The parser and the
//! allow-list are the ones of the JSON list: an unknown column is a 400, and a column that
//! `read_if` hides from the viewer is the same 400. Own binary: the template engine is
//! process-global.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsort_staff"]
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
#[table = "dsort_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(required)]
    stock: i64,
    #[rush(read_if = managers)]
    cost: i64,
    #[rush(private)]
    margin: Option<i64>,
}

#[onrush::actions]
impl Product {
    /// Always refused: its re-render is the index page.
    #[action]
    fn restock() -> Result<Changeset<Self>> {
        Err(Error::invalid("closed"))
    }
}

/// A parent and a `#[rush(parent)]` child: the nested index sorts too.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dsort_shelves"]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    books: HasMany<Book>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsort_books"]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(parent)]
    #[index]
    shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: BelongsTo<Shelf>,
    #[rush(required)]
    title: String,
}

onrush::routes! {
    resources "/products" => derived Product { actions collection restock; };
    resources "/shelves" => derived Shelf {
        resources "/books" => derived Book;
    };
}

async fn setup() -> TestClient {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .register::<Shelf>()
        .register::<Book>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // 30 rows: more than one page (25). `stock` rises with the number; `cost` falls.
    for n in 1..=30i64 {
        repo.create_with(
            Changeset::<Product>::new()
                .put(Product::NAME, format!("item-{n:02}"))
                .put(Product::STOCK, n)
                .put(Product::COST, 100 - n),
        )
        .await
        .unwrap();
    }
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    TestClient::new(router, state)
}

fn at(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` is not on the page"))
}

#[tokio::test]
async fn sort_descending_orders_the_whole_list_not_one_page() {
    let client = setup().await;
    let text = client.get("/products?sort=-stock").await.assert_ok().text();
    // The highest stock leads, so `item-30` is first and `item-01` is not on page one.
    assert!(at(&text, "item-30") < at(&text, "item-29"), "{text}");
    assert!(at(&text, "item-29") < at(&text, "item-28"), "{text}");
    assert!(
        !text.contains("item-01"),
        "page one holds the 25 highest: {text}"
    );
    // The pager keeps the order.
    assert!(
        text.contains("products?page=2&amp;sort=-stock"),
        "the next link keeps the sort: {text}"
    );
}

#[tokio::test]
async fn sort_ascending_and_the_second_page() {
    let client = setup().await;
    let text = client.get("/products?sort=stock").await.assert_ok().text();
    assert!(at(&text, "item-01") < at(&text, "item-02"), "{text}");
    assert!(!text.contains("item-30"), "{text}");
    let text = client
        .get("/products?sort=stock&page=2")
        .await
        .assert_ok()
        .text();
    assert!(
        text.contains("item-30") && !text.contains("item-01"),
        "{text}"
    );
}

#[tokio::test]
async fn the_csv_link_keeps_the_sort() {
    let client = setup().await;
    let text = client.get("/products?sort=-stock").await.assert_ok().text();
    assert!(
        text.contains("format=csv&amp;sort=-stock") || text.contains("format=csv&sort=-stock"),
        "{text}"
    );
}

#[tokio::test]
async fn an_unknown_column_is_a_400_and_a_blank_sort_is_no_sort() {
    let client = setup().await;
    client.get("/products?sort=nope").await.assert_status(400);
    client.get("/products?sort=").await.assert_ok();
}

#[tokio::test]
async fn a_column_that_read_if_hides_cannot_be_sorted_on() {
    let client = setup().await;
    // Anonymous: `cost` is unknown (no probing through the order).
    client.get("/products?sort=cost").await.assert_status(400);
    // A manager sorts by it.
    let manager = client.new_browser();
    manager
        .log_in_new(
            Changeset::<Staff>::new()
                .put(Staff::NAME, "m")
                .put(Staff::ROLE, "manager"),
        )
        .await;
    let text = manager.get("/products?sort=cost").await.assert_ok().text();
    // `cost` is 100 - stock, so ascending cost leads with the highest stock.
    assert!(at(&text, "item-30") < at(&text, "item-29"), "{text}");
}

#[tokio::test]
async fn a_private_column_is_the_same_400_and_is_not_listed() {
    let client = setup().await;
    let private = client.get("/products?sort=margin").await;
    private.assert_status(400);
    let unknown = client.get("/products?sort=nope").await;
    unknown.assert_status(400);
    // The same text but the name: no probing oracle for a `private` or a `read_if` column.
    let hidden = client.get("/products?sort=cost").await;
    let message = |text: String| {
        text.lines()
            .find(|l| l.contains("not a sortable"))
            .unwrap_or_else(|| panic!("no message: {text}"))
            .to_string()
    };
    let (private, unknown, hidden) = (
        message(private.text()),
        message(unknown.text()),
        message(hidden.text()),
    );
    assert_eq!(private.replace("margin", "nope"), unknown);
    assert_eq!(hidden.replace("cost", "nope"), unknown);
    assert!(
        !unknown.contains("margin") && !unknown.contains("cost"),
        "{unknown}"
    );
}

#[tokio::test]
async fn a_bad_sort_is_an_html_page_that_escapes_the_name() {
    let client = setup().await;
    let reply = client
        .get("/products?sort=%3Cscript%3Ex%3C%2Fscript%3E")
        .await;
    reply.assert_status(400);
    let content_type = reply.header("content-type").unwrap_or_default();
    assert!(content_type.starts_with("text/html"), "{content_type}");
    let text = reply.text();
    assert!(!text.contains("<script>x"), "{text}");
}

#[tokio::test]
async fn the_re_render_of_a_refused_collection_action_ignores_a_sort_field() {
    let client = setup().await;
    // The form body of the action is not the query of the page: a `sort` field in it does not
    // order the page, and cannot turn the 422 of the refusal into a 400.
    client.get("/products").await.assert_ok(); // the CSRF token
    client
        .post_form("/products/restock", &[("sort", "nope")])
        .await
        .assert_status(422)
        .assert_text_contains("closed");
}

#[tokio::test]
async fn the_nested_index_sorts_its_own_rows() {
    let client = setup().await;
    let repo = client.state().repo().clone();
    let shelf = repo
        .create_with(Changeset::<Shelf>::new().put(Shelf::NAME, "s"))
        .await
        .unwrap();
    for title in ["book-b", "book-a", "book-c"] {
        repo.create_with(
            Changeset::<Book>::new()
                .put(Book::SHELF_ID, shelf.id)
                .put(Book::TITLE, title),
        )
        .await
        .unwrap();
    }
    let base = format!("/shelves/{}/books", shelf.id);
    let up = client
        .get(&format!("{base}?sort=title"))
        .await
        .assert_ok()
        .text();
    assert!(
        at(&up, "book-a") < at(&up, "book-b") && at(&up, "book-b") < at(&up, "book-c"),
        "{up}"
    );
    let down = client
        .get(&format!("{base}?sort=-title"))
        .await
        .assert_ok()
        .text();
    assert!(
        at(&down, "book-c") < at(&down, "book-b") && at(&down, "book-b") < at(&down, "book-a"),
        "{down}"
    );
    // An unknown column is a 400 there too.
    client
        .get(&format!("{base}?sort=nope"))
        .await
        .assert_status(400);
}
