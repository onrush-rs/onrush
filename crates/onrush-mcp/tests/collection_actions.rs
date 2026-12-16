//! Collection actions (`#[action] fn draft() -> Result<Changeset<Self>>`, no receiver) through the MCP
//! CRUD bridge: one tool per action, `{resource}_{action}`, taking the declared arguments and
//! **no `id`** (a parent-scoped resource's tool names its parent). The call runs through the data
//! layer with the resolved actor, so the outcomes mirror `create`: anonymous is refused before the
//! body runs, a policy refusal is "forbidden", bad input is a keyed validation error, a hidden
//! parent is "not found". The tool is annotated as adding, never overwriting.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::Config;
use onrush_mcp::Mcp;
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

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_cc_memos"]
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

    /// Only the JSON edge projects this: no tool.
    #[action(edges(json))]
    fn json_only() -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Memo::TITLE, "j")
            .put(Memo::STATUS, "x"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_cc_folders"]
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
#[table = "mcp_cc_items"]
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

/// Not actor-aware: the edge policy is the only gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_cc_tickets"]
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
        id: Option<onrush_core::AnyId>,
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
        "mcp_cc_items",
        "mcp_cc_folders",
        "mcp_cc_memos",
        "mcp_cc_tickets",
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

fn app(state: AppState, policy: Option<onrush_web::authz::SharedPolicy>) -> Router {
    let router = Mcp::new("collection-actions")
        .resource::<Memo>()
        .resource::<Item>()
        .resource::<Ticket>()
        .routes("/mcp");
    match policy {
        Some(p) => router.layer(Extension(p)),
        None => router,
    }
    .with_state(state)
}

fn cookie_for(user_id: i64) -> String {
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, user_id.to_string());
    format!(
        "{}={}",
        onrush_web::session::cookie_name(false),
        s.sign(&Config::for_test().secret_key_base)
    )
}

async fn rpc(app: &Router, user: Option<i64>, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    if let Some(u) = user {
        req = req.header("cookie", cookie_for(u));
    }
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
}

async fn call(app: &Router, user: Option<i64>, name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    rpc(
        app,
        user,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }),
    )
    .await
}

async fn tools(app: &Router) -> Vec<Value> {
    let mut list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    list["params"]["_meta"] = onrush_mcp::request_meta();
    rpc(app, None, list).await["tools"]
        .as_array()
        .unwrap()
        .clone()
}

fn tool<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no tool `{name}`"))
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn the_tool_has_no_id_and_is_annotated_as_adding() {
    let (_db, st) = state().await;
    let tools = tools(&app(st, None)).await;
    let draft = tool(&tools, "memo_draft");
    assert_eq!(draft["description"], "Start a draft with just a title.");
    let schema = &draft["inputSchema"];
    assert_eq!(schema["required"], json!(["title"]));
    assert!(schema["properties"].get("id").is_none(), "{schema}");
    assert_eq!(schema["properties"]["title"]["maxLength"], 12);
    // Adds, never overwrites (like `create`), and is not idempotent.
    let ann = &draft["annotations"];
    assert_eq!(ann["readOnlyHint"], false, "{ann}");
    assert_eq!(ann["destructiveHint"], false, "{ann}");
    assert_eq!(ann["idempotentHint"], false, "{ann}");
    // `edges(json)` hides it from MCP.
    assert!(tools.iter().all(|t| t["name"] != "memo_json_only"));
    // A nested resource's tool names its parent, still no `id`.
    let start = tool(&tools, "item_start");
    assert_eq!(
        start["inputSchema"]["required"],
        json!(["folder_id", "title"])
    );
    assert!(start["inputSchema"]["properties"].get("id").is_none());
    // A member tool is unchanged in comparison: a collection action does not add `id`.
    assert!(
        tool(&tools, "memo_create")["inputSchema"]["properties"]
            .get("id")
            .is_none()
    );
}

#[tokio::test]
async fn calling_it_creates_and_refusals_mirror_create() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    // Creates: owner from the session, the body's readonly put, undeclared arguments dropped.
    let ok = call(
        &app,
        Some(1),
        "memo_draft",
        json!({ "title": "hello", "status": "forged", "owner_id": 9 }),
    )
    .await;
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(ok["structuredContent"]["status"], "draft", "{ok}");
    assert_eq!(ok["structuredContent"]["owner_id"], 1, "{ok}");
    assert_eq!(st.repo().count::<Memo>().await.unwrap(), 1);
    // Anonymous: refused, nothing created.
    let r = call(&app, None, "memo_draft", json!({ "title": "x" })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(st.repo().count::<Memo>().await.unwrap(), 1);
    // A policy refusal is forbidden (not "not found"), and the body never ran.
    let runs = STAFF_RUNS.load(Ordering::SeqCst);
    let r = call(&app, Some(2), "memo_staff", json!({ "title": "x" })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(!text(&r).contains("not found"), "{}", text(&r));
    assert_eq!(STAFF_RUNS.load(Ordering::SeqCst), runs);
    let r = call(&app, Some(1), "memo_staff", json!({ "title": "x" })).await;
    assert_eq!(r["isError"], false, "{r}");
    // Invalid input: keyed validation errors, nothing created.
    let before = st.repo().count::<Memo>().await.unwrap();
    for args in [json!({}), json!({ "title": "far too long a title" })] {
        let r = call(&app, Some(1), "memo_draft", args).await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(r["structuredContent"]["errors"]["title"].is_array(), "{r}");
    }
    assert_eq!(st.repo().count::<Memo>().await.unwrap(), before);
}

#[tokio::test]
async fn nested_calls_read_the_parent_first_and_stamp_it() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let mine = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "mine")
                .put(Folder::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let theirs = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "theirs")
                .put(Folder::OWNER_ID, 2i64),
        )
        .await
        .unwrap();
    let ok = call(
        &app,
        Some(1),
        "item_start",
        json!({ "folder_id": mine.id.to_string(), "title": "one" }),
    )
    .await;
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(ok["structuredContent"]["folder_id"], mine.id.to_string());
    // A hidden parent: "not found", nothing created. (The parent key is the argument: there is no
    // way to name another parent from the body, so there is nothing to forge.)
    let r = call(
        &app,
        Some(1),
        "item_start",
        json!({ "folder_id": theirs.id.to_string(), "title": "two" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("not found"), "{}", text(&r));
    assert_eq!(st.repo().count::<Item>().await.unwrap(), 1);
    // Missing parent argument is refused.
    let r = call(&app, Some(1), "item_start", json!({ "title": "x" })).await;
    assert_eq!(r["isError"], true, "{r}");
    // Invalid input under a visible parent: keyed error.
    let r = call(
        &app,
        Some(1),
        "item_start",
        json!({ "folder_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r["structuredContent"]["errors"]["title"].is_array(), "{r}");
}

#[tokio::test]
async fn an_edge_policy_is_asked_custom_name_with_no_id() {
    let (_db, st) = state().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let with = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let r = call(&with, Some(1), "memo_draft", json!({ "title": "x" })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(*seen.lock().unwrap(), vec!["Memo:Custom(\"draft\"):false"]);
    // Not actor-aware: deny-by-default without a policy, the gate with one.
    let bare = app(st.clone(), None);
    let r = call(&bare, None, "ticket_open", json!({})).await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(st.repo().count::<Ticket>().await.unwrap(), 0);
    let open = app(st.clone(), Some(shared(AllowAll)));
    let r = call(&open, None, "ticket_open", json!({})).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["title"], "opened");
}

/// ADR 0020: a nested collection action reads its parent key from the context.
#[tokio::test]
async fn a_nested_collection_action_reads_its_parent_id() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let mine = st
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, "mine")
                .put(Folder::OWNER_ID, 1i64),
        )
        .await
        .unwrap();
    let ok = call(
        &app,
        Some(1),
        "item_tagged",
        json!({ "folder_id": mine.id.to_string() }),
    )
    .await;
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(
        ok["structuredContent"]["title"],
        format!("in-{}", &mine.id.to_string()[..8])
    );
}
