//! `#[action(many)]` projected by the JSON edge: `POST {base}/{name}` with `{"ids": [..], ..args}`
//! runs the member action over the ids, all or nothing, through the data layer, and answers
//! `{"items": [..]}` in the order the ids were given. Opt-in: an action without `many` has no
//! bulk route. An installed edge `Policy` is asked `Custom(name)` once per distinct id.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AllowAll, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

fn hook(cs: Changeset<Memo>) -> Changeset<Memo> {
    if cs.get(Memo::STATUS).as_deref() == Some("published")
        && cs.get(Memo::TITLE).as_deref() == Some("banned")
    {
        return cs.add_error(Memo::TITLE, "is banned from publishing");
    }
    cs
}

/// An owner-scoped memo.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
#[table = "json_rm_memos"]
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
    /// Publish a memo.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "published"))
    }

    /// Rename memos.
    #[action(args(Memo::TITLE), many)]
    fn rename(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "renamed"))
    }

    /// Refused for a memo titled `locked`.
    #[action(many)]
    fn seal(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "sealed"))
    }

    #[policy(action = seal)]
    fn not_locked(_actor: &Actor, memo: &Memo) -> Access {
        (memo.title != "locked").into()
    }

    /// Not opted in to the bulk form.
    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "touched"))
    }

    /// `many`, but only MCP projects it: no JSON route.
    #[action(many, edges(mcp))]
    fn mcp_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "x"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_rm_folders"]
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
#[table = "json_rm_items"]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
    #[rush(readonly)]
    done: bool,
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
    /// Check an item off.
    #[action(many)]
    fn check_off(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::DONE, true))
    }
}

/// No actor column: the edge policy is the only gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_rm_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    closed: bool,
}

#[actions]
impl Ticket {
    /// Close tickets.
    #[action(many)]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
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

/// Refuses every id of one memo.
struct DenyOne(AnyId);

#[async_trait::async_trait]
impl Policy for DenyOne {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        _action: Action,
        id: Option<AnyId>,
    ) -> Result<()> {
        if id == Some(self.0) {
            return Err(onrush_core::Error::forbidden(
                "the edge policy refuses this id",
            ));
        }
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
        "json_rm_items",
        "json_rm_folders",
        "json_rm_memos",
        "json_rm_tickets",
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
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Reply {
        status,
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

async fn memo(st: &AppState, owner: i64, title: &str) -> Memo {
    st.repo()
        .create_with::<Memo>(
            Changeset::new()
                .put(Memo::TITLE, title)
                .put(Memo::OWNER_ID, owner),
        )
        .await
        .unwrap()
}

async fn status_of(st: &AppState, m: &Memo) -> String {
    st.repo().fetch::<Memo>(m.id).await.unwrap().unwrap().status
}

fn ids(memos: &[&Memo]) -> Value {
    json!(memos.iter().map(|m| m.id.to_string()).collect::<Vec<_>>())
}

#[tokio::test]
async fn the_bulk_form_runs_every_id_and_answers_items_in_order() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let me = auth(1);
    let (a, b, c) = (
        memo(&st, 1, "a").await,
        memo(&st, 1, "b").await,
        memo(&st, 1, "c").await,
    );
    let r = post(
        &app,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": ids(&[&c, &a, &b]) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let items = r.body["items"].as_array().unwrap();
    let got: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!(got, [c.id.to_string(), a.id.to_string(), b.id.to_string()]);
    assert!(items.iter().all(|i| i["status"] == "published"));
    // The single action route still works beside it.
    let one = post(
        &app,
        Some(&me),
        &format!("/api/memos/{}/publish", a.id),
        None,
    )
    .await;
    assert_eq!(one.status, StatusCode::OK);
    // Arguments apply to every id; undeclared keys are dropped.
    let r = post(
        &app,
        Some(&me),
        "/api/memos/rename",
        Some(json!({ "ids": ids(&[&a, &b]), "title": "new", "status": "forged", "owner_id": 9 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        r.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["title"] == "new" && i["status"] == "renamed" && i["owner_id"] == 1)
    );
    // Duplicates run once; an empty list is `{"items": []}`.
    let r = post(
        &app,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": [a.id.to_string(), a.id.to_string()] })),
    )
    .await;
    assert_eq!(r.body["items"].as_array().unwrap().len(), 1, "{}", r.body);
    let r = post(
        &app,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": [] })),
    )
    .await;
    assert_eq!((r.status, r.body), (StatusCode::OK, json!({ "items": [] })));
}

#[tokio::test]
async fn one_foreign_id_is_a_404_and_nothing_changes() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let (mine, theirs) = (memo(&st, 1, "mine").await, memo(&st, 2, "theirs").await);
    let r = post(
        &app,
        Some(&auth(1)),
        "/api/memos/publish",
        Some(json!({ "ids": ids(&[&mine, &theirs]) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(status_of(&st, &mine).await, "");
    assert_eq!(status_of(&st, &theirs).await, "");
    // A missing id is the same 404.
    let r = post(
        &app,
        Some(&auth(1)),
        "/api/memos/publish",
        Some(json!({ "ids": [mine.id.to_string(), Uuid::new_v4().to_string()] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(status_of(&st, &mine).await, "");
}

#[tokio::test]
async fn a_policy_refusal_is_a_403_and_a_validation_failure_a_422_naming_the_id() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let me = auth(1);
    let (fine, locked) = (memo(&st, 1, "fine").await, memo(&st, 1, "locked").await);
    let r = post(
        &app,
        Some(&me),
        "/api/memos/seal",
        Some(json!({ "ids": ids(&[&fine, &locked]) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(status_of(&st, &fine).await, "");
    assert_eq!(status_of(&st, &locked).await, "");

    let banned = memo(&st, 1, "banned").await;
    let r = post(
        &app,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": ids(&[&fine, &banned]) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        r.body.to_string().contains(&banned.id.to_string()),
        "names the id: {}",
        r.body
    );
    assert_eq!(status_of(&st, &fine).await, "", "rolled back");
    // A bad argument is a 422 before any id is touched.
    let r = post(
        &app,
        Some(&me),
        "/api/memos/rename",
        Some(json!({ "ids": ids(&[&fine]), "title": "far too long a title" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
}

#[tokio::test]
async fn the_cap_and_malformed_bodies_are_400_and_415() {
    let (_db, st) = state().await;
    let plain = app(st.clone(), None);
    let me = auth(1);
    let m = memo(&st, 1, "m").await;
    let over: Vec<String> = (0..101).map(|_| Uuid::new_v4().to_string()).collect();
    let r = post(
        &plain,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": over })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(r.body.to_string().contains("100"), "{}", r.body);
    // The cap is checked before the edge policy is asked about any id.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recording = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let over: Vec<String> = (0..101).map(|_| Uuid::new_v4().to_string()).collect();
    let r = post(
        &recording,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": over })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        seen.lock().unwrap().is_empty(),
        "no policy call for an over-cap request"
    );
    // 100 passes the cap (unknown ids are then a 404).
    let at: Vec<String> = (0..100).map(|_| Uuid::new_v4().to_string()).collect();
    let r = post(
        &plain,
        Some(&me),
        "/api/memos/publish",
        Some(json!({ "ids": at })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    for body in [
        json!({}),
        json!({ "ids": "nope" }),
        json!({ "ids": ["not-a-uuid"] }),
        json!({ "ids": [7] }),
        json!([m.id.to_string()]),
    ] {
        let r = post(&plain, Some(&me), "/api/memos/publish", Some(body.clone())).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
    }
    let r = post(&plain, Some(&me), "/api/memos/publish", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = send_raw(
        &plain,
        Some(&me),
        "POST",
        "/api/memos/publish",
        Some("text/plain"),
        format!("ids={}", m.id).into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(status_of(&st, &m).await, "");
    // Anonymous on an owner resource is refused like a single run.
    let anon = post(
        &plain,
        None,
        "/api/memos/publish",
        Some(json!({ "ids": [m.id.to_string()] })),
    )
    .await;
    let single = post(&plain, None, &format!("/api/memos/{}/publish", m.id), None).await;
    assert_eq!(anon.status, single.status);
    assert_ne!(anon.status, StatusCode::OK);
}

#[tokio::test]
async fn without_many_the_edge_has_no_bulk_route() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let me = auth(1);
    let m = memo(&st, 1, "m").await;
    // `touch` is a member action without `many`; `mcp_only` leaves out `json`.
    for name in ["touch", "mcp_only"] {
        let r = post(
            &app,
            Some(&me),
            &format!("/api/memos/{name}"),
            Some(json!({ "ids": [m.id.to_string()] })),
        )
        .await;
        assert!(
            matches!(
                r.status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{name}: {}",
            r.status
        );
    }
    assert_eq!(status_of(&st, &m).await, "");
    // The single route of `touch` is still there.
    let r = post(&app, Some(&me), &format!("/api/memos/{}/touch", m.id), None).await;
    assert_eq!(r.status, StatusCode::OK);
    // And the documents do not list the bulk form.
    let doc = api().document(OpenApiInfo::default());
    assert!(doc["paths"]["/api/memos/touch"].is_null());
    assert!(doc["paths"]["/api/memos/mcp_only"].is_null());
}

#[tokio::test]
async fn the_edge_policy_is_asked_per_distinct_id_with_the_id() {
    let (_db, st) = state().await;
    let (a, b) = (memo(&st, 1, "a").await, memo(&st, 1, "b").await);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recording = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let r = post(
        &recording,
        Some(&auth(1)),
        "/api/memos/publish",
        Some(json!({ "ids": [a.id.to_string(), b.id.to_string(), a.id.to_string()] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Memo:Custom(\"publish\"):true"; 2],
        "once per distinct id, never as a collection action"
    );
    // One refused id refuses the call and runs nothing.
    let (c, d) = (memo(&st, 1, "c").await, memo(&st, 1, "d").await);
    let deny = app(st.clone(), Some(shared(DenyOne(AnyId::from(d.id)))));
    let r = post(
        &deny,
        Some(&auth(1)),
        "/api/memos/publish",
        Some(json!({ "ids": ids(&[&c, &d]) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(status_of(&st, &c).await, "");
    assert_eq!(status_of(&st, &d).await, "");

    // A resource that is not actor-aware: deny-by-default without a policy, the gate with one.
    let t = st
        .repo()
        .create_with::<Ticket>(Changeset::new().put(Ticket::TITLE, "t"))
        .await
        .unwrap();
    let body = json!({ "ids": [t.id.to_string()] });
    let bare = app(st.clone(), None);
    let r = post(&bare, None, "/api/tickets/close", Some(body.clone())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Deny-by-default holds for an empty set too: nothing to ask per id is not an allow.
    let r = post(
        &bare,
        None,
        "/api/tickets/close",
        Some(json!({ "ids": [] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(
        !st.repo()
            .fetch::<Ticket>(t.id)
            .await
            .unwrap()
            .unwrap()
            .closed
    );
    let open = app(st.clone(), Some(shared(AllowAll)));
    let r = post(&open, None, "/api/tickets/close", Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["items"][0]["closed"], true);
    let r = post(
        &open,
        None,
        "/api/tickets/close",
        Some(json!({ "ids": [] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["items"], json!([]));
}

#[tokio::test]
async fn nested_bulk_runs_under_the_parent() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let mk = |owner: i64, name: &'static str| {
        let st = st.clone();
        async move {
            st.repo()
                .create_with::<Folder>(
                    Changeset::new()
                        .put(Folder::NAME, name)
                        .put(Folder::OWNER_ID, owner),
                )
                .await
                .unwrap()
        }
    };
    let (mine, other, foreign) = (
        mk(1, "mine").await,
        mk(1, "other").await,
        mk(2, "foreign").await,
    );
    let item = |folder: &Folder, title: &'static str| {
        let st = st.clone();
        let folder_id = folder.id;
        async move {
            st.repo()
                .create_with::<Item>(
                    Changeset::new()
                        .put(Item::TITLE, title)
                        .put(Item::FOLDER_ID, folder_id)
                        .put(Item::WRITER_ID, 1i64),
                )
                .await
                .unwrap()
        }
    };
    let (i1, i2, stray) = (
        item(&mine, "i1").await,
        item(&mine, "i2").await,
        item(&other, "stray").await,
    );
    let done = |i: &Item| {
        let (st, id) = (st.clone(), i.id);
        async move { st.repo().fetch::<Item>(id).await.unwrap().unwrap().done }
    };
    let base = format!("/api/folders/{}/items/check_off", mine.id);
    // Another parent's child among the ids is a 404 and nothing changes.
    let r = post(
        &app,
        Some(&auth(1)),
        &base,
        Some(json!({ "ids": [i1.id.to_string(), stray.id.to_string()] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert!(!done(&i1).await && !done(&stray).await);
    // Its own children run.
    let r = post(
        &app,
        Some(&auth(1)),
        &base,
        Some(json!({ "ids": [i2.id.to_string(), i1.id.to_string()] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["items"][0]["id"], i2.id.to_string());
    assert!(done(&i1).await && done(&i2).await && !done(&stray).await);
    // A hidden parent is a 404 before any id is looked at.
    let r = post(
        &app,
        Some(&auth(1)),
        &format!("/api/folders/{}/items/check_off", foreign.id),
        Some(json!({ "ids": [i1.id.to_string()] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
}

#[tokio::test]
async fn openapi_and_schema_describe_the_bulk_form() {
    let doc = api().document(OpenApiInfo::default());
    let op = &doc["paths"]["/api/memos/rename"]["post"];
    assert!(op.is_object(), "{doc}");
    assert_eq!(op["operationId"], "memo_rename_many");
    assert!(
        op.get("parameters").is_none(),
        "ids travel in the body: {op}"
    );
    let body = &op["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(body["required"], json!(["ids", "title"]));
    assert_eq!(body["properties"]["ids"]["type"], "array");
    assert_eq!(body["properties"]["ids"]["maxItems"], 100);
    assert_eq!(body["properties"]["ids"]["items"]["format"], "uuid");
    let responses = op["responses"].as_object().unwrap();
    for code in ["200", "400", "403", "404", "422"] {
        assert!(responses.contains_key(code), "{code} in {op}");
    }
    assert!(
        responses["200"]["content"]["application/json"]["schema"]["properties"]["items"]
            .is_object()
    );
    // The single operation keeps its id and its `id` parameter.
    assert_eq!(
        doc["paths"]["/api/memos/{id}/rename"]["post"]["operationId"],
        "memo_rename"
    );
    // Nested: the parent placeholder is a path parameter.
    let nested = &doc["paths"]["/api/folders/{folder_id}/items/check_off"]["post"];
    assert_eq!(nested["parameters"][0]["name"], "folder_id");
    // Operation ids stay unique.
    let mut all = Vec::new();
    for (_, item) in doc["paths"].as_object().unwrap() {
        for (_, op) in item.as_object().unwrap() {
            all.push(op["operationId"].as_str().unwrap().to_string());
        }
    }
    let mut unique = all.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(all.len(), unique.len(), "{all:?}");

    let (_db, st) = state().await;
    let app = app(st, None);
    let schema = send_raw(&app, None, "GET", "/api/memos/schema", None, vec![]).await;
    let many = |name: &str| {
        schema.body["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .map(|a| a["many"] == true)
    };
    assert_eq!(many("publish"), Some(true));
    assert_eq!(many("touch"), Some(false));
}

/// Ids are compared as parsed keys, not as text: every spelling `Uuid` accepts (upper case,
/// `urn:uuid:`, braced, simple) is the same id, so it runs once and the policy is asked once.
/// One malformed entry among valid ones is a `400` that runs none of them.
#[tokio::test]
async fn uuid_spellings_are_one_id_and_a_mixed_list_is_all_or_nothing() {
    let (_db, st) = state().await;
    let a = memo(&st, 1, "a").await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recording = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let lower = a.id.to_string();
    let spellings = json!([
        lower,
        lower.to_uppercase(),
        format!("urn:uuid:{lower}"),
        format!("{{{lower}}}"),
        a.id.simple().to_string(),
    ]);
    let r = post(
        &recording,
        Some(&auth(1)),
        "/api/memos/publish",
        Some(json!({ "ids": spellings })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["items"].as_array().unwrap().len(), 1, "{}", r.body);
    assert_eq!(
        r.body["items"][0]["id"],
        json!(lower),
        "the canonical spelling back"
    );
    assert_eq!(seen.lock().unwrap().len(), 1, "the policy is asked once");

    let b = memo(&st, 1, "b").await;
    let r = post(
        &recording,
        Some(&auth(1)),
        "/api/memos/rename",
        Some(json!({ "ids": [b.id.to_string(), "nope", a.id.to_string()], "title": "x" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(r.body.to_string().contains("ids[1]"), "{}", r.body);
    assert_eq!(status_of(&st, &b).await, "");
    assert_eq!(status_of(&st, &a).await, "published");
}

/// Nested too: the edge policy is asked once per distinct id, with the id, before anything
/// runs, and one refused id refuses the call.
#[tokio::test]
async fn nested_bulk_asks_the_edge_policy_per_distinct_id() {
    let (_db, st) = state().await;
    let folder = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "f")
                .put(Folder::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let mut items = Vec::new();
    for title in ["i1", "i2"] {
        items.push(
            st.repo()
                .create_with::<Item>(
                    Changeset::new()
                        .put(Item::TITLE, title)
                        .put(Item::FOLDER_ID, folder.id)
                        .put(Item::WRITER_ID, 1i64),
                )
                .await
                .unwrap(),
        );
    }
    let done = |i: &Item| {
        let (st, id) = (st.clone(), i.id);
        async move { st.repo().fetch::<Item>(id).await.unwrap().unwrap().done }
    };
    let url = format!("/api/folders/{}/items/check_off", folder.id);
    let (i1, i2) = (items[0].id.to_string(), items[1].id.to_string());
    let deny = app(st.clone(), Some(shared(DenyOne(AnyId::from(items[1].id)))));
    let r = post(
        &deny,
        Some(&auth(1)),
        &url,
        Some(json!({ "ids": [i1, i2] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(!done(&items[0]).await && !done(&items[1]).await);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recording = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let r = post(
        &recording,
        Some(&auth(1)),
        &url,
        Some(json!({ "ids": [i1, i2, i1] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Item:Custom(\"check_off\"):true"; 2]
    );
}
