//! B5: nested JSON mounts for a parent-scoped resource (`#[rush(parent)]`).
//!
//! `JsonApi::resource::<Doc>("/api/folders/{folder_id}/docs")`: the parent is read under its own
//! scope first (hidden = 404 before the child is touched), the key is stamped from the path and
//! never read from the body, list/show/update/destroy/actions are matched on it, and a flat
//! mount of the resource is refused.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionInput, Changeset, Repo, Resource, Secret, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[rush(workspace)]
struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    docs: onrush_orm::HasMany<Doc>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 30)]
    title: String,
    #[rush(readonly)]
    approved: bool,
    #[rush(parent)]
    #[index]
    folder_id: Uuid,
    #[rush(actor)]
    writer_id: i64,
    #[belongs_to(key = folder_id, references = id)]
    folder: onrush_orm::BelongsTo<Folder>,
}

#[derive(ActionInput)]
struct Passphrase {
    #[rush(min_length = 8)]
    phrase: Secret,
}

#[actions]
impl Doc {
    /// Lock the doc with a passphrase.
    #[action(many, edges(json))]
    fn lock(&self, input: &Passphrase) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::APPROVED, input.phrase.expose().len() > 8))
    }

    /// Approve the doc.
    #[action]
    fn approve(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::APPROVED, true))
    }
}

/// A parent whose visibility is a `#[policy(read)]` filter: its owner's, or anyone's once public.
#[derive(Clone, toasty::Model, Resource)]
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
    pins: onrush_orm::HasMany<Pin>,
}

#[actions]
impl Board {
    #[policy(read)]
    fn visible(actor: &onrush_orm::Actor) -> onrush_orm::Filter<Board> {
        onrush_orm::Filter::owned_by(actor).or(Board::PUBLIC.eq(true))
    }
}

/// A plain (not actor-aware) child: the parent's read policy is its only protection.
#[derive(Clone, toasty::Model, Resource)]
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
    board: onrush_orm::BelongsTo<Board>,
    #[has_many]
    tacks: onrush_orm::HasMany<Tack>,
}

/// A plain grandchild: its chain (`Pin`, then `Board`) is gated by `Board`'s read rule.
#[derive(Clone, toasty::Model, Resource)]
struct Tack {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    color: String,
    #[rush(parent)]
    #[index]
    pin_id: Uuid,
    #[belongs_to(key = pin_id, references = id)]
    pin: onrush_orm::BelongsTo<Pin>,
}

/// A plain parent: nothing in the data layer gates it, so its plain child has no rule at all.
#[derive(Clone, toasty::Model, Resource)]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[has_many]
    books: onrush_orm::HasMany<Book>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Book {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(parent)]
    #[index]
    shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: onrush_orm::BelongsTo<Shelf>,
}

#[actions]
impl Pin {
    /// Star the pin.
    #[action]
    fn star(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Pin::STARRED, true))
    }
}

async fn board(state: &AppState, public: bool) -> Board {
    state
        .repo()
        .create_with::<Board>(
            Changeset::new()
                .put(Board::NAME, "b")
                .put(Board::PUBLIC, public)
                .put(Board::OWNER_ID, 2i64),
        )
        .await
        .unwrap()
}

async fn pin(state: &AppState, board: &Board, note: &str) -> Pin {
    state
        .repo()
        .create_with::<Pin>(
            Changeset::new()
                .put(Pin::NOTE, note)
                .put(Pin::BOARD_ID, board.id),
        )
        .await
        .unwrap()
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Folder>()
        .register::<Doc>()
        .register::<Board>()
        .register::<Pin>()
        .register::<Tack>()
        .register::<Shelf>()
        .register::<Book>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn api() -> JsonApi {
    JsonApi::new().resource::<Doc>("/api/folders/{folder_id}/docs")
}

fn app(state: AppState) -> axum::Router {
    api()
        .into_router()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state)
}

fn auth(user_id: i64) -> (String, String) {
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, user_id.to_string());
    let token = s.csrf_token();
    (
        format!(
            "{}={}",
            onrush_web::session::cookie_name(false),
            s.sign(&Config::for_test().secret_key_base)
        ),
        token,
    )
}

async fn send(
    app: &axum::Router,
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("cookie", &who.0).header("X-CSRF-Token", &who.1);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn folder(state: &AppState, name: &str, owner: i64) -> Folder {
    state
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, name)
                .put(Folder::OWNER_ID, owner),
        )
        .await
        .unwrap()
}

async fn doc(state: &AppState, folder: &Folder, title: &str, writer: i64) -> Doc {
    state
        .repo()
        .create_with::<Doc>(
            Changeset::new()
                .put(Doc::TITLE, title)
                .put(Doc::FOLDER_ID, folder.id)
                .put(Doc::WRITER_ID, writer),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_nested_resource_round_trips_with_the_key_stamped_from_the_path() {
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let mine = folder(&state, "mine", 1).await;
    let other = folder(&state, "other", 1).await;
    let base = format!("/api/folders/{}/docs", mine.id);

    // The body's `folder_id` is ignored: the path decides.
    let (status, created) = send(
        &app,
        Some(&me),
        "POST",
        &base,
        Some(json!({ "title": "one", "folder_id": other.id.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["folder_id"], mine.id.to_string());
    let id = created["id"].as_str().unwrap().to_string();

    let (status, listed) = send(&app, Some(&me), "GET", &base, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    let (status, shown) = send(&app, Some(&me), "GET", &format!("{base}/{id}"), None).await;
    assert_eq!(
        (status, shown["title"].as_str()),
        (StatusCode::OK, Some("one"))
    );

    // An update cannot move the child to another parent.
    let (status, updated) = send(
        &app,
        Some(&me),
        "PATCH",
        &format!("{base}/{id}"),
        Some(json!({ "title": "two", "folder_id": other.id.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["folder_id"], mine.id.to_string());
    assert_eq!(updated["title"], "two");

    let (status, approved) = send(
        &app,
        Some(&me),
        "POST",
        &format!("{base}/{id}/approve"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["approved"], true);

    // The other folder lists nothing, though both are mine.
    let (_, listed) = send(
        &app,
        Some(&me),
        "GET",
        &format!("/api/folders/{}/docs", other.id),
        None,
    )
    .await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 0);

    let (status, _) = send(&app, Some(&me), "DELETE", &format!("{base}/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_hidden_or_missing_parent_is_a_404_on_every_child_route() {
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let theirs = folder(&state, "bob's", 2).await;
    let their_doc = doc(&state, &theirs, "private", 2).await;

    let missing = Uuid::now_v7();
    for parent in [
        theirs.id.to_string(),
        missing.to_string(),
        "nope".to_string(),
    ] {
        let base = format!("/api/folders/{parent}/docs");
        let member = format!("{base}/{}", their_doc.id);
        let calls: Vec<(&str, String, Option<Value>)> = vec![
            ("GET", base.clone(), None),
            ("POST", base.clone(), Some(json!({ "title": "sneaky" }))),
            ("GET", member.clone(), None),
            ("PATCH", member.clone(), Some(json!({ "title": "sneaky" }))),
            ("PUT", member.clone(), Some(json!({ "title": "sneaky" }))),
            ("DELETE", member.clone(), None),
            ("POST", format!("{member}/approve"), None),
        ];
        for (method, uri, body) in calls {
            let (status, _) = send(&app, Some(&me), method, &uri, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
    }
    // A workspace requires sign-in even before loading its children.
    let (status, _) = send(
        &app,
        None,
        "GET",
        &format!("/api/folders/{}/docs", theirs.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Nothing under the hidden parent was written or changed.
    let still = state
        .repo()
        .fetch::<Doc>(their_doc.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((still.title.as_str(), still.approved), ("private", false));
    assert_eq!(state.repo().count::<Doc>().await.unwrap(), 1);
}

#[tokio::test]
async fn another_parents_child_is_a_404_through_a_visible_parent() {
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let a = folder(&state, "a", 1).await;
    let b = folder(&state, "b", 1).await;
    let in_b = doc(&state, &b, "in b", 1).await;
    let member = format!("/api/folders/{}/docs/{}", a.id, in_b.id);
    for (method, uri, body) in [
        ("GET", member.clone(), None),
        ("PATCH", member.clone(), Some(json!({ "title": "moved" }))),
        ("DELETE", member.clone(), None),
        ("POST", format!("{member}/approve"), None),
    ] {
        let (status, _) = send(&app, Some(&me), method, &uri, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    let still = state.repo().fetch::<Doc>(in_b.id).await.unwrap().unwrap();
    assert_eq!(
        (still.title.as_str(), still.folder_id, still.approved),
        ("in b", b.id, false)
    );
}

#[test]
fn a_flat_mount_of_a_parent_scoped_resource_is_refused() {
    let flat = std::panic::catch_unwind(|| JsonApi::new().resource::<Doc>("/api/docs"));
    let msg = flat
        .err()
        .and_then(|e| e.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    assert!(
        msg.contains("#[rush(parent)]") && msg.contains("folder_id"),
        "{msg}"
    );

    // ...and a placeholder on a resource with no parent key is refused the other way round.
    let bogus = std::panic::catch_unwind(|| {
        JsonApi::new().resource::<Folder>("/api/things/{thing_id}/folders")
    });
    let msg = bogus
        .err()
        .and_then(|e| e.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    assert!(msg.contains("no #[rush(parent)] column"), "{msg}");
}

#[tokio::test]
async fn openapi_documents_the_parent_path_parameter() {
    let doc = api().document(onrush_json::OpenApiInfo::default());
    let base = &doc["paths"]["/api/folders/{folder_id}/docs"];
    for (path, method) in [
        ("/api/folders/{folder_id}/docs", "post"),
        ("/api/folders/{folder_id}/docs", "get"),
        ("/api/folders/{folder_id}/docs/{id}", "get"),
        ("/api/folders/{folder_id}/docs/{id}", "delete"),
        ("/api/folders/{folder_id}/docs/{id}/approve", "post"),
    ] {
        let params = doc["paths"][path][method]["parameters"].as_array().unwrap();
        let first = &params[0];
        assert_eq!(first["name"], "folder_id", "{method} {path}");
        assert_eq!(first["in"], "path");
        assert_eq!(first["required"], true);
        assert_eq!(first["schema"]["format"], "uuid");
    }
    assert!(base.is_object());
    // The key is output-only: not in the create/update input schemas.
    assert!(
        doc["components"]["schemas"]["DocCreate"]["properties"]["folder_id"].is_null()
            || doc["components"]["schemas"]["DocCreate"]["properties"]["folder_id"]["readOnly"]
                == true
    );
}

// The child's own scope must not be what hides it: the doc is *mine* (writer 1) but its folder
// is not (owner 2), so only the parent read turns every route into a 404.
#[tokio::test]
async fn my_own_child_under_a_parent_i_cannot_read_is_a_404_on_every_route() {
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let theirs = folder(&state, "bob's", 2).await;
    let mine = doc(&state, &theirs, "mine", 1).await;
    let base = format!("/api/folders/{}/docs", theirs.id);
    let member = format!("{base}/{}", mine.id);
    for (method, uri, body) in [
        ("GET", base.clone(), None),
        ("POST", base.clone(), Some(json!({ "title": "sneaky" }))),
        ("GET", member.clone(), None),
        ("PATCH", member.clone(), Some(json!({ "title": "sneaky" }))),
        ("PUT", member.clone(), Some(json!({ "title": "sneaky" }))),
        ("DELETE", member.clone(), None),
        ("POST", format!("{member}/approve"), None),
    ] {
        let (status, _) = send(&app, Some(&me), method, &uri, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
    let still = state.repo().fetch::<Doc>(mine.id).await.unwrap().unwrap();
    assert_eq!((still.title.as_str(), still.approved), ("mine", false));
    assert_eq!(state.repo().count::<Doc>().await.unwrap(), 1);
}

// A parent's `#[policy(read)]` guards a plain child (public API: `AllowAll` at the edge).
#[tokio::test]
async fn a_parent_read_policy_guards_a_plain_child_on_every_route() {
    let state = state().await;
    let app = JsonApi::new()
        .resource::<Pin>("/api/boards/{board_id}/pins")
        .into_router()
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state.clone());
    let private = board(&state, false).await;
    let public = board(&state, true).await;
    let hidden = pin(&state, &private, "hidden").await;
    let open = pin(&state, &public, "open").await;
    let base = format!("/api/boards/{}/pins", private.id);
    let member = format!("{base}/{}", hidden.id);
    let me = auth(1);
    for who in [None, Some(&me)] {
        for (method, uri, body) in [
            ("GET", base.clone(), None),
            ("POST", base.clone(), Some(json!({ "note": "sneaky" }))),
            ("GET", member.clone(), None),
            ("PATCH", member.clone(), Some(json!({ "note": "sneaky" }))),
            ("DELETE", member.clone(), None),
            ("POST", format!("{member}/star"), None),
        ] {
            let (status, _) = send(&app, who, method, &uri, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
    }
    let still = state.repo().fetch::<Pin>(hidden.id).await.unwrap().unwrap();
    assert_eq!((still.note.as_str(), still.starred), ("hidden", false));
    assert_eq!(state.repo().count::<Pin>().await.unwrap(), 2);

    let (status, shown) = send(
        &app,
        Some(&me),
        "GET",
        &format!("/api/boards/{}/pins/{}", public.id, open.id),
        None,
    )
    .await;
    assert_eq!(
        (status, shown["note"].as_str()),
        (StatusCode::OK, Some("open"))
    );
    let (status, _) = send(
        &app,
        Some(&me),
        "GET",
        &format!("/api/boards/{}/pins/{}", public.id, hidden.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A list filter on the key cannot widen past the path's parent.
    let (status, listed) = send(
        &app,
        Some(&me),
        "GET",
        &format!(
            "/api/boards/{}/pins?filter[board_id]={}",
            public.id, private.id
        ),
        None,
    )
    .await;
    assert!(
        status != StatusCode::OK || listed["items"].as_array().unwrap().is_empty(),
        "{status} {listed}"
    );
    let owner = auth(2);
    let (status, _) = send(&app, Some(&owner), "GET", &member, None).await;
    assert_eq!(status, StatusCode::OK);
}

/// A router of `api` with the API pipeline and no edge `Policy`.
fn bare(api: JsonApi, state: &AppState) -> axum::Router {
    api.into_router()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state.clone())
}

// ADR 0020: a parent-scoped child that is not actor-aware is **read** under its parent's read
// rule with no edge `Policy`. No rule says who may write it, so every write and action stays
// deny-by-default: reading a public board must not let anyone (anonymous included) change its
// pins.
#[tokio::test]
async fn a_plain_child_is_read_under_its_parent_but_not_written_without_a_policy() {
    let state = state().await;
    let app = bare(
        JsonApi::new().resource::<Pin>("/api/boards/{board_id}/pins"),
        &state,
    );
    let private = board(&state, false).await;
    let public = board(&state, true).await;
    let hidden = pin(&state, &private, "hidden").await;
    let open = pin(&state, &public, "open").await;
    let me = auth(1);
    for who in [None, Some(&me)] {
        let (status, shown) = send(
            &app,
            who,
            "GET",
            &format!("/api/boards/{}/pins/{}", public.id, open.id),
            None,
        )
        .await;
        assert_eq!(
            (status, shown["note"].as_str()),
            (StatusCode::OK, Some("open"))
        );
        let (status, listed) = send(
            &app,
            who,
            "GET",
            &format!("/api/boards/{}/pins", public.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
        // A hidden parent is a `404` for a read.
        let (status, _) = send(
            &app,
            who,
            "GET",
            &format!("/api/boards/{}/pins/{}", private.id, hidden.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Every write is refused, on a readable parent too.
        let base = format!("/api/boards/{}/pins", public.id);
        let member = format!("{base}/{}", open.id);
        for (method, uri, body) in [
            ("POST", base.clone(), Some(json!({ "note": "sneaky" }))),
            ("PATCH", member.clone(), Some(json!({ "note": "sneaky" }))),
            ("PUT", member.clone(), Some(json!({ "note": "sneaky" }))),
            ("DELETE", member.clone(), None),
            ("POST", format!("{member}/star"), None),
        ] {
            let (status, _) = send(&app, who, method, &uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
    }
    // The owner of the board is refused too: the board's rules say nothing about its pins.
    let (status, _) = send(
        &app,
        Some(&auth(2)),
        "DELETE",
        &format!("/api/boards/{}/pins/{}", public.id, open.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let still = state.repo().fetch::<Pin>(open.id).await.unwrap().unwrap();
    assert_eq!((still.note.as_str(), still.starred), ("open", false));
    assert_eq!(state.repo().count::<Pin>().await.unwrap(), 2);
}

// The rule climbs the chain: a plain grandchild is read under its plain parent, which is read
// under the actor-aware root. A chain with no actor-aware link has no rule: denied.
#[tokio::test]
async fn a_plain_chain_follows_its_gated_root_and_an_ungated_chain_is_denied() {
    let state = state().await;
    let app = bare(
        JsonApi::new()
            .resource::<Tack>("/api/pins/{pin_id}/tacks")
            .resource::<Book>("/api/shelves/{shelf_id}/books"),
        &state,
    );
    let private = board(&state, false).await;
    let public = board(&state, true).await;
    let hidden = pin(&state, &private, "hidden").await;
    let open = pin(&state, &public, "open").await;
    for p in [&hidden, &open] {
        state
            .repo()
            .create_with::<Tack>(
                Changeset::new()
                    .put(Tack::COLOR, "red")
                    .put(Tack::PIN_ID, p.id),
            )
            .await
            .unwrap();
    }
    let (status, listed) = send(
        &app,
        None,
        "GET",
        &format!("/api/pins/{}/tacks", open.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
    let (status, _) = send(
        &app,
        None,
        "GET",
        &format!("/api/pins/{}/tacks", hidden.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        &app,
        None,
        "POST",
        &format!("/api/pins/{}/tacks", open.id),
        Some(json!({ "color": "blue" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let shelf = state
        .repo()
        .create_with::<Shelf>(Changeset::new().put(Shelf::LABEL, "s"))
        .await
        .unwrap();
    for (method, body) in [("GET", None), ("POST", Some(json!({ "title": "t" })))] {
        let (status, _) = send(
            &app,
            Some(&auth(1)),
            method,
            &format!("/api/shelves/{}/books", shelf.id),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method}");
    }
    assert_eq!(state.repo().count::<Tack>().await.unwrap(), 2);
    assert_eq!(state.repo().count::<Book>().await.unwrap(), 0);
}

// ---- zeroing (ADR 0004, section 6) on the nested routes ----

/// Serializes the tests that capture `onrush::secret_scrub` events (see `action_input.rs`).
static SECRET_CALLS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Default)]
struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

impl LogBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
    fn zeroed(&self) -> usize {
        self.text().matches("zeroed=1").count()
    }
}

#[tokio::test]
async fn the_nested_routes_zero_the_secret_on_success_and_on_error() {
    use tracing_subscriber::util::SubscriberInitExt;
    let _serial = SECRET_CALLS.lock().await;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .finish()
        .set_default();
    let state = state().await;
    let app = app(state.clone());
    let me = auth(1);
    let mine = folder(&state, "mine", 1).await;
    let d = doc(&state, &mine, "d", 1).await;
    let base = format!("/api/folders/{}/docs", mine.id);
    let secret = "correct-horse";

    // Member route: success, then a 422.
    let (s, body) = send(
        &app,
        Some(&me),
        "POST",
        &format!("{base}/{}/lock", d.id),
        Some(json!({ "phrase": secret })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(logs.zeroed(), 1, "{}", logs.text());
    let (s, _) = send(
        &app,
        Some(&me),
        "POST",
        &format!("{base}/{}/lock", d.id),
        Some(json!({ "phrase": "short" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(logs.zeroed(), 2, "{}", logs.text());

    // Bulk route: success, a 422, then a hidden parent (the call ends early).
    let (s, body) = send(
        &app,
        Some(&me),
        "POST",
        &format!("{base}/lock"),
        Some(json!({ "ids": [d.id.to_string()], "phrase": secret })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(logs.zeroed(), 3, "{}", logs.text());
    let (s, _) = send(
        &app,
        Some(&me),
        "POST",
        &format!("{base}/lock"),
        Some(json!({ "ids": [d.id.to_string()], "phrase": "short" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(logs.zeroed(), 4, "{}", logs.text());
    let theirs = folder(&state, "bob's", 2).await;
    let (s, _) = send(
        &app,
        Some(&me),
        "POST",
        &format!("/api/folders/{}/docs/lock", theirs.id),
        Some(json!({ "ids": [d.id.to_string()], "phrase": secret })),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(logs.zeroed(), 5, "{}", logs.text());
    assert!(!logs.text().contains(secret), "a secret reached the log");
}
