//! The show page of a derived resource: an inline table for each derived nested child, and the
//! History of an `#[rush(audited)]` resource. Own binary: the template engine is
//! process-global.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// The users: named by their `#[rush(label)]` in a History.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dsh_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(readonly)]
    role: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsh_orders"]
#[rush(audited)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    number: String,
    amount: i64,
    // Hidden on the show page: its trail stays off the page too.
    #[rush(hide(show))]
    internal: String,
    // Secret: the trail says that it changed, never what it was.
    #[rush(private)]
    token: Option<String>,
    #[has_many]
    lines: HasMany<Line>,
    #[has_many]
    notes: HasMany<Note>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsh_lines"]
struct Line {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    sku: String,
    // Not in the table of the parent page, as on its own index.
    #[rush(hide(index))]
    memo: String,
    // Only a manager reads it.
    #[rush(read_if = manager_only)]
    cost: i64,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

fn manager_only(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsh_notes"]
#[rush(title = "Order note")]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    text: String,
    #[rush(parent)]
    #[index]
    order_id: Uuid,
    #[belongs_to(key = order_id, references = id)]
    order: BelongsTo<Order>,
}

struct NotePages;
impl ResourcePages<Note> for NotePages {
    const INLINE_ROWS: usize = 0;
}

struct LinePages;
impl ResourcePages<Line> for LinePages {
    const INLINE_ROWS: usize = 3;
}

/// Actor-aware: the owner edits, everybody reads.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dsh_memos"]
#[rush(audited)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    text: String,
    #[rush(actor)]
    owner_id: Uuid,
}

#[onrush::actions]
impl Memo {
    #[policy(read)]
    fn everybody(_actor: &Actor) -> Filter<Memo> {
        Filter::always()
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsh_quiet"]
#[rush(audited)]
struct Quiet {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    text: String,
}

struct QuietPages;
impl ResourcePages<Quiet> for QuietPages {
    const HISTORY_ROWS: usize = 0;
}

onrush::routes! {
    resources "/staff" => derived Staff;
    resources "/orders" => derived Order {
        resources "/lines" => derived Line with LinePages;
        resources "/notes" => derived Note with NotePages;
    }
    resources "/memos" => derived Memo;
    resources "/quiet" => derived Quiet with QuietPages;
}

/// The `<main>` of a page: the layout carries scripts that mention words like "user".
fn main_of(page: &onrush_test::TestResponse) -> String {
    let text = page.text();
    let from = text.find("<main").unwrap_or(0);
    let to = text.find("</main>").unwrap_or(text.len());
    text[from..to].replace("&#x2f;", "/")
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Order>()
        .register::<Line>()
        .register::<Note>()
        .register::<Memo>()
        .register::<Quiet>()
        .audit_trail()
        // Also names the user model of the History.
        .claims_from::<Staff>(|s| Claims::roles(s.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn order(repo: &Repo, number: &str) -> Order {
    repo.create_with(
        Changeset::<Order>::new()
            .put(Order::NUMBER, number)
            .put(Order::AMOUNT, 10)
            .put(Order::INTERNAL, "x"),
    )
    .await
    .unwrap()
}

async fn line(repo: &Repo, order: &Order, sku: &str) -> Line {
    repo.create_with(
        Changeset::<Line>::new()
            .put(Line::SKU, sku)
            .put(Line::MEMO, "m")
            .put(Line::COST, 5)
            .put(Line::ORDER_ID, order.id),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_parent_page_prints_the_table_of_its_children() {
    let (client, repo) = setup().await;
    client.get("/").await.assert_status(404);
    let a = order(&repo, "A-1").await;
    let b = order(&repo, "B-2").await;
    let first = line(&repo, &a, "SKU-ONE").await;
    line(&repo, &b, "OTHER-PARENT").await;
    client.log_in(1i64);

    let page = client.get(&format!("/orders/{}", a.id)).await;
    page.assert_ok();
    let text = main_of(&page);
    assert!(text.contains("SKU-ONE"), "{text}");
    // The row links to the nested show page, and a create link follows.
    for needle in [
        format!(r#"href="/orders/{}/lines/{}""#, a.id, first.id),
        format!(r#"href="/orders/{}/lines/new""#, a.id),
        "New line".to_string(),
    ] {
        assert!(text.contains(&needle), "{needle}: {text}");
    }
    // The other parent's line, the `hide(index)` column and the `read_if` column stay out.
    assert!(!text.contains("OTHER-PARENT"), "{text}");
    assert!(!text.contains("Memo"), "{text}");
    assert!(!text.contains("Cost"), "{text}");
    // The parent key is the same on every row: not a column.
    assert!(!text.contains(r#"<th scope="col">Order</th>"#), "{text}");
    // `INLINE_ROWS = 0`: only a link to the index, named like the child index.
    assert!(!text.contains("No order notes yet"), "{text}");
    assert!(text.contains(">Order notes</a>"), "{text}");
    assert!(
        text.contains(&format!(r#"href="/orders/{}/notes""#, a.id)),
        "{text}"
    );
}

#[tokio::test]
async fn the_table_has_a_cap_and_a_link_to_the_whole_list() {
    let (client, repo) = setup().await;
    let a = order(&repo, "A-1").await;
    for n in 0..5 {
        line(&repo, &a, &format!("SKU-{n}")).await;
    }
    client.log_in(1i64);
    let page = client.get(&format!("/orders/{}", a.id)).await;
    let text = main_of(&page);
    // `INLINE_ROWS = 3`.
    assert_eq!(text.matches("SKU-").count(), 3, "{text}");
    assert!(text.contains("View all 5"), "{text}");
    assert!(
        text.contains(&format!(r#"href="/orders/{}/lines""#, a.id)),
        "{text}"
    );
}

#[tokio::test]
async fn a_parent_with_no_children_says_so() {
    let (client, repo) = setup().await;
    let a = order(&repo, "A-1").await;
    client.log_in(1i64);
    client
        .get(&format!("/orders/{}", a.id))
        .await
        .assert_ok()
        .assert_text_contains("No lines yet.");
}

#[tokio::test]
async fn a_manager_reads_the_column_that_has_a_read_rule() {
    let (client, repo) = setup().await;
    let a = order(&repo, "A-1").await;
    line(&repo, &a, "SKU-ONE").await;
    let boss = repo
        .create_with(
            Changeset::<Staff>::new()
                .put(Staff::NAME, "Boss")
                .put(Staff::ROLE, "manager"),
        )
        .await
        .unwrap();
    let clerk = repo
        .create_with(Changeset::<Staff>::new().put(Staff::NAME, "Clerk"))
        .await
        .unwrap();
    let show = format!("/orders/{}", a.id);
    client.log_in(boss.id);
    client
        .get(&show)
        .await
        .assert_ok()
        .assert_text_contains("Cost");
    let other = client.new_browser();
    other.log_in(clerk.id);
    let text = main_of(&other.get(&show).await);
    assert!(text.contains("SKU-ONE") && !text.contains("Cost"), "{text}");
}

#[tokio::test]
async fn the_history_names_the_user_and_the_change() {
    let (client, repo) = setup().await;
    let ann = repo
        .create_with(Changeset::<Staff>::new().put(Staff::NAME, "Ann Lee"))
        .await
        .unwrap();
    let a = order(&repo, "A-1").await;
    client.log_in(ann.id);
    let show = format!("/orders/{}", a.id);
    client
        .post_form(
            &show,
            &[
                ("_method", "PATCH"),
                ("amount", "25"),
                ("internal", "secret-internal"),
            ],
        )
        .await
        .assert_status(303);
    repo.trusted_as(Actor::user(ann.id))
        .update_with(
            a.id,
            Changeset::<Order>::new().put(Order::TOKEN, "tok-123".to_string()),
        )
        .await
        .unwrap();

    let page = client.get(&show).await;
    page.assert_ok()
        .assert_text_contains("History")
        .assert_text_contains("Ann Lee")
        .assert_text_contains("Amount")
        // Before and after.
        .assert_text_contains("10")
        .assert_text_contains("25")
        // The creation was made by the repo, with no actor.
        .assert_text_contains("system")
        // A private column changed; its value is not recorded.
        .assert_text_contains("changed (value not recorded)");
    let text = main_of(&page);
    assert!(!text.contains("tok-123"), "{text}");
    // `hide(show)`: the page does not print the column, so its trail does not either.
    assert!(!text.contains("secret-internal"), "{text}");
    assert!(!text.contains("user "), "the label replaces the id: {text}");
}

#[tokio::test]
async fn without_a_named_user_model_the_history_prints_the_id() {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Order>()
        .register::<Line>()
        .register::<Note>()
        .register::<Memo>()
        .register::<Quiet>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let a = order(&repo, "A-1").await;
    client.log_in(7i64);
    let show = format!("/orders/{}", a.id);
    client
        .post_form(&show, &[("_method", "PATCH"), ("amount", "25")])
        .await
        .assert_status(303);
    client
        .get(&show)
        .await
        .assert_ok()
        .assert_text_contains("user 7");
}

#[tokio::test]
async fn only_a_viewer_who_may_edit_sees_the_history() {
    let (client, repo) = setup().await;
    let owner = Uuid::new_v4();
    let memo = repo
        .trusted_as(Actor::user(owner))
        .create_with(
            Changeset::<Memo>::new()
                .put(Memo::TEXT, "hello")
                .put(Memo::OWNER_ID, owner),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let show = format!("/memos/{}", memo.id);
    client.log_in(owner);
    client
        .get(&show)
        .await
        .assert_ok()
        .assert_text_contains("History");
    // Another user reads the memo and may not edit it: no trail.
    let other = client.new_browser();
    other.log_in(Uuid::new_v4());
    let page = other.get(&show).await;
    page.assert_ok().assert_text_contains("hello");
    assert!(!main_of(&page).contains("History"));
}

#[tokio::test]
async fn history_rows_zero_turns_the_section_off() {
    let (client, repo) = setup().await;
    let quiet = repo
        .create_with(Changeset::<Quiet>::new().put(Quiet::TEXT, "hi"))
        .await
        .unwrap();
    client.log_in(1i64);
    let page = client.get(&format!("/quiet/{}", quiet.id)).await;
    page.assert_ok().assert_text_contains("hi");
    assert!(!main_of(&page).contains("History"));
}
