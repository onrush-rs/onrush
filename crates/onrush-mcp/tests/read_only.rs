//! `Mcp::resource_read_only` (ADR 0020): only `{name}_list` and `{name}_show` are registered.
//! A trusted resource chain (no actor-aware root) stays deny-by-default without an edge Policy.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    starred: bool,
    #[has_many]
    notes: onrush_orm::HasMany<Note>,
}

#[actions]
impl Item {
    /// Star the item.
    #[action]
    fn star(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::STARRED, true))
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    text: String,
    #[rush(parent)]
    #[index]
    item_id: Uuid,
    #[belongs_to(key = item_id, references = id)]
    item: onrush_orm::BelongsTo<Item>,
}

#[actions]
impl Note {
    /// Pin the note.
    #[action]
    fn pin(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::TEXT, "pinned"))
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Item>()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

async fn rpc(app: &Router, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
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
    // An unregistered tool is a protocol error, not a tool result.
    if resp.status() != StatusCode::OK {
        return json!({ "isError": true });
    }
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
}

async fn call(app: &Router, name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    rpc(
        app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }),
    )
    .await
}

async fn tool_names(app: &Router) -> Vec<String> {
    let mut params = json!({});
    params["_meta"] = onrush_mcp::request_meta();
    let listed = rpc(
        app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params }),
    )
    .await;
    let mut names: Vec<String> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_read_only_resource_registers_only_list_and_show() {
    let state = state().await;
    let app = Mcp::new("ro")
        .resource_read_only::<Item>()
        .resource_read_only::<Note>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());
    assert_eq!(
        tool_names(&app).await,
        ["item_list", "item_show", "note_list", "note_show"]
    );
    let item = state
        .repo()
        .create_with::<Item>(Changeset::new().put(Item::NAME, "one"))
        .await
        .unwrap();
    let shown = call(&app, "item_show", json!({ "id": item.id.to_string() })).await;
    assert_ne!(shown["isError"], true, "{shown}");
    for tool in ["item_create", "item_update", "item_destroy", "item_star"] {
        let refused = call(
            &app,
            tool,
            json!({ "id": item.id.to_string(), "name": "x" }),
        )
        .await;
        assert!(
            refused["isError"] == true || refused.is_null(),
            "{tool} must not run: {refused}"
        );
    }
    assert_eq!(state.repo().count::<Item>().await.unwrap(), 1);
    let still = state.repo().fetch::<Item>(item.id).await.unwrap().unwrap();
    assert_eq!((still.name.as_str(), still.starred), ("one", false));
}

#[tokio::test]
async fn a_full_registration_of_the_same_resource_has_the_write_tools() {
    let state = state().await;
    let app = Mcp::new("full")
        .resource::<Item>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let names = tool_names(&app).await;
    assert!(names.contains(&"item_create".to_string()) && names.contains(&"item_star".to_string()));
}

/// ADR 0020: a child under a trusted parent has no rule of its own, so it needs an edge Policy.
#[tokio::test]
async fn a_child_of_a_trusted_parent_stays_deny_by_default() {
    let state = state().await;
    let app = Mcp::new("trusted")
        .resource::<Note>()
        .routes("/mcp")
        .with_state(state.clone());
    let item = state
        .repo()
        .create_with::<Item>(Changeset::new().put(Item::NAME, "one"))
        .await
        .unwrap();
    let listed = call(&app, "note_list", json!({ "item_id": item.id.to_string() })).await;
    assert_eq!(listed["isError"], true, "{listed}");
}
