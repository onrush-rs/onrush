//! `JsonApi::resource_read_only` (ADR 0020): a mount that serves `list` and `show` only. Writes
//! and typed actions have no route, OpenAPI and `/schema` list only the reads, and the reads
//! still follow the edge `Policy` and the data layer.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, actions, toasty};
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
    fn star(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::STARRED, true))
    }

    /// Add an item.
    #[action]
    fn draft() -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::NAME, "drafted"))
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
    fn pin(&self) -> onrush_orm::Result<Changeset<Self>> {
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

fn app(state: &AppState, api: JsonApi) -> axum::Router {
    api.into_router()
        .layer(axum::Extension(shared(AllowAll)))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state.clone())
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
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

fn api() -> JsonApi {
    JsonApi::new()
        .resource_read_only::<Item>("/api/items")
        .resource_read_only::<Note>("/api/items/{item_id}/notes")
        .openapi("/api/openapi.json")
}

#[tokio::test]
async fn a_read_only_mount_serves_reads_and_has_no_write_or_action_route() {
    let state = state().await;
    let app = app(&state, api());
    let item = state
        .repo()
        .create_with::<Item>(Changeset::new().put(Item::NAME, "one"))
        .await
        .unwrap();
    let base = "/api/items";
    let member = format!("{base}/{}", item.id);

    let (status, listed) = send(&app, "GET", base, None).await;
    assert_eq!(
        (status, listed["items"].as_array().map(Vec::len)),
        (StatusCode::OK, Some(1))
    );
    let (status, shown) = send(&app, "GET", &member, None).await;
    assert_eq!(
        (status, shown["name"].as_str()),
        (StatusCode::OK, Some("one"))
    );

    for (method, uri, body) in [
        ("POST", base.to_string(), Some(json!({ "name": "x" }))),
        ("PATCH", member.clone(), Some(json!({ "name": "x" }))),
        ("PUT", member.clone(), Some(json!({ "name": "x" }))),
        ("DELETE", member.clone(), None),
        ("POST", format!("{member}/star"), None),
        ("POST", format!("{base}/draft"), None),
    ] {
        let (status, _) = send(&app, method, &uri, body).await;
        assert!(
            status == StatusCode::METHOD_NOT_ALLOWED || status == StatusCode::NOT_FOUND,
            "{method} {uri}: {status}"
        );
    }
    // Nothing was written.
    assert_eq!(state.repo().count::<Item>().await.unwrap(), 1);
    let still = state.repo().fetch::<Item>(item.id).await.unwrap().unwrap();
    assert_eq!((still.name.as_str(), still.starred), ("one", false));
}

#[tokio::test]
async fn a_nested_read_only_mount_keeps_the_parent_scope_and_drops_writes() {
    let state = state().await;
    let app = app(&state, api());
    let item = state
        .repo()
        .create_with::<Item>(Changeset::new().put(Item::NAME, "one"))
        .await
        .unwrap();
    let note = state
        .repo()
        .create_with::<Note>(
            Changeset::new()
                .put(Note::TEXT, "n")
                .put(Note::ITEM_ID, item.id),
        )
        .await
        .unwrap();
    let base = format!("/api/items/{}/notes", item.id);
    let (status, listed) = send(&app, "GET", &base, None).await;
    assert_eq!(
        (status, listed["items"].as_array().map(Vec::len)),
        (StatusCode::OK, Some(1))
    );
    let (status, _) = send(&app, "GET", &format!("{base}/{}", note.id), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&app, "POST", &base, Some(json!({ "text": "x" }))).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = send(&app, "DELETE", &format!("{base}/{}", note.id), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(state.repo().count::<Note>().await.unwrap(), 1);
}

#[tokio::test]
async fn openapi_and_schema_list_only_the_reads() {
    let state = state().await;
    let app = app(&state, api());
    let (status, doc) = send(&app, "GET", "/api/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    let paths = doc["paths"].as_object().unwrap();
    for (path, ops) in paths {
        let methods: Vec<&String> = ops.as_object().unwrap().keys().collect();
        assert!(
            methods.iter().all(|m| *m == "get"),
            "{path} lists a write: {methods:?}"
        );
    }
    assert!(paths.contains_key("/api/items") && paths.contains_key("/api/items/{id}"));
    assert!(
        !paths
            .keys()
            .any(|p| p.ends_with("/star") || p.ends_with("/draft"))
    );

    let (status, schema) = send(&app, "GET", "/api/items/schema", None).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = schema["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str())
        .collect();
    assert_eq!(names, ["list", "show"], "{schema}");
}

/// The other mount of the same resource is unchanged.
#[tokio::test]
async fn a_full_mount_of_the_same_resource_still_writes() {
    let state = state().await;
    let app = app(
        &state,
        JsonApi::new()
            .resource_read_only::<Item>("/api/public/items")
            .resource::<Item>("/api/items"),
    );
    let (status, _) = send(
        &app,
        "POST",
        "/api/public/items",
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = send(&app, "POST", "/api/items", Some(json!({ "name": "x" }))).await;
    assert_eq!(status, StatusCode::CREATED);
}

/// ADR 0020: a chain with no actor-aware root stays deny-by-default without an edge `Policy`.
#[tokio::test]
async fn a_child_of_a_trusted_parent_stays_deny_by_default() {
    let state = state().await;
    let app = JsonApi::new()
        .resource::<Note>("/api/items/{item_id}/notes")
        .into_router()
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state.clone());
    let item = state
        .repo()
        .create_with::<Item>(Changeset::new().put(Item::NAME, "one"))
        .await
        .unwrap();
    let (status, _) = send(&app, "GET", &format!("/api/items/{}/notes", item.id), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
