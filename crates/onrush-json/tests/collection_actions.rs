//! Collection actions (`#[action] fn draft() -> Result<Changeset<Self>>`, no receiver) projected by
//! the JSON edge: `POST {base}/{name}` answers `201` with the created record and a `Location`,
//! through the data layer (`Actions::run_as`), so the outcomes mirror `create`: anonymous is
//! `401`, a policy refusal `403` (the body never ran), bad input `422`, a hidden parent `404`.
//! An installed edge `Policy` is asked `Custom(name)` with `id: None`. OpenAPI and `/schema`
//! describe the same routes.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Access, ActionContext, Actor, Changeset, Repo, Resource, Result, actions, toasty,
};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AllowAll, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

static STAFF_RUNS: AtomicUsize = AtomicUsize::new(0);

/// An owner-scoped memo.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_cc_memos"]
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

#[actions]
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

    #[policy(action = staff)]
    fn only_staff(actor: &Actor) -> Access {
        (actor.user_id_as::<i64>() == Some(1)).into()
    }

    /// Only MCP projects this.
    #[action(edges(mcp))]
    fn mcp_only() -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Memo::TITLE, "m")
            .put(Memo::STATUS, "x"))
    }

    /// Present so the CRUD operation ids are in play: dedupe is by the shared id table.
    #[action]
    fn list_0() -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Memo::TITLE, "l")
            .put(Memo::STATUS, "x"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_cc_folders"]
struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    items: onrush_orm::HasMany<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_cc_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
    #[rush(parent)]
    #[index]
    folder_id: Uuid,
    #[rush(actor)]
    writer_id: i64,
    #[belongs_to(key = folder_id, references = id)]
    folder: onrush_orm::BelongsTo<Folder>,
}

#[actions]
impl Item {
    /// Start an item.
    #[action(args(Item::TITLE))]
    fn start() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Name the item after its folder: the action learns the parent from `ctx` (ADR 0020).
    #[action]
    async fn tagged(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let folder = ctx.parent_id::<Folder>()?;
        Ok(Changeset::new().put(Item::TITLE, format!("in-{}", &folder.to_string()[..8])))
    }
}

/// No actor column: the edge policy is the only gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_cc_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[actions]
impl Ticket {
    /// Open a ticket.
    #[action]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::TITLE, "opened"))
    }
}

struct Recording(Arc<Mutex<Vec<String>>>);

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
        Ok(())
    }
}

/// Serializes the tests when they share one PostgreSQL database.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// In-memory SQLite, or `TEST_DATABASE_URL` (PostgreSQL, the CI lane): fresh tables either way,
/// one test at a time while the guard lives.
async fn state() -> (tokio::sync::MutexGuard<'static, ()>, AppState) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Memo>()
        .register::<Folder>()
        .register::<Item>()
        .register::<Ticket>()
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("could not connect to {url}: {e}"));
    // Children before their parent.
    for table in [
        "json_cc_items",
        "json_cc_folders",
        "json_cc_memos",
        "json_cc_tickets",
    ] {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
            .exec(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("drop {table}: {e}"));
    }
    repo.sync_schema().await.unwrap();
    (
        guard,
        AppState::new(&Config::for_test(), repo, PubSub::new()),
    )
}

fn api() -> JsonApi {
    JsonApi::new()
        .resource::<Memo>("/api/memos")
        .resource::<Folder>("/api/folders")
        .resource::<Item>("/api/folders/{folder_id}/items")
        .resource::<Ticket>("/api/tickets")
}

fn app(state: AppState, policy: Option<onrush_web::authz::SharedPolicy>) -> axum::Router {
    let router = api().into_router();
    let router = match policy {
        Some(p) => router.layer(axum::Extension(p)),
        None => router,
    };
    router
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

struct Reply {
    status: StatusCode,
    location: Option<String>,
    body: Value,
}

async fn send_raw(
    app: &axum::Router,
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("cookie", &who.0).header("X-CSRF-Token", &who.1);
    }
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Reply {
        status,
        location,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn post(
    app: &axum::Router,
    who: Option<&(String, String)>,
    uri: &str,
    body: Option<Value>,
) -> Reply {
    let (ct, bytes) = match body {
        Some(b) => (Some("application/json"), serde_json::to_vec(&b).unwrap()),
        None => (None, Vec::new()),
    };
    send_raw(app, who, "POST", uri, ct, bytes).await
}

#[tokio::test]
async fn a_collection_action_creates_with_201_and_a_location() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let me = auth(1);
    // The body's `status` and `owner_id` are not declared arguments: dropped.
    let r = post(
        &app,
        Some(&me),
        "/api/memos/draft",
        Some(json!({ "title": "hello", "status": "forged", "owner_id": 99 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.body["title"], "hello");
    assert_eq!(
        r.body["status"], "draft",
        "the body's put, not the argument"
    );
    assert_eq!(r.body["owner_id"], 1, "stamped from the session actor");
    let id = r.body["id"].as_str().unwrap();
    assert_eq!(
        r.location.as_deref(),
        Some(format!("/api/memos/{id}").as_str())
    );
    // The Location points at a record `show` serves.
    let shown = send_raw(
        &app,
        Some(&me),
        "GET",
        r.location.as_deref().unwrap(),
        None,
        vec![],
    )
    .await;
    assert_eq!(shown.status, StatusCode::OK);
    // A GET on the action path is a 405 (the path is a static segment beside `{id}`).
    let get = send_raw(&app, Some(&me), "GET", "/api/memos/draft", None, vec![]).await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn refusals_mirror_create_and_run_no_body() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    // 401: anonymous on an owner resource.
    let anon = post(
        &app,
        None,
        "/api/memos/draft",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{}", anon.body);
    // 403: the action's own policy; the body never ran.
    let runs = STAFF_RUNS.load(Ordering::SeqCst);
    let denied = post(
        &app,
        Some(&auth(2)),
        "/api/memos/staff",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    assert_eq!(STAFF_RUNS.load(Ordering::SeqCst), runs);
    let ok = post(
        &app,
        Some(&auth(1)),
        "/api/memos/staff",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.body);
    assert_eq!(STAFF_RUNS.load(Ordering::SeqCst), runs + 1);
    // 422: a missing and an over-long argument, with `create`'s envelope.
    for body in [json!({}), json!({ "title": "far too long a title" })] {
        let r = post(&app, Some(&auth(1)), "/api/memos/draft", Some(body)).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
        assert!(r.body.to_string().contains("title"), "{}", r.body);
    }
    // 415: a non-JSON body is what a cross-site form can send without a preflight.
    let r = send_raw(
        &app,
        Some(&auth(1)),
        "POST",
        "/api/memos/draft",
        Some("text/plain"),
        b"title=x".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // An action that leaves out `json` has no route (the path falls to `{id}`: no POST there).
    let r = post(&app, Some(&auth(1)), "/api/memos/mcp_only", Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn nested_collection_actions_stamp_the_parent_and_hide_a_hidden_one() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let folder = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "mine")
                .put(Folder::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let other = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "other")
                .put(Folder::OWNER_ID, 2i64),
        )
        .await
        .unwrap();
    let base = format!("/api/folders/{}/items", folder.id);
    // A forged parent key in the body is dropped: the path decides.
    let r = post(
        &app,
        Some(&auth(1)),
        &format!("{base}/start"),
        Some(json!({ "title": "one", "folder_id": other.id.to_string() })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.body["folder_id"], folder.id.to_string());
    let id = r.body["id"].as_str().unwrap();
    assert_eq!(r.location, Some(format!("{base}/{id}")));
    // Another user's folder is hidden: 404 before anything is created.
    let r = post(
        &app,
        Some(&auth(1)),
        &format!("/api/folders/{}/items/start", other.id),
        Some(json!({ "title": "two" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(st.repo().count::<Item>().await.unwrap(), 1);
    // Invalid input under a visible parent is 422; anonymous is 401 (the parent read refuses).
    let r = post(
        &app,
        Some(&auth(1)),
        &format!("{base}/start"),
        Some(json!({})),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let r = post(
        &app,
        None,
        &format!("{base}/start"),
        Some(json!({ "title": "x" })),
    )
    .await;
    assert!(
        matches!(r.status, StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND),
        "{}",
        r.status
    );
}

/// ADR 0020: a nested collection action reads its parent key from the context.
#[tokio::test]
async fn a_nested_collection_action_reads_its_parent_id() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let folder = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "mine")
                .put(Folder::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let r = post(
        &app,
        Some(&auth(1)),
        &format!("/api/folders/{}/items/tagged", folder.id),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(
        r.body["title"],
        format!("in-{}", &folder.id.to_string()[..8])
    );
}

#[tokio::test]
async fn an_edge_policy_is_asked_custom_name_with_no_id() {
    let (_db, st) = state().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recording = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let r = post(
        &recording,
        Some(&auth(1)),
        "/api/memos/draft",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(*seen.lock().unwrap(), vec!["Memo:Custom(\"draft\"):false"]);

    // A resource that is not actor-aware: deny-by-default without a policy, the gate with one.
    let bare = app(st.clone(), None);
    let r = post(&bare, None, "/api/tickets/open", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(st.repo().count::<Ticket>().await.unwrap(), 0);
    let open = app(st.clone(), Some(shared(AllowAll)));
    let r = post(&open, None, "/api/tickets/open", None).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(r.body["title"], "opened");
}

#[tokio::test]
async fn openapi_and_schema_describe_the_collection_action() {
    let doc = api().document(OpenApiInfo::default());
    let op = &doc["paths"]["/api/memos/draft"]["post"];
    assert!(op.is_object(), "{doc}");
    assert_eq!(op["operationId"], "memo_draft");
    assert!(
        op.get("parameters").is_none(),
        "a collection action has no `id` parameter: {op}"
    );
    assert_eq!(
        op["requestBody"]["content"]["application/json"]["schema"]["required"],
        json!(["title"])
    );
    let responses = op["responses"].as_object().unwrap();
    for code in ["201", "401", "403", "422"] {
        assert!(responses.contains_key(code), "{code} in {op}");
    }
    assert!(
        responses["201"]["headers"]["Location"].is_object(),
        "{responses:?}"
    );
    // Not projected to JSON: absent. The id table stays unique (an action named like a CRUD
    // id is deduped).
    assert!(doc["paths"]["/api/memos/mcp_only"].is_null());
    let mut ids = Vec::new();
    for (_, item) in doc["paths"].as_object().unwrap() {
        for (_, op) in item.as_object().unwrap() {
            ids.push(op["operationId"].as_str().unwrap().to_string());
        }
    }
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), unique.len(), "operation ids repeat: {ids:?}");
    // Nested: the parent placeholder is a path parameter, and a 404 is documented.
    let nested = &doc["paths"]["/api/folders/{folder_id}/items/start"]["post"];
    assert_eq!(nested["parameters"][0]["name"], "folder_id");
    assert!(nested["responses"]["404"].is_object());

    // `GET /schema` lists it as a non-member, typed action with its argument.
    let (_db, st) = state().await;
    let app = app(st, None);
    let schema = send_raw(&app, None, "GET", "/api/memos/schema", None, vec![]).await;
    let draft = schema.body["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "draft")
        .expect("draft is listed");
    assert_eq!(draft["member"], false);
    assert_eq!(draft["args"][0]["name"], "title");
    assert!(
        !schema.body["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == "mcp_only")
    );
}

/// The parent key in `Location` is the stored, canonical one, whatever spelling of the uuid the
/// client put in the path (`Uuid::from_str` also takes uppercase, simple and `urn:` forms).
#[tokio::test]
async fn the_nested_location_spells_the_parent_key_canonically() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let folder = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "mine")
                .put(Folder::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    for spelled in [
        folder.id.to_string().to_uppercase(),
        folder.id.simple().to_string(),
        format!("urn:uuid:{}", folder.id),
    ] {
        let r = post(
            &app,
            Some(&auth(1)),
            &format!("/api/folders/{spelled}/items/start"),
            Some(json!({ "title": "one" })),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "{spelled}: {}", r.body);
        let id = r.body["id"].as_str().unwrap();
        assert_eq!(
            r.location,
            Some(format!("/api/folders/{}/items/{id}", folder.id)),
            "{spelled}"
        );
    }
}
