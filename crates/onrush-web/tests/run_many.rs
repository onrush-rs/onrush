//! `#[action(many)]` on the derived HTML pages: `resources "/memos" => derived Memo { actions
//! publish; }` also mounts `POST /memos/publish` over the index page's checked rows (`ids[]`),
//! when the action is `many`. The index shows a checkbox per row and a button per `many` action;
//! success is a `303` to the index with a flash; any failure changes nothing and re-renders the
//! index with the failure's own status (`404`/`403`/`422`/`400`) and the reason. An edge `Policy`
//! is asked `Custom(name)` once per distinct id. Driven through `browser_pipeline` with
//! `TestClient`.

use std::sync::{Arc, Mutex};

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

fn hook(cs: Changeset<Memo>) -> Changeset<Memo> {
    if cs.get(Memo::STATUS).as_deref() == Some("published")
        && cs.get(Memo::TITLE).as_deref() == Some("banned")
    {
        return cs.add_error(Memo::TITLE, "is banned from publishing");
    }
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
#[table = "rm_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
    #[rush(readonly)]
    status: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Memo {
    /// Publish a memo.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "published"))
    }

    /// Refused for a memo titled `locked`.
    #[action(many, done = "Sealed.")]
    fn seal(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "sealed"))
    }

    #[policy(action = seal)]
    fn not_locked(_actor: &Actor, memo: &Memo) -> Access {
        (memo.title != "locked").into()
    }

    /// Listed, but not `many`: no checkbox, no bulk route.
    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "touched"))
    }
}

/// Only a non-`many` action: the index has no checkboxes at all.
#[derive(Clone, toasty::Model, Resource)]
#[table = "rm_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
}

#[onrush::actions]
impl Note {
    /// Touch a note.
    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::STATUS, "touched"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "rm_shelves"]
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
#[table = "rm_books"]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
    #[rush(readonly)]
    read: bool,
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
    /// Mark a book read.
    #[action(many)]
    fn finish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Book::READ, true))
    }
}

/// A plain, trusted resource.
#[derive(Clone, toasty::Model, Resource)]
#[table = "rm_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    closed: bool,
}

#[onrush::actions]
impl Ticket {
    /// Close a ticket.
    #[action(many)]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/memos" => derived Memo { actions many publish, many seal, touch; };
    resources "/notes" => derived Note { actions touch; };
    resources "/shelves" => derived Shelf {
        resources "/books" => derived Book { actions many finish; };
    };
    resources "/tickets" => derived Ticket { actions many close; };
}

/// Gives the test client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

async fn setup_with(policy: Option<SharedPolicy>) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Note>()
        .register::<Shelf>()
        .register::<Book>()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let mut router = routes();
    if let Some(p) = policy {
        router = router.layer(Extension(p));
    }
    let router = router.layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn setup() -> (TestClient, Repo) {
    setup_with(None).await
}

async fn memo(repo: &Repo, owner: i64, title: &str) -> Memo {
    repo.create_with::<Memo>(
        Changeset::new()
            .put(Memo::TITLE, title)
            .put(Memo::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn status_of(repo: &Repo, m: &Memo) -> String {
    repo.fetch::<Memo>(m.id).await.unwrap().unwrap().status
}

fn pairs(ids: &[&Memo]) -> Vec<(String, String)> {
    ids.iter()
        .map(|m| ("ids[]".to_string(), m.id.to_string()))
        .collect()
}

async fn post_ids(client: &TestClient, url: &str, ids: &[&Memo]) -> onrush_test::TestResponse {
    let owned = pairs(ids);
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    client.post_form(url, &borrowed).await
}

#[tokio::test]
async fn the_index_offers_checkboxes_and_a_button_per_many_action() {
    let (client, repo) = setup().await;
    let (a, b) = (memo(&repo, 1, "a").await, memo(&repo, 1, "b").await);
    client.log_in(1_i64);
    let index = client.get("/memos").await;
    index.assert_ok();
    for m in [&a, &b] {
        index.assert_text_contains(&format!(
            r#"<input type="checkbox" name="ids[]" value="{}""#,
            m.id
        ));
    }
    index
        .assert_text_contains(r#"formaction="/memos/publish""#)
        .assert_text_contains("Publish selected")
        .assert_text_contains(r#"formaction="/memos/seal""#);
    assert!(
        !index.text().contains("/memos/touch"),
        "a listed action without `many` has no bulk button: {}",
        index.text()
    );
    // No many action on a page: the plain table, no checkboxes.
    let _ = repo
        .create::<Note>(&[("title".to_string(), "n".to_string())].into())
        .await
        .unwrap();
    let notes = client.get("/notes").await;
    notes.assert_ok();
    assert!(!notes.text().contains("ids[]"), "{}", notes.text());
    // No rows, no bulk buttons.
    let empty = {
        let (c, _r) = setup().await;
        c.log_in(1_i64);
        c.get("/memos").await
    };
    assert!(!empty.text().contains("formaction"), "{}", empty.text());
}

#[tokio::test]
async fn success_is_a_303_to_the_index_with_a_flash() {
    let (client, repo) = setup().await;
    let (a, b) = (memo(&repo, 1, "a").await, memo(&repo, 1, "b").await);
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    let r = post_ids(&client, "/memos/publish", &[&a, &b, &a]).await;
    r.assert_status(303);
    assert_eq!(r.redirect_target(), Some("/memos"));
    assert_eq!(status_of(&repo, &a).await, "published");
    assert_eq!(status_of(&repo, &b).await, "published");
    client
        .get("/memos")
        .await
        .assert_ok()
        .assert_text_contains("Done: publish (2 records).");
    // The single route still works.
    let c = memo(&repo, 1, "c").await;
    client
        .post_form(&format!("/memos/{}/publish", c.id), &[])
        .await
        .assert_status(303);
    // GET on the bulk path is a 405.
    client.get("/memos/publish").await.assert_status(405);
}

#[tokio::test]
async fn bulk_run_honours_the_done_text_and_adds_the_count() {
    let (client, repo) = setup().await;
    let (a, b) = (memo(&repo, 1, "a").await, memo(&repo, 1, "b").await);
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    post_ids(&client, "/memos/seal", &[&a, &b])
        .await
        .assert_status(303);
    let page = client.get("/memos").await.assert_ok().text();
    assert!(page.contains("Sealed. (2 records)"), "{page}");
    assert!(!page.contains("Done: seal"), "{page}");
    // One row: the text alone.
    let c = memo(&repo, 1, "c").await;
    client.get("/memos").await.assert_ok();
    post_ids(&client, "/memos/seal", &[&c])
        .await
        .assert_status(303);
    let page = client.get("/memos").await.assert_ok().text();
    assert!(page.contains("Sealed."), "{page}");
    assert!(!page.contains("(1 record"), "{page}");
}

/// A catalogue wins over the declared `done` text, and it can also word the count: the bulk
/// flash asks `resource_<name>_action_<action>_done`, then `flash_action_done_count`.
#[tokio::test]
async fn bulk_done_text_follows_the_catalogue() {
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Note>()
        .register::<Shelf>()
        .register::<Book>()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new()).error_pages(
        onrush_web::error_pages::from_fn(|_, _| None).locale(|_| {
            Some(onrush_web::error::ErrorLocale::new("de", |key| match key {
                "resource_memo_action_publish_done" => Some("Veröffentlicht.".to_string()),
                "resource_memo_action_seal_done" => Some("Versiegelt.".to_string()),
                "flash_action_done_count" => Some("{done} ({count} Notizen)".to_string()),
                _ => None,
            }))
        }),
    );
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let (a, b) = (memo(&repo, 1, "a").await, memo(&repo, 1, "b").await);
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    // No declared `done`: the catalogue text of the action, with the catalogue count text.
    post_ids(&client, "/memos/publish", &[&a, &b])
        .await
        .assert_status(303);
    let page = client.get("/memos").await.assert_ok().text();
    assert!(page.contains("Veröffentlicht. (2 Notizen)"), "{page}");
    // A declared `done` (`Sealed.`): the catalogue text wins over it.
    post_ids(&client, "/memos/seal", &[&a, &b])
        .await
        .assert_status(303);
    let page = client.get("/memos").await.assert_ok().text();
    assert!(page.contains("Versiegelt. (2 Notizen)"), "{page}");
    assert!(!page.contains("Sealed."), "{page}");
}

#[tokio::test]
async fn nothing_checked_is_an_error_flash_and_no_run() {
    let (client, repo) = setup().await;
    memo(&repo, 1, "a").await;
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    let r = client.post_form("/memos/publish", &[]).await;
    r.assert_status(303);
    assert_eq!(r.redirect_target(), Some("/memos"));
    client
        .get("/memos")
        .await
        .assert_text_contains("Select at least one memo first.");
}

#[tokio::test]
async fn a_foreign_id_is_a_404_index_and_nothing_changes() {
    let (client, repo) = setup().await;
    let (mine, theirs) = (memo(&repo, 1, "mine").await, memo(&repo, 2, "theirs").await);
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    post_ids(&client, "/memos/publish", &[&mine, &theirs])
        .await
        .assert_status(404)
        .assert_text_contains("could not be found; nothing was changed")
        // The index is re-rendered, the buttons included.
        .assert_text_contains(r#"formaction="/memos/publish""#);
    assert_eq!(status_of(&repo, &mine).await, "");
    assert_eq!(status_of(&repo, &theirs).await, "");
}

#[tokio::test]
async fn a_policy_refusal_is_403_and_a_validation_failure_422_naming_the_id() {
    let (client, repo) = setup().await;
    let (fine, locked, banned) = (
        memo(&repo, 1, "fine").await,
        memo(&repo, 1, "locked").await,
        memo(&repo, 1, "banned").await,
    );
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    post_ids(&client, "/memos/seal", &[&fine, &locked])
        .await
        .assert_status(403)
        .assert_text_contains("You may not seal one of the selected records");
    assert_eq!(status_of(&repo, &fine).await, "", "rolled back");
    let r = post_ids(&client, "/memos/publish", &[&fine, &banned]).await;
    r.assert_status(422)
        .assert_text_contains(&banned.id.to_string())
        .assert_text_contains("is banned from publishing");
    assert_eq!(status_of(&repo, &fine).await, "", "rolled back");
}

#[tokio::test]
async fn the_cap_and_malformed_ids_are_400() {
    let (client, repo) = setup().await;
    let m = memo(&repo, 1, "m").await;
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    let ids: Vec<(String, String)> = (0..101)
        .map(|_| ("ids[]".to_string(), Uuid::new_v4().to_string()))
        .collect();
    let borrowed: Vec<(&str, &str)> = ids.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    client
        .post_form("/memos/publish", &borrowed)
        .await
        .assert_status(400)
        .assert_text_contains("at most 100");
    client
        .post_form("/memos/publish", &[("ids[]", "not-a-uuid")])
        .await
        .assert_status(400)
        .assert_text_contains("not a valid id");
    assert_eq!(status_of(&repo, &m).await, "");
}

#[tokio::test]
async fn without_many_there_is_no_bulk_route() {
    let (client, repo) = setup().await;
    let m = memo(&repo, 1, "m").await;
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    // `touch` is listed (its single route exists) but is not `many`: nothing at the bulk path.
    let r = post_ids(&client, "/memos/touch", &[&m]).await;
    assert!(matches!(r.status().as_u16(), 404 | 405), "{}", r.status());
    assert_eq!(status_of(&repo, &m).await, "");
    client
        .post_form(&format!("/memos/{}/touch", m.id), &[])
        .await
        .assert_status(303);
    assert!(ROUTE_PATTERNS.contains(&("POST", "/memos/{id}/touch")));
}

/// The `many` marker declares each bulk route, flat and nested, and each declared pattern
/// reaches the router: the table and the mounted routes agree.
#[tokio::test]
async fn every_declared_bulk_route_reaches_the_router() {
    for bulk in [
        ("POST", "/memos/publish"),
        ("POST", "/memos/seal"),
        ("POST", "/shelves/{shelf_id}/books/finish"),
        ("POST", "/tickets/close"),
    ] {
        assert!(
            ROUTE_PATTERNS.contains(&bulk),
            "{bulk:?}: {ROUTE_PATTERNS:?}"
        );
    }
    // `touch` has no `#[action(many)]`: no bulk route.
    assert!(!ROUTE_PATTERNS.iter().any(|(_, p)| *p == "/memos/touch"));
    let (_, repo) = setup().await;
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = routes()
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);
    onrush_test::assert_paths_reachable(router, ROUTE_PATTERNS).await;
}

#[tokio::test]
async fn nested_bulk_runs_under_the_parent() {
    let (client, repo) = setup().await;
    let shelf = |owner: i64, name: &'static str| {
        let repo = repo.clone();
        async move {
            repo.create_with::<Shelf>(
                Changeset::new()
                    .put(Shelf::NAME, name)
                    .put(Shelf::OWNER_ID, owner),
            )
            .await
            .unwrap()
        }
    };
    let (mine, other, theirs) = (
        shelf(1, "mine").await,
        shelf(1, "other").await,
        shelf(2, "theirs").await,
    );
    let book = |s: &Shelf, title: &'static str| {
        let (repo, shelf_id) = (repo.clone(), s.id);
        async move {
            repo.create_with::<Book>(
                Changeset::new()
                    .put(Book::TITLE, title)
                    .put(Book::SHELF_ID, shelf_id)
                    .put(Book::READER_ID, 1i64),
            )
            .await
            .unwrap()
        }
    };
    let (b1, b2, stray) = (
        book(&mine, "b1").await,
        book(&mine, "b2").await,
        book(&other, "stray").await,
    );
    let read = |b: &Book| {
        let (repo, id) = (repo.clone(), b.id);
        async move { repo.fetch::<Book>(id).await.unwrap().unwrap().read }
    };
    client.log_in(1_i64);
    let base = format!("/shelves/{}/books", mine.id);
    client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains(&format!(r#"formaction="{base}/finish""#));
    let ids = |books: &[&Book]| -> Vec<(String, String)> {
        books
            .iter()
            .map(|b| ("ids[]".to_string(), b.id.to_string()))
            .collect()
    };
    let post = |url: String, books: Vec<(String, String)>| {
        let client = &client;
        async move {
            let borrowed: Vec<(&str, &str)> = books
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            client.post_form(&url, &borrowed).await
        }
    };
    // Another parent's child: 404, nothing changes.
    post(format!("{base}/finish"), ids(&[&b1, &stray]))
        .await
        .assert_status(404);
    assert!(!read(&b1).await && !read(&stray).await);
    // A hidden parent: 404 before any id is looked at.
    post(format!("/shelves/{}/books/finish", theirs.id), ids(&[&b1]))
        .await
        .assert_status(404);
    assert!(!read(&b1).await);
    // Its own children run, and the redirect is the nested index. The `many` marker declares
    // the nested bulk route, so `path!` builds it.
    let r = post(
        path!("/shelves/{shelf_id}/books/finish", shelf_id = mine.id).to_string(),
        ids(&[&b1, &b2]),
    )
    .await;
    r.assert_status(303);
    assert_eq!(r.redirect_target(), Some(base.as_str()));
    assert!(read(&b1).await && read(&b2).await && !read(&stray).await);
}

#[tokio::test]
async fn an_edge_policy_is_asked_per_distinct_id_and_a_trusted_resource_runs_trusted() {
    use onrush_web::authz::{Action, AuthzContext, Policy};

    struct Recording(Arc<Mutex<Vec<String>>>, bool);
    #[async_trait::async_trait]
    impl Policy for Recording {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            resource: onrush_web::authz::ResourceRef,
            action: Action,
            id: Option<AnyId>,
        ) -> Result<()> {
            if matches!(action, Action::Custom(_)) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{resource}:{action:?}:{}", id.is_some()));
            }
            if self.1 {
                Ok(())
            } else {
                Err(Error::forbidden("closed"))
            }
        }
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let (client, repo) = setup_with(Some(onrush_web::authz::shared(Recording(
        seen.clone(),
        true,
    ))))
    .await;
    let (a, b) = (memo(&repo, 1, "a").await, memo(&repo, 1, "b").await);
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    seen.lock().unwrap().clear();
    post_ids(&client, "/memos/publish", &[&a, &b, &a])
        .await
        .assert_status(303);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Memo:Custom(\"publish\"):true"; 2],
        "once per distinct id, with the id"
    );

    // Over the cap: refused before the policy is asked about any id.
    seen.lock().unwrap().clear();
    let over: Vec<(String, String)> = (0..101)
        .map(|_| ("ids[]".to_string(), Uuid::new_v4().to_string()))
        .collect();
    let borrowed: Vec<(&str, &str)> = over.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    client
        .post_form("/memos/publish", &borrowed)
        .await
        .assert_status(400);
    // Only the re-rendered index's own button checks (one per bulk action), never 101 asks.
    assert!(
        seen.lock().unwrap().len() <= 3,
        "{:?}",
        seen.lock().unwrap()
    );

    // A refusing policy: 403 and nothing runs; a trusted resource is gated by it alone.
    let (client, repo) = setup_with(Some(onrush_web::authz::shared(Recording(
        Arc::new(Mutex::new(Vec::new())),
        false,
    ))))
    .await;
    let t = repo
        .create_with::<Ticket>(Changeset::new().put(Ticket::TITLE, "t"))
        .await
        .unwrap();
    client.get("/").await.assert_ok();
    client
        .post_form("/tickets/close", &[("ids[]", &t.id.to_string())])
        .await
        .assert_status(403);
    assert!(!repo.fetch::<Ticket>(t.id).await.unwrap().unwrap().closed);

    // Trusted, no policy: it just runs.
    let (client, repo) = setup().await;
    let t = repo
        .create_with::<Ticket>(Changeset::new().put(Ticket::TITLE, "t"))
        .await
        .unwrap();
    client.get("/").await.assert_ok();
    client
        .post_form("/tickets/close", &[("ids[]", &t.id.to_string())])
        .await
        .assert_status(303);
    assert!(repo.fetch::<Ticket>(t.id).await.unwrap().unwrap().closed);
}

/// The bulk POST is a state-changing browser form like any other: without the CSRF token, or
/// from another site, it is refused before it runs.
#[tokio::test]
async fn the_bulk_post_needs_csrf_and_a_same_origin_request() {
    let (client, repo) = setup().await;
    let m = memo(&repo, 1, "m").await;
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    let body = format!("ids%5B%5D={}", m.id);
    let form = ("content-type", "application/x-www-form-urlencoded");
    let r = client
        .request("POST", "/memos/publish", &[form], body.clone())
        .await;
    assert_eq!(r.status().as_u16(), 403, "no CSRF token");
    assert_eq!(status_of(&repo, &m).await, "");
    let r = client
        .request(
            "POST",
            "/memos/publish",
            &[form, ("sec-fetch-site", "cross-site")],
            body,
        )
        .await;
    assert_eq!(r.status().as_u16(), 403, "cross-site");
    assert_eq!(status_of(&repo, &m).await, "");
    post_ids(&client, "/memos/publish", &[&m])
        .await
        .assert_status(303);
    assert_eq!(status_of(&repo, &m).await, "published");
}
