//! K5: the MCP CRUD bridge, `#[mcp_tool]` arguments and `#[mcp_resource]` template
//! variables on a `#[key] #[auto] id: Uuid` resource. The member `id` schema is
//! `{"type":"string","format":"uuid"}`; create/show/update/destroy work by the string id
//! (any form `Uuid::from_str` accepts); an integer id is a tool error; `filter` and `sort`
//! on `id` work; and the installed `Policy` sees `Some(AnyId::Uuid(..))` on member actions
//! and `None` on collections.
//!
//! Runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and
//! the crate is built with `--features onrush-orm/postgres` (CI's `postgres` job).

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::{AnyId, Config, Result};
use onrush_mcp::{Mcp, McpCtx, mcp_resource, mcp_tool};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "k5_mcp_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

/// K6: an actor-aware resource keyed by a `Uuid`, owned by an `i64` user. The data layer
/// scopes it (an installed edge Policy is only a gate in front), so a foreign record is a tool
/// error.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k6_mcp_mine"]
struct Mine {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

/// K6: a `Uuid`-keyed resource with a typed member action, on the edge Policy.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k6_mcp_gates"]
struct Gate {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
}

#[actions]
impl Gate {
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Gate::PUBLISHED, true))
    }
}

/// A hand-built tool taking a `Uuid` argument.
#[mcp_tool(read_only)]
async fn note_title(ctx: McpCtx, id: Uuid) -> Result<String> {
    Ok(ctx.repo().fetch_or_404::<Note>(id).await?.title)
}

/// A templated resource whose variable is a `Uuid`.
#[mcp_resource(uri = "note://{id}")]
async fn note_resource(ctx: McpCtx, id: Uuid) -> Result<String> {
    Ok(ctx.repo().fetch_or_404::<Note>(id).await?.title)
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

/// `None` = skip (PostgreSQL requested but the driver is not built in).
async fn state() -> Option<AppState> {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = match Repo::builder()
        .register::<Note>()
        .register::<Mine>()
        .register::<Gate>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return None;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    exec(&repo, "DROP TABLE IF EXISTS k5_mcp_notes").await;
    exec(&repo, "DROP TABLE IF EXISTS k6_mcp_mine").await;
    exec(&repo, "DROP TABLE IF EXISTS k6_mcp_gates").await;
    repo.sync_schema().await.unwrap();
    Some(AppState::new(&Config::for_test(), repo, PubSub::new()))
}

type Seen = Arc<Mutex<Vec<(String, Option<AnyId>)>>>;

struct Recorder(Seen);

#[async_trait::async_trait]
impl Policy for Recorder {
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
            .push((format!("{resource}:{action:?}"), id));
        Ok(())
    }
}

fn app(state: AppState, seen: Seen) -> Router {
    Mcp::new("k5-uuid")
        .resource::<Note>()
        .resource::<Mine>()
        .resource::<Gate>()
        .tool(note_title)
        .mcp_resource(note_resource)
        .routes("/mcp")
        .layer(Extension(shared(Recorder(seen))))
        .with_state(state)
}

async fn rpc(app: &Router, body: Value) -> (StatusCode, Value) {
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
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn request(method: &str, mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
}

async fn call(app: &Router, name: &str, args: Value) -> Value {
    let (status, v) = rpc(
        app,
        request("tools/call", json!({ "name": name, "arguments": args })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    v["result"].clone()
}

#[tokio::test]
async fn tools_list_advertises_a_uuid_id() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let app = app(state, Seen::default());
    let (_, resp) = rpc(&app, request("tools/list", json!({}))).await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let schema = |name: &str| {
        tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("missing {name}"))["inputSchema"]
            .clone()
    };
    let uuid_id = json!({"type": "string", "format": "uuid", "description": "The record id"});
    for name in ["note_show", "note_update", "note_destroy"] {
        assert_eq!(schema(name)["properties"]["id"], uuid_id, "{name}");
        assert_eq!(
            schema(name)["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| *r == "id")
                .count(),
            1
        );
    }
    // The list filter names the key as a uuid string too.
    assert_eq!(
        schema("note_list")["properties"]["filter"]["properties"]["id"]["anyOf"][0],
        json!({"type": "string", "format": "uuid"})
    );
    // `#[mcp_tool]` argument: `ArgSchema for Uuid`.
    assert_eq!(
        schema("note_title")["properties"]["id"],
        json!({"type": "string", "format": "uuid"})
    );
}

#[tokio::test]
async fn crud_by_string_id_and_an_integer_id_is_a_tool_error() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let app = app(state, Seen::default());

    let created = call(&app, "note_create", json!({"title": "first"})).await;
    assert_eq!(created["isError"], false, "{created}");
    let id = created["structuredContent"]["id"]
        .as_str()
        .expect("the id is a string")
        .to_string();
    let uuid: Uuid = id.parse().unwrap();
    assert_eq!(id, uuid.hyphenated().to_string());

    let shown = call(&app, "note_show", json!({"id": id})).await;
    assert_eq!(shown["structuredContent"]["title"], "first");
    // The uppercase form reaches the same record; output stays canonical.
    let shown = call(&app, "note_show", json!({"id": id.to_uppercase()})).await;
    assert_eq!(shown["structuredContent"]["id"], id.as_str());

    let updated = call(&app, "note_update", json!({"id": id, "title": "renamed"})).await;
    assert_eq!(updated["structuredContent"]["title"], "renamed");

    // An integer id for a uuid resource, and garbage, are tool errors (not crashes).
    for bad in [json!(42), json!("banana")] {
        let r = call(&app, "note_show", json!({"id": bad})).await;
        assert_eq!(r["isError"], true, "{bad}");
        assert!(
            r["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("`id` must be a UUID string"),
            "{r}"
        );
    }

    let destroyed = call(&app, "note_destroy", json!({"id": id})).await;
    assert_eq!(destroyed["isError"], false, "{destroyed}");
    let gone = call(&app, "note_show", json!({"id": id})).await;
    assert_eq!(gone["isError"], true);
}

#[tokio::test]
async fn list_filters_and_sorts_by_id() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let app = app(state, Seen::default());
    let mut ids = Vec::new();
    for title in ["a", "b", "c"] {
        let c = call(&app, "note_create", json!({"title": title})).await;
        ids.push(c["structuredContent"]["id"].as_str().unwrap().to_string());
    }
    let one = call(&app, "note_list", json!({"filter": {"id": ids[1]}})).await;
    let items = one["structuredContent"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{one}");
    assert_eq!(items[0]["id"], ids[1].as_str());

    let sorted = call(&app, "note_list", json!({"sort": "-id"})).await;
    let got: Vec<&str> = sorted["structuredContent"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    let mut expected = ids.clone();
    expected.sort();
    expected.reverse();
    assert_eq!(got, expected);
}

#[tokio::test]
async fn policy_sees_a_uuid_on_member_actions_and_none_on_collections() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());
    let c = call(&app, "note_create", json!({"title": "p"})).await;
    let id: Uuid = c["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    call(&app, "note_list", json!({})).await;
    call(&app, "note_show", json!({"id": id.to_string()})).await;
    call(
        &app,
        "note_update",
        json!({"id": id.to_string(), "title": "q"}),
    )
    .await;
    call(&app, "note_destroy", json!({"id": id.to_string()})).await;
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            ("Note:Create".to_string(), None),
            ("Note:List".to_string(), None),
            ("Note:Show".to_string(), Some(AnyId::Uuid(id))),
            ("Note:Update".to_string(), Some(AnyId::Uuid(id))),
            ("Note:Destroy".to_string(), Some(AnyId::Uuid(id))),
        ]
    );
}

#[tokio::test]
async fn a_member_tool_without_an_id_never_reaches_the_policy() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());
    for tool in ["note_show", "note_update", "note_destroy"] {
        let r = call(&app, tool, json!({"title": "x"})).await;
        assert_eq!(r["isError"], true, "{tool}: {r}");
        assert!(r.to_string().contains("`id` is required"), "{tool}: {r}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_uuid_tool_argument_and_a_uuid_template_variable() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let app = app(state, Seen::default());
    let c = call(&app, "note_create", json!({"title": "typed"})).await;
    let id = c["structuredContent"]["id"].as_str().unwrap().to_string();

    let r = call(&app, "note_title", json!({"id": id})).await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(r["content"][0]["text"], "typed");

    let (status, read) = rpc(
        &app,
        request("resources/read", json!({"uri": format!("note://{id}")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["result"]["contents"][0]["text"], "typed");
}

/// A signed session cookie for `user_id`, to call as a logged-in user.
fn cookie_for(user_id: i64) -> String {
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, user_id.to_string());
    format!(
        "{}={}",
        onrush_web::session::cookie_name(false),
        s.sign(&Config::for_test().secret_key_base)
    )
}

async fn call_as(app: &Router, user_id: i64, name: &str, args: Value) -> Value {
    let body = request("tools/call", json!({ "name": name, "arguments": args }));
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("cookie", cookie_for(user_id));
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
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    v["result"].clone()
}

/// K5 verifier probe: on an actor-aware resource keyed by a uuid, another user's record
/// is a tool error (never the row) in every uuid form, and an installed edge Policy is consulted
/// first as a coarse gate (it never replaces the data layer).
#[tokio::test]
async fn a_foreign_uuid_record_is_a_tool_error_behind_the_edge_policy_gate() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());

    let created = call_as(&app, 1, "mine_create", json!({"title": "secret"})).await;
    assert_eq!(created["isError"], false, "{created}");
    let id = created["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let uuid: Uuid = id.parse().unwrap();

    for form in [id.clone(), id.to_uppercase(), uuid.simple().to_string()] {
        let own = call_as(&app, 1, "mine_show", json!({"id": form})).await;
        assert_eq!(own["isError"], false, "owner, {form}: {own}");
        for tool in ["mine_show", "mine_destroy"] {
            let foreign = call_as(&app, 2, tool, json!({"id": form})).await;
            assert_eq!(foreign["isError"], true, "{tool} {form}: {foreign}");
            assert!(!foreign.to_string().contains("secret"), "{foreign}");
        }
        let foreign = call_as(&app, 2, "mine_update", json!({"id": form, "title": "x"})).await;
        assert_eq!(foreign["isError"], true, "update {form}: {foreign}");
    }
    let still = call_as(&app, 1, "mine_show", json!({"id": id})).await;
    assert_eq!(still["structuredContent"]["title"], "secret", "untouched");
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|(what, _)| what.contains("mine") || what.contains("Mine")),
        "an installed edge Policy is checked before the data layer: {seen:?}"
    );
}

/// K5 verifier probe: a custom member action on a uuid resource gives the Policy
/// `Some(AnyId::Uuid)`, and refuses a missing or integer id before the Policy runs.
#[tokio::test]
async fn a_uuid_custom_member_action_gives_the_policy_a_uuid_and_refuses_a_bad_id() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());
    let made = call(&app, "gate_create", json!({"title": "g"})).await;
    let id: Uuid = made["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    seen.lock().unwrap().clear();

    let ok = call(&app, "gate_publish", json!({"id": id.to_string()})).await;
    assert_eq!(ok["isError"], false, "{ok}");
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![(
            "Gate:Custom(\"publish\")".to_string(),
            Some(AnyId::Uuid(id))
        )]
    );
    seen.lock().unwrap().clear();

    for args in [json!({}), json!({"id": 42}), json!({"id": "banana"})] {
        let r = call(&app, "gate_publish", args.clone()).await;
        assert_eq!(r["isError"], true, "{args}: {r}");
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "a missing or integer id never reaches the Policy"
    );
}
