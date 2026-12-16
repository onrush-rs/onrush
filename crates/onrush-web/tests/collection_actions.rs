//! Collection actions on the derived HTML pages: `resources "/memos" => derived Memo { actions
//! collection draft; }` mounts `POST /memos/draft`, a button form on the index page, and a handler
//! that answers `303` to the new record or a `422` re-render of the index with the errors under
//! that action's form. An actor-aware resource runs through the data layer (`401` anonymous,
//! `403` refused, a hidden parent `404`); a trusted one runs trusted; an installed edge `Policy`
//! is asked `Custom(name)` with `id: None`. Driven through `browser_pipeline` with `TestClient`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

static STAFF_RUNS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, toasty::Model, Resource)]
#[table = "ca_memos"]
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
    /// Start a draft with just a title.
    #[action(args(Memo::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "draft"))
    }

    /// Only user 1 may run it.
    #[action(args(Memo::TITLE))]
    fn staff() -> Result<Changeset<Self>> {
        STAFF_RUNS.fetch_add(1, Ordering::SeqCst);
        Ok(Changeset::new().put(Memo::STATUS, "staff"))
    }

    /// Archive one memo (a member action, for the hand-wired mounts).
    #[action]
    fn archive(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "archived"))
    }

    #[policy(action = staff)]
    fn only_staff(actor: &Actor) -> Access {
        (actor.user_id_as::<i64>() == Some(1)).into()
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ca_shelves"]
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
#[table = "ca_books"]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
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
    /// Start a book.
    #[action(args(Book::TITLE))]
    fn start() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Name the book after its shelf: the action learns the parent from `ctx` (ADR 0020).
    #[action]
    async fn tagged(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let shelf = ctx.parent_id::<Shelf>()?;
        Ok(Changeset::new().put(Book::TITLE, format!("in-{}", &shelf.to_string()[..8])))
    }
}

/// A plain, trusted resource.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ca_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[onrush::actions]
impl Ticket {
    /// Open a ticket.
    #[action]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::TITLE, "opened"))
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/memos" => derived Memo { actions collection draft, collection staff; };
    resources "/shelves" => derived Shelf {
        resources "/books" => derived Book { actions collection start, collection tagged; };
    };
    resources "/tickets" => derived Ticket { actions collection open; };
}

/// Gives the test client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

async fn setup_with(policy: Option<SharedPolicy>) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Memo>()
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

fn id_from(path: &str) -> Uuid {
    path.rsplit('/').next().unwrap().parse().unwrap()
}

#[tokio::test]
async fn success_is_a_303_to_the_new_record_with_the_owner_stamped() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    // The undeclared `status` and `owner_id` are ignored.
    let r = client
        .post_form(
            "/memos/draft",
            &[("title", "hello"), ("status", "forged"), ("owner_id", "9")],
        )
        .await;
    r.assert_status(303);
    let target = r.redirect_target().unwrap().to_string();
    let id = id_from(&target);
    assert_eq!(target, format!("/memos/{id}"));
    let m = repo.fetch::<Memo>(id).await.unwrap().unwrap();
    assert_eq!(
        (m.title.as_str(), m.status.as_str(), m.owner_id),
        ("hello", "draft", 1)
    );
    client
        .get(&target)
        .await
        .assert_ok()
        .assert_text_contains("Done: draft.");
    // The index offers the action as a button form: CSRF'd, one input per declared argument.
    let index = client.get("/memos").await;
    index
        .assert_ok()
        .assert_text_contains(r#"action="/memos/draft""#)
        .assert_text_contains(r#"<button type="submit">Draft</button>"#)
        .assert_text_contains("<p>Start a draft with just a title.</p>")
        .assert_text_contains(r#"name="title""#);
    // `GET` on the action path is a 405, not show's 404.
    client.get("/memos/draft").await.assert_status(405);
}

#[tokio::test]
async fn invalid_input_re_renders_the_index_as_a_422_with_errors_under_the_form() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();
    let r = client
        .post_form("/memos/draft", &[("title", "a title far too long")])
        .await;
    r.assert_status(422)
        .assert_text_contains("should be at most 12 character(s)");
    // The submitted value is kept in the form, and nothing was created.
    r.assert_text_contains("a title far too long");
    assert_eq!(repo.count::<Memo>().await.unwrap(), 0);
    let r = client.post_form("/memos/draft", &[("title", "")]).await;
    r.assert_status(422).assert_text_contains("can't be blank");
}

#[tokio::test]
async fn anonymous_is_401_and_a_policy_refusal_is_403_and_hides_the_button() {
    let (client, repo) = setup().await;
    // Anonymous: refused (401), and the page offers no button for an action it cannot run.
    client.get("/").await.assert_ok();
    client
        .post_form("/memos/draft", &[("title", "x")])
        .await
        .assert_status(401);
    assert_eq!(repo.count::<Memo>().await.unwrap(), 0);
    // Bob: `staff` is refused (403) before the body runs, and its button is hidden.
    let runs = STAFF_RUNS.load(Ordering::SeqCst);
    client.log_in(2_i64);
    client
        .post_form("/memos/staff", &[("title", "x")])
        .await
        .assert_status(403);
    assert_eq!(STAFF_RUNS.load(Ordering::SeqCst), runs);
    let index = client.get("/memos").await;
    index
        .assert_ok()
        .assert_text_contains(r#"action="/memos/draft""#);
    assert!(
        !index.text().contains(r#"action="/memos/staff""#),
        "{}",
        index.text()
    );
    // Alice may.
    client.log_in(1_i64);
    client
        .get("/memos")
        .await
        .assert_text_contains(r#"action="/memos/staff""#);
    client
        .post_form("/memos/staff", &[("title", "x")])
        .await
        .assert_status(303);
    assert_eq!(STAFF_RUNS.load(Ordering::SeqCst), runs + 1);
}

/// ADR 0020: a nested collection action reads its parent key from the context.
#[tokio::test]
async fn a_nested_collection_action_reads_its_parent_id() {
    let (client, repo) = setup().await;
    let mine = repo
        .create_with::<Shelf>(
            Changeset::new()
                .put(Shelf::NAME, "mine")
                .put(Shelf::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    client.log_in(1_i64);
    client.get("/").await.assert_ok();
    client
        .post_form(&format!("/shelves/{}/books/tagged", mine.id), &[])
        .await
        .assert_status(303);
    let books = repo.list::<Book>().await.unwrap();
    assert_eq!(books.len(), 1);
    assert_eq!(books[0].title, format!("in-{}", &mine.id.to_string()[..8]));
}

#[tokio::test]
async fn nested_actions_read_the_parent_first_and_stamp_it() {
    let (client, repo) = setup().await;
    let mine = repo
        .create_with::<Shelf>(
            Changeset::new()
                .put(Shelf::NAME, "mine")
                .put(Shelf::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let theirs = repo
        .create_with::<Shelf>(
            Changeset::new()
                .put(Shelf::NAME, "theirs")
                .put(Shelf::OWNER_ID, 2i64),
        )
        .await
        .unwrap();
    client.log_in(1_i64);
    let index = client.get(&format!("/shelves/{}/books", mine.id)).await;
    index
        .assert_ok()
        .assert_text_contains(&format!(r#"action="/shelves/{}/books/start""#, mine.id));
    // A forged `shelf_id` in the form is never read: the path decides.
    let r = client
        .post_form(
            &format!("/shelves/{}/books/start", mine.id),
            &[("title", "one"), ("shelf_id", &theirs.id.to_string())],
        )
        .await;
    r.assert_status(303);
    let id = id_from(r.redirect_target().unwrap());
    assert_eq!(
        r.redirect_target().unwrap(),
        format!("/shelves/{}/books/{id}", mine.id)
    );
    assert_eq!(
        repo.fetch::<Book>(id).await.unwrap().unwrap().shelf_id,
        mine.id
    );
    // A hidden parent is a 404 on the page and on the action, and nothing is created.
    client
        .get(&format!("/shelves/{}/books", theirs.id))
        .await
        .assert_status(404);
    client
        .post_form(
            &format!("/shelves/{}/books/start", theirs.id),
            &[("title", "two")],
        )
        .await
        .assert_status(404);
    assert_eq!(repo.count::<Book>().await.unwrap(), 1);
    // Invalid input re-renders the nested index with a 422.
    client
        .post_form(
            &format!("/shelves/{}/books/start", mine.id),
            &[("title", "")],
        )
        .await
        .assert_status(422)
        .assert_text_contains("can't be blank");
}

#[tokio::test]
async fn a_trusted_resource_runs_trusted_and_an_edge_policy_sees_no_id() {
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
            self.0
                .lock()
                .unwrap()
                .push(format!("{resource}:{action:?}:{}", id.is_some()));
            if self.1 {
                Ok(())
            } else {
                Err(Error::forbidden("closed"))
            }
        }
    }

    // Trusted, no policy: it just runs.
    let (client, repo) = setup().await;
    client.get("/").await.assert_ok();
    client
        .get("/tickets")
        .await
        .assert_ok()
        .assert_text_contains(r#"action="/tickets/open""#);
    let r = client.post_form("/tickets/open", &[]).await;
    r.assert_status(303);
    let id = id_from(r.redirect_target().unwrap());
    assert_eq!(
        repo.fetch::<Ticket>(id).await.unwrap().unwrap().title,
        "opened"
    );

    // A policy that allows: asked `Custom("open")` with no id, for the page's button and the run.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (client, _repo) = setup_with(Some(onrush_web::authz::shared(Recording(
        seen.clone(),
        true,
    ))))
    .await;
    client.get("/").await.assert_ok();
    client.get("/tickets").await.assert_ok();
    client
        .post_form("/tickets/open", &[])
        .await
        .assert_status(303);
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter().all(|s| s == "Ticket:Custom(\"open\"):false"
            || s.starts_with("Ticket:List")
            || s.starts_with("Ticket:Show")
            || s.starts_with("Ticket:Create")),
        "{seen:?}"
    );
    assert!(
        seen.contains(&"Ticket:Custom(\"open\"):false".to_string()),
        "{seen:?}"
    );

    // A policy that refuses: 403, nothing created, and no button.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (client, repo) = setup_with(Some(onrush_web::authz::shared(Recording(seen, false)))).await;
    client.get("/").await.assert_ok();
    client
        .post_form("/tickets/open", &[])
        .await
        .assert_status(403);
    assert_eq!(repo.count::<Ticket>().await.unwrap(), 0);
}

#[tokio::test]
async fn the_route_is_in_the_route_table_and_a_missing_csrf_token_is_refused() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    // `path!` accepts the declared collection pattern (a compile-time check: this line is it).
    let url = path!("/memos/draft");
    assert_eq!(url.to_string(), "/memos/draft");
    let nested = path!("/shelves/{shelf_id}/books/start", shelf_id = "7");
    assert_eq!(nested.to_string(), "/shelves/7/books/start");
    assert!(ROUTE_PATTERNS.contains(&("POST", "/memos/draft")));
    // Without the CSRF token the post is refused before the action runs.
    let r = client
        .request(
            "POST",
            "/memos/draft",
            &[("content-type", "application/x-www-form-urlencoded")],
            "title=x",
        )
        .await;
    r.assert_status(403);
    assert_eq!(repo.count::<Memo>().await.unwrap(), 0);
}

/// The hand-wired entry points: the pre-existing `derived_resources` (member handles only) still
/// mounts `POST {base}/{id}/{name}`, and `derived_resources_any` mounts both kinds side by side.
#[tokio::test]
async fn the_hand_wired_mounts_keep_member_actions_and_add_collection_ones() {
    use onrush_web::crud::{AnyActionRef, DefaultPages};

    let repo = Repo::builder()
        .register::<Memo>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = axum::Router::<AppState>::new()
        .route("/", get(blank))
        .derived_resources::<Memo, DefaultPages>("/old", &[Memo::ACTION_ARCHIVE])
        .derived_resources_any::<Memo, DefaultPages>(
            "/mixed",
            &[
                AnyActionRef::from(Memo::ACTION_ARCHIVE),
                AnyActionRef::from(Memo::ACTION_DRAFT),
            ],
        )
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.log_in(1_i64);
    client.get("/").await.assert_ok();

    let r = client.post_form("/mixed/draft", &[("title", "one")]).await;
    r.assert_status(303);
    let id = id_from(r.redirect_target().unwrap());
    assert_eq!(r.redirect_target().unwrap(), format!("/mixed/{id}"));

    client
        .post_form(&format!("/old/{id}/archive"), &[])
        .await
        .assert_status(303);
    assert_eq!(
        repo.fetch::<Memo>(id).await.unwrap().unwrap().status,
        "archived"
    );
    client
        .post_form(&format!("/mixed/{id}/archive"), &[])
        .await
        .assert_status(303);
    // The old mount lists no collection action, so nothing creates through it.
    let before = repo.count::<Memo>().await.unwrap();
    let r = client.post_form("/old/draft", &[("title", "two")]).await;
    assert_ne!(r.status(), 303, "{}", r.text());
    assert_eq!(repo.count::<Memo>().await.unwrap(), before);
}
