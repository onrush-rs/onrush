//! Typed actions (`#[onrush_orm::actions]`) through the MCP CRUD bridge: one tool per action,
//! `{resource}_{action}`, taking `id` plus the declared arguments.
//!
//! On a resource without an actor column the action runs as `System`, so the edge `Policy` is
//! its only gate (deny-by-default: no policy, or one that refuses `Action::Custom`, never reaches
//! the engine). On an actor-aware resource it is advertised too and runs through the data layer
//! with the resolved actor (`run_as`), so the outcomes mirror the JSON edge: a hidden or missing
//! row is "not found", a readable one the rule refuses is "forbidden", a bad argument is a
//! validation error. `#[action(edges(..))]` decides
//! which tools exist.

use std::sync::{Arc, Mutex};

use onrush_core::Config;
use onrush_orm::{Actor, Filter};
use onrush_pubsub::PubSub;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_web::AppState;
use onrush_web::authz::{Action, AllowAll, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct Card {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    title: String,
    #[rush(readonly)]
    pinned: bool,
}

#[actions]
impl Card {
    /// Pin the card.
    #[action]
    fn pin(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Card::PINNED, true))
    }

    /// Retitle the card.
    #[action(args(Card::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    done: bool,
    #[rush(actor)]
    owner_id: i64,
    #[rush(one_of = ["low", "high"])]
    level: Option<String>,
}

#[actions]
impl Memo {
    #[action]
    fn finish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::DONE, true))
    }

    /// A nullable argument with an `enum`.
    #[action(args(Memo::LEVEL))]
    fn relevel(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

/// Actor-aware with a declared read policy; typed actions with arguments and `edges(..)`.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_act_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 12)]
    title: String,
    #[rush(one_of = ["memo", "spec"])]
    kind: String,
    #[rush(max_length = 20)]
    note: Option<String>,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Doc {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor).or(Doc::PUBLISHED.eq(true))
    }

    /// Publish a draft so readers can see it.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }

    /// Retitle the document.
    #[action(args(Doc::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Re-file the document: `kind` is required, `note` may be cleared.
    #[action(args(Doc::KIND, Doc::NOTE))]
    fn refile(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Only the MCP edge projects this.
    #[action(edges(mcp))]
    fn mcp_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }

    /// Rust code runs this; no edge projects it.
    #[action(edges(none))]
    fn rust_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Only the JSON edge projects this.
    #[action(edges(json))]
    fn json_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }
}

/// Allows every CRUD action and refuses every custom one, recording what it was asked.
struct CrudOnly(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl Policy for CrudOnly {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        resource: onrush_web::authz::ResourceRef,
        action: Action,
        _id: Option<onrush_core::AnyId>,
    ) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .push(format!("{resource}:{action:?}"));
        match action {
            Action::Custom(_) => Err(onrush_core::Error::forbidden("custom actions are off")),
            _ => Ok(()),
        }
    }
}

/// Serializes the tests when they share one PostgreSQL database.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn exec(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// In-memory SQLite, or `TEST_DATABASE_URL` (PostgreSQL, where the engine locks the row with
/// `FOR UPDATE`); the guard keeps the tests one at a time on a shared database.
async fn state_guard() -> (tokio::sync::MutexGuard<'static, ()>, AppState) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Card>()
        .register::<Memo>()
        .register::<Doc>()
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("could not connect to {url}: {e}"));
    for table in ["cards", "memos", "mcp_act_docs"] {
        exec(&repo, &format!("DROP TABLE IF EXISTS {table}")).await;
    }
    repo.sync_schema().await.unwrap();
    (
        guard,
        AppState::new(&Config::for_test(), repo, PubSub::new()),
    )
}

fn app(state: AppState, policy: Option<onrush_web::authz::SharedPolicy>) -> Router {
    let router = Mcp::new("typed-actions")
        .resource::<Card>()
        .resource::<Memo>()
        .resource::<Doc>()
        .routes("/mcp");
    match policy {
        Some(p) => router.layer(Extension(p)),
        None => router,
    }
    .with_state(state)
}

async fn rpc(app: &Router, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let req = req
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn call(name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params })
}

async fn card(repo: &Repo) -> Card {
    repo.create::<Card>(&[("title".to_string(), "draft".to_string())].into())
        .await
        .unwrap()
}

async fn tools(app: &Router) -> Vec<Value> {
    let mut list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    list["params"]["_meta"] = onrush_mcp::request_meta();
    rpc(app, list).await["result"]["tools"]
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

#[tokio::test]
async fn advertised_on_plain_and_actor_aware_resources_alike() {
    let (_db, st) = state_guard().await;
    let tools = tools(&app(st, Some(shared(AllowAll)))).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for want in [
        "card_pin",
        "card_retitle",
        "memo_finish",
        "doc_publish",
        "doc_refile",
    ] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
}

#[tokio::test]
async fn input_schemas_and_annotations_are_built_from_the_declared_arguments() {
    let (_db, st) = state_guard().await;
    let tools = tools(&app(st, None)).await;

    let publish = tool(&tools, "doc_publish");
    assert_eq!(
        publish["description"],
        "Publish a draft so readers can see it."
    );
    assert_eq!(publish["inputSchema"]["required"], json!(["id"]));
    assert_eq!(publish["inputSchema"]["properties"]["id"]["format"], "uuid");
    assert_eq!(
        publish["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        1,
        "no arguments beyond id"
    );
    // annotations come from `mutating`; a typed action is never idempotent
    let ann = &publish["annotations"];
    assert_eq!(ann["destructiveHint"], true);
    assert_eq!(ann["readOnlyHint"], false);
    assert_eq!(ann["idempotentHint"], false);

    // the argument fields carry their constraints; the non-nullable one is required
    let refile = tool(&tools, "doc_refile");
    let schema = &refile["inputSchema"];
    assert_eq!(schema["required"], json!(["id", "kind"]));
    assert_eq!(
        schema["properties"]["kind"]["enum"],
        json!(["memo", "spec"])
    );
    assert_eq!(schema["properties"]["note"]["maxLength"], 20);
    assert_eq!(
        schema["properties"]["note"]["type"],
        json!(["string", "null"])
    );
    // `enum` constrains every type, so a nullable argument's lists `null`
    let level = &tool(&tools, "memo_relevel")["inputSchema"]["properties"]["level"];
    assert_eq!(level["type"], json!(["string", "null"]));
    assert_eq!(level["enum"], json!(["low", "high", null]));
    let retitle = tool(&tools, "doc_retitle");
    assert_eq!(
        retitle["inputSchema"]["properties"]["title"]["maxLength"],
        12
    );
    assert_eq!(retitle["inputSchema"]["required"], json!(["id", "title"]));
}

#[tokio::test]
async fn edges_decide_which_tools_exist() {
    let (_db, st) = state_guard().await;
    let tools = tools(&app(st, None)).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"doc_mcp_only"), "{names:?}");
    assert!(!names.contains(&"doc_json_only"), "{names:?}");
    assert!(!names.contains(&"doc_rust_only"), "{names:?}");
}

#[tokio::test]
async fn an_edges_none_action_is_no_tool_to_call() {
    let (_db, st) = state_guard().await;
    let d = seed_doc(st.repo(), 1, "d", false).await;
    let app = app(st.clone(), None);
    // The owner calls it by name: the server knows no such tool, and the row is unchanged.
    let body = call("doc_rust_only", json!({ "id": d.to_string() }));
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("cookie", cookie_for(1));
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
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("unknown tool"), "{text}");
    assert!(!st.repo().fetch_or_404::<Doc>(d).await.unwrap().published);
}

#[tokio::test]
async fn no_policy_never_reaches_the_engine() {
    let (_db, state) = state_guard().await;
    let c = card(state.repo()).await;
    let app = app(state.clone(), None);
    let r = rpc(&app, call("card_pin", json!({ "id": c.id.to_string() }))).await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(
        !state
            .repo()
            .fetch_or_404::<Card>(c.id)
            .await
            .unwrap()
            .pinned
    );
}

#[tokio::test]
async fn a_policy_refusing_custom_actions_blocks_typed_ones() {
    let (_db, state) = state_guard().await;
    let c = card(state.repo()).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = app(state.clone(), Some(shared(CrudOnly(seen.clone()))));
    let r = rpc(&app, call("card_pin", json!({ "id": c.id.to_string() }))).await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(
        !state
            .repo()
            .fetch_or_404::<Card>(c.id)
            .await
            .unwrap()
            .pinned
    );
    assert_eq!(*seen.lock().unwrap(), vec!["Card:Custom(\"pin\")"]);
}

#[tokio::test]
async fn allow_all_runs_it_and_undeclared_arguments_are_dropped() {
    let (_db, state) = state_guard().await;
    let c = card(state.repo()).await;
    let app = app(state.clone(), Some(shared(AllowAll)));
    let r = rpc(
        &app,
        call(
            "card_retitle",
            json!({ "id": c.id.to_string(), "title": "renamed", "pinned": true }),
        ),
    )
    .await;
    assert_ne!(r["result"]["isError"], true, "{r}");
    let got = state.repo().fetch_or_404::<Card>(c.id).await.unwrap();
    assert_eq!((got.title.as_str(), got.pinned), ("renamed", false));
    // the argument is validated like any write
    let r = rpc(
        &app,
        call(
            "card_retitle",
            json!({ "id": c.id.to_string(), "title": "a title well past twenty" }),
        ),
    )
    .await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    let r = rpc(&app, call("card_pin", json!({ "id": c.id.to_string() }))).await;
    assert_ne!(r["result"]["isError"], true, "{r}");
    assert!(
        state
            .repo()
            .fetch_or_404::<Card>(c.id)
            .await
            .unwrap()
            .pinned
    );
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

/// `tools/call` as `user` (`None` = anonymous); returns the tool result.
async fn call_as(app: &Router, user: Option<i64>, name: &str, args: Value) -> Value {
    let body = call(name, args);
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
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["result"].clone()
}

async fn seed_doc(repo: &Repo, owner: i64, title: &str, published: bool) -> Uuid {
    repo.create_with::<Doc>(
        Changeset::new()
            .put(Doc::TITLE, title)
            .put(Doc::KIND, "memo")
            .put(Doc::PUBLISHED, published)
            .put(Doc::OWNER_ID, owner),
    )
    .await
    .unwrap()
    .id
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn calls_on_an_actor_aware_resource_mirror_the_json_outcomes() {
    let (_db, st) = state_guard().await;
    let draft = seed_doc(st.repo(), 1, "draft", false).await;
    let public = seed_doc(st.repo(), 1, "public", true).await;
    let app = app(st.clone(), None);
    let id = |u: Uuid| json!({ "id": u.to_string() });

    // the owner runs it and gets the updated record
    let ok = call_as(&app, Some(1), "doc_publish", id(draft)).await;
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(ok["structuredContent"]["published"], true, "{ok}");
    assert!(
        st.repo()
            .fetch_or_404::<Doc>(draft)
            .await
            .unwrap()
            .published
    );

    // hidden (bob, a fresh draft) and missing rows are "not found"
    let hidden = seed_doc(st.repo(), 1, "hidden", false).await;
    for (who, target) in [(Some(2), hidden), (None, hidden), (Some(1), Uuid::new_v4())] {
        let r = call_as(&app, who, "doc_publish", id(target)).await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(text(&r).contains("not found"), "{who:?}: {}", text(&r));
    }
    assert!(
        !st.repo()
            .fetch_or_404::<Doc>(hidden)
            .await
            .unwrap()
            .published
    );

    // readable but refused: forbidden, distinct from not found
    for who in [Some(2), None] {
        let r = call_as(
            &app,
            who,
            "doc_retitle",
            json!({ "id": public.to_string(), "title": "mine" }),
        )
        .await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(!text(&r).contains("not found"), "{who:?}: {}", text(&r));
    }
    assert_eq!(
        st.repo().fetch_or_404::<Doc>(public).await.unwrap().title,
        "public"
    );

    // arguments: a validation error keyed on the field, a missing required one, and an
    // undeclared one dropped
    let r = call_as(
        &app,
        Some(1),
        "doc_retitle",
        json!({ "id": draft.to_string(), "title": "a title well past twelve" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r["structuredContent"]["errors"]["title"].is_array(), "{r}");
    let r = call_as(&app, Some(1), "doc_retitle", id(draft)).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r["structuredContent"]["errors"]["title"].is_array(), "{r}");
    let r = call_as(
        &app,
        Some(1),
        "doc_retitle",
        json!({ "id": draft.to_string(), "title": "renamed", "owner_id": 2, "published": false }),
    )
    .await;
    assert_eq!(r["isError"], false, "{r}");
    let got = st.repo().fetch_or_404::<Doc>(draft).await.unwrap();
    assert_eq!(
        (got.title.as_str(), got.owner_id, got.published),
        ("renamed", 1, true)
    );

    // an owner-only resource hides foreign and anonymous callers
    let memo = st
        .repo()
        .create_with::<Memo>(Changeset::new().put(Memo::OWNER_ID, 1_i64))
        .await
        .unwrap()
        .id;
    for who in [Some(2), None] {
        let r = call_as(&app, who, "memo_finish", id(memo)).await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(text(&r).contains("not found"), "{r}");
    }
    assert!(!st.repo().fetch_or_404::<Memo>(memo).await.unwrap().done);
    let r = call_as(&app, Some(1), "memo_finish", id(memo)).await;
    assert_eq!(r["isError"], false, "{r}");
}

#[tokio::test]
async fn an_installed_edge_policy_gates_an_actor_aware_typed_action_first() {
    let (_db, st) = state_guard().await;
    let draft = seed_doc(st.repo(), 1, "draft", false).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = app(st.clone(), Some(shared(CrudOnly(seen.clone()))));
    let r = call_as(
        &app,
        Some(1),
        "doc_publish",
        json!({ "id": draft.to_string() }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        !st.repo()
            .fetch_or_404::<Doc>(draft)
            .await
            .unwrap()
            .published
    );
    assert_eq!(*seen.lock().unwrap(), vec!["Doc:Custom(\"publish\")"]);
}
