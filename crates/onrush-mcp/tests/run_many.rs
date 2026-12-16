//! `#[action(many)]` through the MCP CRUD bridge: a second tool, `{resource}_{action}_many`,
//! taking `ids: [..]` (and a nested resource's parent) plus the action's arguments, annotated like
//! the member tool. The call runs through the data layer with the resolved actor, all or nothing.
//! Opt-in: an action without `many` has no `_many` tool. An installed edge `Policy` is asked
//! `Custom(name)` once per distinct id.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::Config;
use onrush_mcp::Mcp;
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

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
#[table = "mcp_rm_memos"]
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

    /// `many`, but only the JSON edge projects it: no tool at all.
    #[action(many, edges(json))]
    fn json_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::STATUS, "x"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_rm_folders"]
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
#[table = "mcp_rm_items"]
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

/// Not actor-aware: the edge policy is the only gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_rm_tickets"]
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
        "mcp_rm_items",
        "mcp_rm_folders",
        "mcp_rm_memos",
        "mcp_rm_tickets",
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
    let router = Mcp::new("run-many")
        .resource::<Memo>()
        .resource::<Item>()
        .resource::<Folder>()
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
async fn only_a_many_action_has_a_bulk_tool_annotated_like_the_member_tool() {
    let (_db, st) = state().await;
    let tools = tools(&app(st, None)).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for want in [
        "memo_publish_many",
        "memo_rename_many",
        "memo_seal_many",
        "item_check_off_many",
        "ticket_close_many",
    ] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    // Opt-in: `touch` has its member tool and no bulk one; an action that leaves out `mcp` has neither.
    assert!(names.contains(&"memo_touch"));
    assert!(!names.contains(&"memo_touch_many"), "{names:?}");
    assert!(
        !names.iter().any(|n| n.starts_with("memo_json_only")),
        "{names:?}"
    );

    let bulk = tool(&tools, "memo_rename_many");
    let schema = &bulk["inputSchema"];
    assert_eq!(schema["required"], json!(["ids", "title"]));
    assert_eq!(schema["properties"]["ids"]["type"], "array");
    assert_eq!(schema["properties"]["ids"]["maxItems"], 100);
    assert_eq!(schema["properties"]["ids"]["items"]["format"], "uuid");
    assert!(schema["properties"].get("id").is_none(), "{schema}");
    assert_eq!(schema["properties"]["title"]["maxLength"], 12);
    // The same annotations as the member tool.
    assert_eq!(
        bulk["annotations"],
        tool(&tools, "memo_rename")["annotations"]
    );
    assert_eq!(bulk["annotations"]["destructiveHint"], true);
    assert_eq!(bulk["annotations"]["idempotentHint"], false);
    assert!(
        bulk["description"]
            .as_str()
            .unwrap()
            .contains("all or nothing")
    );
    // The member tool is unchanged (still takes `id`).
    assert_eq!(
        tool(&tools, "memo_rename")["inputSchema"]["required"],
        json!(["id", "title"])
    );
    // A nested resource's tool names its parent.
    assert_eq!(
        tool(&tools, "item_check_off_many")["inputSchema"]["required"],
        json!(["folder_id", "ids"])
    );
}

#[tokio::test]
async fn calling_it_runs_all_in_order_or_nothing() {
    let (_db, st) = state().await;
    let app = app(st.clone(), None);
    let (a, b, c) = (
        memo(&st, 1, "a").await,
        memo(&st, 1, "b").await,
        memo(&st, 1, "c").await,
    );
    let r = call(
        &app,
        Some(1),
        "memo_publish_many",
        json!({ "ids": ids(&[&c, &a, &b, &a]) }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let items = r["structuredContent"]["items"].as_array().unwrap();
    let got: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
    assert_eq!(
        got,
        [c.id.to_string(), a.id.to_string(), b.id.to_string()],
        "input order, duplicates once"
    );
    assert!(items.iter().all(|i| i["status"] == "published"));
    // Arguments apply to every id.
    let r = call(
        &app,
        Some(1),
        "memo_rename_many",
        json!({ "ids": ids(&[&a, &b]), "title": "new" }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert!(
        r["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["title"] == "new")
    );

    // A foreign id: not found for the call, nothing changes.
    let (d, theirs) = (memo(&st, 1, "d").await, memo(&st, 2, "theirs").await);
    let r = call(
        &app,
        Some(1),
        "memo_seal_many",
        json!({ "ids": ids(&[&d, &theirs]) }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("not found"), "{}", text(&r));
    assert_eq!(status_of(&st, &d).await, "");
    // A policy refusal is forbidden and rolls back.
    let locked = memo(&st, 1, "locked").await;
    let r = call(
        &app,
        Some(1),
        "memo_seal_many",
        json!({ "ids": ids(&[&d, &locked]) }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(!text(&r).contains("not found"), "{}", text(&r));
    assert_eq!(status_of(&st, &d).await, "");
    // Validation names the id and rolls back.
    let banned = memo(&st, 1, "banned").await;
    let r = call(
        &app,
        Some(1),
        "memo_publish_many",
        json!({ "ids": ids(&[&d, &banned]) }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r.to_string().contains(&banned.id.to_string()),
        "names the id: {r}"
    );
    assert_eq!(status_of(&st, &d).await, "");
    // Bad arguments before any id.
    let r = call(
        &app,
        Some(1),
        "memo_rename_many",
        json!({ "ids": ids(&[&d]), "title": "far too long a title" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(status_of(&st, &d).await, "");
}

#[tokio::test]
async fn the_cap_and_malformed_ids_are_tool_errors() {
    let (_db, st) = state().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let m = memo(&st, 1, "m").await;
    let over: Vec<String> = (0..101).map(|_| Uuid::new_v4().to_string()).collect();
    let r = call(&app, Some(1), "memo_publish_many", json!({ "ids": over })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("100"), "{}", text(&r));
    assert!(
        seen.lock().unwrap().is_empty(),
        "the cap comes before any policy call"
    );
    for args in [
        json!({}),
        json!({ "ids": "x" }),
        json!({ "ids": ["nope"] }),
        json!({ "ids": [5] }),
    ] {
        let r = call(&app, Some(1), "memo_publish_many", args.clone()).await;
        assert_eq!(r["isError"], true, "{args}: {r}");
    }
    assert_eq!(status_of(&st, &m).await, "");
    // `{"ids": []}` runs nothing and answers an empty list.
    let r = call(&app, Some(1), "memo_publish_many", json!({ "ids": [] })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["items"], json!([]));
}

#[tokio::test]
async fn the_edge_policy_is_asked_per_distinct_id_with_the_id() {
    let (_db, st) = state().await;
    let (a, b) = (memo(&st, 1, "a").await, memo(&st, 1, "b").await);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recording = app(st.clone(), Some(shared(Recording(seen.clone()))));
    let r = call(
        &recording,
        Some(1),
        "memo_publish_many",
        json!({ "ids": ids(&[&a, &b, &a]) }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Memo:Custom(\"publish\"):true"; 2]
    );
    // A resource that is not actor-aware is denied without a policy.
    let t = st
        .repo()
        .create_with::<Ticket>(Changeset::new().put(Ticket::TITLE, "t"))
        .await
        .unwrap();
    let bare = app(st.clone(), None);
    let r = call(
        &bare,
        Some(1),
        "ticket_close_many",
        json!({ "ids": [t.id.to_string()] }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        !st.repo()
            .fetch::<Ticket>(t.id)
            .await
            .unwrap()
            .unwrap()
            .closed
    );
    // Deny-by-default holds for an empty set too: nothing to ask per id is not an allow.
    let r = call(&bare, Some(1), "ticket_close_many", json!({ "ids": [] })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("no authorization policy"), "{r}");
    // With a policy installed, `[]` runs nothing and answers no items.
    let open = app(st.clone(), Some(shared(AllowAll)));
    let r = call(&open, Some(1), "ticket_close_many", json!({ "ids": [] })).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["structuredContent"]["items"], json!([]));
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
    let r = call(&app, Some(1), "item_check_off_many", json!({ "folder_id": mine.id.to_string(), "ids": [i1.id.to_string(), stray.id.to_string()] })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("not found"), "{}", text(&r));
    assert!(!done(&i1).await && !done(&stray).await);
    let r = call(
        &app,
        Some(1),
        "item_check_off_many",
        json!({ "folder_id": mine.id.to_string(), "ids": [i2.id.to_string(), i1.id.to_string()] }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    assert!(done(&i1).await && done(&i2).await && !done(&stray).await);
    // A hidden parent is not found.
    let r = call(
        &app,
        Some(1),
        "item_check_off_many",
        json!({ "folder_id": foreign.id.to_string(), "ids": [i1.id.to_string()] }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("not found"), "{}", text(&r));
    // The parent is required.
    let r = call(
        &app,
        Some(1),
        "item_check_off_many",
        json!({ "ids": [i1.id.to_string()] }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
}
