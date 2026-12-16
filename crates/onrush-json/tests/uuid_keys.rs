//! K5: the JSON API on a `#[key] #[auto] id: Uuid` resource. Create returns a string id;
//! show/update/destroy work by it (any form `Uuid::from_str` accepts in the URL); a
//! non-uuid id is axum's 400; the OpenAPI member parameter and output `id` are
//! `string`/`uuid`; and the installed `Policy` sees `Some(AnyId::Uuid(..))` on member
//! actions and `None` on collection actions.
//!
//! Runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and
//! the crate is built with `--features onrush-orm/postgres` (CI's `postgres` job).

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "k5_json_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "k5_json_counters"]
struct Counter {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    label: String,
}

/// K6: an actor-aware resource keyed by a `Uuid`, owned by an `i64` user. The edge Policy
/// is skipped for it (the data layer scopes), so a foreign record is a plain 404.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k6_json_mine"]
struct Mine {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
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

/// The uuid models on the `TEST_DATABASE_URL` backend (SQLite by default).
/// `None` = skip (PostgreSQL requested but the driver is not built in).
async fn state() -> Option<AppState> {
    state_with(false).await
}

/// `with_counter` adds the `i64`-keyed `Counter`. Both backends run it.
async fn state_with(with_counter: bool) -> Option<AppState> {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let mut builder = Repo::builder().register::<Note>().register::<Mine>();
    if with_counter {
        builder = builder.register::<Counter>();
    }
    let repo = match builder.connect(&url).await {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return None;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    exec(&repo, "DROP TABLE IF EXISTS k5_json_notes").await;
    exec(&repo, "DROP TABLE IF EXISTS k5_json_counters").await;
    exec(&repo, "DROP TABLE IF EXISTS k6_json_mine").await;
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
    ) -> onrush_core::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push((format!("{resource}:{action:?}"), id));
        Ok(())
    }
}

fn api() -> JsonApi {
    JsonApi::new()
        .resource::<Note>("/api/notes")
        .resource::<Counter>("/api/counters")
        .resource::<Mine>("/api/mine")
        .openapi("/openapi.json")
}

fn app(state: AppState, seen: Seen) -> axum::Router {
    api()
        .into_router()
        .layer(axum::Extension(shared(Recorder(seen))))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state)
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
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn crud_by_uuid_string_with_lenient_url_forms_and_a_400_for_garbage() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());

    let (status, created) = send(&app, "POST", "/api/notes", Some(json!({"title": "first"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("the id is a JSON string");
    let uuid: Uuid = id.parse().unwrap();
    assert_eq!(id, uuid.hyphenated().to_string(), "rendered canonical");

    let (status, shown) = send(&app, "GET", &format!("/api/notes/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown["title"], "first");

    // The uppercase and simple forms reach the same record; the response stays canonical.
    for form in [id.to_uppercase(), uuid.simple().to_string()] {
        let (status, shown) = send(&app, "GET", &format!("/api/notes/{form}"), None).await;
        assert_eq!(status, StatusCode::OK, "{form}");
        assert_eq!(shown["id"], id);
    }

    let (status, updated) = send(
        &app,
        "PATCH",
        &format!("/api/notes/{id}"),
        Some(json!({"title": "renamed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["title"], "renamed");

    // An integer (or any non-uuid) segment never reaches the handler: axum's 400.
    for bad in ["42", "banana"] {
        let (status, _) = send(&app, "GET", &format!("/api/notes/{bad}"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // A well-formed id nobody owns is a plain 404.
    let (status, _) = send(&app, "GET", &format!("/api/notes/{}", Uuid::nil()), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(&app, "DELETE", &format!("/api/notes/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&app, "GET", &format!("/api/notes/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_filters_and_sorts_by_the_uuid_key() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let app = app(state, Seen::default());
    let mut ids = Vec::new();
    for title in ["a", "b", "c"] {
        let (_, created) = send(&app, "POST", "/api/notes", Some(json!({"title": title}))).await;
        ids.push(created["id"].as_str().unwrap().to_string());
    }
    let (status, page) = send(
        &app,
        "GET",
        &format!("/api/notes?filter[id]={}", ids[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["id"], ids[1]);

    let (status, page) = send(&app, "GET", "/api/notes?sort=-id", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let mut expected = ids.clone();
    expected.sort();
    expected.reverse();
    let got: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(got, expected);
}

#[tokio::test]
async fn the_policy_sees_a_uuid_on_member_actions_and_none_on_collections() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());

    let (_, created) = send(&app, "POST", "/api/notes", Some(json!({"title": "p"}))).await;
    let id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    send(&app, "GET", "/api/notes", None).await;
    send(&app, "GET", &format!("/api/notes/{id}"), None).await;
    send(
        &app,
        "PUT",
        &format!("/api/notes/{id}"),
        Some(json!({"title": "q"})),
    )
    .await;
    send(&app, "DELETE", &format!("/api/notes/{id}"), None).await;

    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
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
async fn an_i64_resource_beside_it_still_takes_integers() {
    let _guard = LOCK.lock().await;
    let Some(state) = state_with(true).await else {
        return;
    };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());
    let (status, created) = send(&app, "POST", "/api/counters", Some(json!({"label": "x"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_i64().expect("a JSON number");
    let (status, _) = send(&app, "GET", &format!("/api/counters/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    // A uuid for an integer key is a 400 too.
    let (status, _) = send(&app, "GET", &format!("/api/counters/{}", Uuid::nil()), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        seen.lock()
            .unwrap()
            .contains(&("Counter:Show".to_string(), Some(AnyId::Int(id))))
    );
}

#[test]
fn openapi_member_parameter_and_output_id_follow_the_key_kind() {
    let doc = api().document(OpenApiInfo::default());
    let uuid_param = json!([{
        "name": "id", "in": "path", "required": true,
        "schema": {"type": "string", "format": "uuid"},
    }]);
    let int_param = json!([{
        "name": "id", "in": "path", "required": true,
        "schema": {"type": "integer"},
    }]);
    for method in ["get", "put", "patch", "delete"] {
        assert_eq!(
            doc["paths"]["/api/notes/{id}"][method]["parameters"], uuid_param,
            "{method}"
        );
        assert_eq!(
            doc["paths"]["/api/counters/{id}"][method]["parameters"], int_param,
            "{method}"
        );
    }
    let schemas = &doc["components"]["schemas"];
    assert_eq!(
        schemas["NoteOutput"]["properties"]["id"],
        json!({"type": "string", "format": "uuid"})
    );
    assert_eq!(
        schemas["CounterOutput"]["properties"]["id"],
        json!({"type": "integer"})
    );
}

/// A signed session cookie for `user_id`, plus its CSRF token (cookie-authed mutations
/// need it).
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

async fn send_as(
    app: &axum::Router,
    who: &(String, String),
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", &who.0)
        .header("X-CSRF-Token", &who.1);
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

/// K5 verifier probe: on an actor-aware resource keyed by a uuid, another user's record is
/// a plain 404 in the canonical, uppercase and simple forms, the owner still reaches it, and
/// the installed edge Policy is consulted first (a coarse gate), never in place of the data layer.
#[tokio::test]
async fn a_foreign_uuid_record_is_404_in_every_form_behind_the_edge_policy_gate() {
    let _guard = LOCK.lock().await;
    let Some(state) = state().await else { return };
    let seen: Seen = Seen::default();
    let app = app(state, seen.clone());
    let (alice, bob) = (auth(1), auth(2));

    let (status, created) = send_as(
        &app,
        &alice,
        "POST",
        "/api/mine",
        Some(json!({"title": "secret"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["owner_id"], 1);
    let id = created["id"].as_str().unwrap().to_string();
    let uuid: Uuid = id.parse().unwrap();

    for form in [id.clone(), id.to_uppercase(), uuid.simple().to_string()] {
        let (status, shown) =
            send_as(&app, &alice, "GET", &format!("/api/mine/{form}"), None).await;
        assert_eq!(status, StatusCode::OK, "owner {form}");
        assert_eq!(shown["id"], id.as_str());
        for method in ["GET", "DELETE"] {
            let (status, _) = send_as(&app, &bob, method, &format!("/api/mine/{form}"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {form} as bob");
        }
        let (status, _) = send_as(
            &app,
            &bob,
            "PATCH",
            &format!("/api/mine/{form}"),
            Some(json!({"title": "x"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "PATCH {form} as bob");
    }
    let (_, still) = send_as(&app, &alice, "GET", &format!("/api/mine/{id}"), None).await;
    assert_eq!(still["title"], "secret", "bob changed nothing");
    let (_, bobs) = send_as(&app, &bob, "GET", "/api/mine", None).await;
    assert_eq!(bobs["items"].as_array().unwrap().len(), 0, "{bobs}");
    // The edge gate ran before every data-layer call (it allowed them all); the data layer
    // still decided, which is why bob's requests were 404s.
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().any(|(what, _)| what == "Mine:Show"),
        "an installed edge Policy is checked before the data layer: {seen:?}"
    );
}
