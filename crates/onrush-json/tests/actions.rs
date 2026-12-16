//! Typed actions (`#[onrush::actions]`) projected by the JSON edge: `POST {base}/{id}/{action}`.
//!
//! The route dispatches through the data layer (`Actions::run_as`), so the outcomes mirror the
//! CRUD verbs on the same rows: a hidden or missing row is a 404, a readable one the rule refuses
//! is a 403, a bad argument is a 422 with `update`'s envelope. An installed edge `Policy` is a
//! gate first (asked about `Action::Custom(name)`); a resource that is not actor-aware stays
//! deny-by-default. The OpenAPI document and `/schema` describe the same actions.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AllowAll, AuthzContext, Policy, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A document readers can see once published.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_act_docs"]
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
    ///
    /// Only the first paragraph is published.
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

    /// Only the JSON edge projects this.
    #[action(edges(json))]
    fn json_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }

    /// Only the MCP edge projects this.
    #[action(edges(mcp))]
    fn mcp_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }

    /// Rust code runs this; no edge projects it.
    #[action(edges(none))]
    fn rust_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }

    /// Reserved for the derived HTML edge.
    #[action(edges(html))]
    fn html_only(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::PUBLISHED, true))
    }
}

/// Owner-only, no declared policy.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_act_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    done: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Note {
    #[action]
    fn finish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::DONE, true))
    }
}

/// No actor column: the edge policy is the only gate.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_act_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(readonly)]
    done: bool,
    #[rush(one_of = ["low", "high"])]
    level: Option<String>,
}

#[actions]
impl Ticket {
    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::DONE, true))
    }

    /// A nullable argument with an `enum`.
    #[action(args(Ticket::LEVEL))]
    fn relevel(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Named like the `list` operation's id of the first mount (`ticket_list_0`).
    #[action]
    fn list_0(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::DONE, true))
    }
}

/// No typed action: its `/schema` is the schema exactly as it serializes.
#[derive(Clone, toasty::Model, Resource)]
#[table = "json_act_plains"]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    /// The title.
    #[rush(required, max_length = 40)]
    title: String,
    count: i64,
}

/// Refuses everything at the edge, recording what it was asked.
struct Closed(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl Policy for Closed {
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
        Err(onrush_core::Error::forbidden("closed for maintenance"))
    }
}

/// Allows CRUD, refuses every custom action.
struct CrudOnly;

#[async_trait::async_trait]
impl Policy for CrudOnly {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        _resource: onrush_web::authz::ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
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

/// The test database: in-memory SQLite, or `TEST_DATABASE_URL` (PostgreSQL, where the typed
/// engine locks the row with `FOR UPDATE`). The guard keeps the tests one at a time on a
/// shared database.
async fn state() -> (tokio::sync::MutexGuard<'static, ()>, AppState) {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Doc>()
        .register::<Note>()
        .register::<Ticket>()
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("could not connect to {url}: {e}"));
    for table in ["json_act_docs", "json_act_notes", "json_act_tickets"] {
        exec(&repo, &format!("DROP TABLE IF EXISTS {table}")).await;
    }
    repo.sync_schema().await.unwrap();
    (
        guard,
        AppState::new(&Config::for_test(), repo, PubSub::new()),
    )
}

fn api() -> JsonApi {
    JsonApi::new()
        .resource::<Doc>("/api/docs")
        .resource::<Note>("/api/notes")
        .resource::<Ticket>("/api/tickets")
        .openapi("/api/openapi.json")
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

async fn send_raw(
    app: &axum::Router,
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("cookie", &who.0).header("X-CSRF-Token", &who.1);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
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

async fn send(
    app: &axum::Router,
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    send_raw(
        app,
        who,
        method,
        uri,
        body.map(|b| b.to_string()).as_deref(),
    )
    .await
}

async fn seed_doc(state: &AppState, owner: i64, title: &str, published: bool) -> String {
    state
        .repo()
        .create_with::<Doc>(
            Changeset::new()
                .put(Doc::TITLE, title)
                .put(Doc::KIND, "memo")
                .put(Doc::PUBLISHED, published)
                .put(Doc::OWNER_ID, owner),
        )
        .await
        .unwrap()
        .id
        .to_string()
}

async fn doc(state: &AppState, id: &str) -> Doc {
    state
        .repo()
        .fetch_or_404::<Doc>(id.parse().unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_actor_outcome_matrix_mirrors_crud_on_the_same_rows() {
    let (_db, st) = state().await;
    let draft = seed_doc(&st, 1, "draft", false).await;
    let public = seed_doc(&st, 1, "public", true).await;
    let app = app(st.clone(), None);
    let (alice, bob) = (auth(1), auth(2));
    let url = |id: &str, action: &str| format!("/api/docs/{id}/{action}");

    // the actor x row grid: the action answers exactly what a PATCH of the same row answers
    for (who, label) in [(Some(&alice), "alice"), (Some(&bob), "bob"), (None, "anon")] {
        for (id, row) in [(&draft, "draft"), (&public, "public")] {
            let (crud, _) = send(
                &app,
                who,
                "PATCH",
                &format!("/api/docs/{id}"),
                Some(json!({"title": "same"})),
            )
            .await;
            // restore, so the grid is order-independent
            st.repo()
                .update_with::<Doc>(
                    id.parse().unwrap(),
                    Changeset::new().put(Doc::TITLE, "restored"),
                )
                .await
                .unwrap();
            let (act, body) = send(
                &app,
                who,
                "POST",
                &url(id, "retitle"),
                Some(json!({"title": "same"})),
            )
            .await;
            assert_eq!(act, crud, "{label} on {row}: {body}");
            st.repo()
                .update_with::<Doc>(
                    id.parse().unwrap(),
                    Changeset::new().put(Doc::TITLE, "restored"),
                )
                .await
                .unwrap();
        }
    }

    // the owner: 200 and the updated record, shaped like `show`
    let (status, body) = send(&app, Some(&alice), "POST", &url(&draft, "publish"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["published"], true);
    let (_, shown) = send(
        &app,
        Some(&alice),
        "GET",
        &format!("/api/docs/{draft}"),
        None,
    )
    .await;
    assert_eq!(body, shown, "the response is the show output");

    // a hidden row (bob, a fresh unpublished draft) is a 404, and unchanged
    let hidden = seed_doc(&st, 1, "hidden", false).await;
    let (status, _) = send(&app, Some(&bob), "POST", &url(&hidden, "publish"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!doc(&st, &hidden).await.published);
    // readable but refused: 403
    let (status, _) = send(
        &app,
        Some(&bob),
        "POST",
        &url(&public, "retitle"),
        Some(json!({"title": "mine"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(doc(&st, &public).await.title, "restored");
    // anonymous: the same 404 / 403 the read policy gives anonymous CRUD (never a 401 for a member)
    let (status, _) = send(&app, None, "POST", &url(&hidden, "publish"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(&app, None, "POST", &url(&public, "publish"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // missing row
    let ghost = Uuid::new_v4();
    let (status, _) = send(
        &app,
        Some(&alice),
        "POST",
        &url(&ghost.to_string(), "publish"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn arguments_are_validated_like_update_and_undeclared_ones_are_dropped() {
    let (_db, st) = state().await;
    let id = seed_doc(&st, 1, "draft", false).await;
    let app = app(st.clone(), None);
    let alice = auth(1);
    let url = |action: &str| format!("/api/docs/{id}/{action}");

    // 422 with update's envelope
    let (crud, crud_body) = send(
        &app,
        Some(&alice),
        "PATCH",
        &format!("/api/docs/{id}"),
        Some(json!({"title": "a title well past twelve"})),
    )
    .await;
    assert_eq!(crud, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = send(
        &app,
        Some(&alice),
        "POST",
        &url("retitle"),
        Some(json!({"title": "a title well past twelve"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, crud_body, "the same error envelope as update");
    assert_eq!(doc(&st, &id).await.title, "draft");

    // a required argument that is absent is a keyed 422, not a silent no-op
    let (status, body) = send(&app, Some(&alice), "POST", &url("retitle"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("title"), "{body}");
    // a value outside `one_of` is refused too
    let (status, _) = send(
        &app,
        Some(&alice),
        "POST",
        &url("refile"),
        Some(json!({"kind": "poem"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // undeclared keys are dropped: only `title` is cast; `published` and `owner_id` are not
    let (status, body) = send(
        &app,
        Some(&alice),
        "POST",
        &url("retitle"),
        Some(json!({"title": "renamed", "published": true, "owner_id": 2, "note": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let got = doc(&st, &id).await;
    assert_eq!(
        (
            got.title.as_str(),
            got.published,
            got.owner_id,
            got.note.clone()
        ),
        ("renamed", false, 1, None)
    );

    // a nullable argument may be left out, or sent null
    let (status, body) = send(
        &app,
        Some(&alice),
        "POST",
        &url("refile"),
        Some(json!({"kind": "spec", "note": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(doc(&st, &id).await.kind, "spec");

    // malformed bodies are a 400, not a 500
    let (status, _) = send_raw(
        &app,
        Some(&alice),
        "POST",
        &url("retitle"),
        Some("{not json"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send_raw(&app, Some(&alice), "POST", &url("retitle"), Some("[1]")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(
        &app,
        Some(&alice),
        "POST",
        &url("retitle"),
        Some(json!({"title": ["a"]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_owner_only_resource_hides_foreign_and_anonymous_callers_as_404() {
    let (_db, st) = state().await;
    let note = st
        .repo()
        .create_with::<Note>(Changeset::new().put(Note::OWNER_ID, 1_i64))
        .await
        .unwrap()
        .id;
    let app = app(st.clone(), None);
    let url = format!("/api/notes/{note}/finish");
    for who in [Some(auth(2)), None] {
        let (status, _) = send(&app, who.as_ref(), "POST", &url, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert!(!st.repo().fetch_or_404::<Note>(note).await.unwrap().done);
    let (status, body) = send(&app, Some(&auth(1)), "POST", &url, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["done"], true);
}

#[tokio::test]
async fn an_installed_edge_policy_is_the_first_gate_and_sees_the_custom_action() {
    let (_db, st) = state().await;
    let id = seed_doc(&st, 1, "draft", false).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = app(st.clone(), Some(shared(Closed(seen.clone()))));
    // the owner of a readable row is still refused at the edge, and the row is untouched
    let (status, _) = send(
        &app,
        Some(&auth(1)),
        "POST",
        &format!("/api/docs/{id}/publish"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!doc(&st, &id).await.published);
    assert_eq!(*seen.lock().unwrap(), vec!["Doc:Custom(\"publish\"):true"]);
    // even a hidden row answers the gate's 403 first (the same order as CRUD)
    let (status, _) = send(
        &app,
        Some(&auth(2)),
        "POST",
        &format!("/api/docs/{id}/publish"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_resource_without_an_actor_is_deny_by_default_like_crud() {
    let (_db, st) = state().await;
    let ticket = st
        .repo()
        .create_with::<Ticket>(Changeset::new().put(Ticket::TITLE, "t"))
        .await
        .unwrap()
        .id;
    let url = format!("/api/tickets/{ticket}/close");
    async fn closed(s: &AppState, ticket: Uuid) -> bool {
        s.repo().fetch_or_404::<Ticket>(ticket).await.unwrap().done
    }

    // no policy: refused, the row untouched, exactly as `PATCH` is
    let app_none = app(st.clone(), None);
    let (status, _) = send(&app_none, None, "POST", &url, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (crud, _) = send(
        &app_none,
        None,
        "DELETE",
        &format!("/api/tickets/{ticket}"),
        None,
    )
    .await;
    assert_eq!(crud, StatusCode::FORBIDDEN);
    assert!(!closed(&st, ticket).await);
    // a policy that refuses custom actions
    let app_crud = app(st.clone(), Some(shared(CrudOnly)));
    let (status, _) = send(&app_crud, None, "POST", &url, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!closed(&st, ticket).await);
    // an allowing policy runs it (as the trusted path: the policy is the gate)
    let app_all = app(st.clone(), Some(shared(AllowAll)));
    let (status, body) = send(&app_all, None, "POST", &url, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["done"], true);
}

#[tokio::test]
async fn edges_decide_which_routes_exist() {
    let (_db, st) = state().await;
    let id = seed_doc(&st, 1, "draft", false).await;
    let app = app(st.clone(), None);
    let alice = auth(1);
    let (status, _) = send(
        &app,
        Some(&alice),
        "POST",
        &format!("/api/docs/{id}/json_only"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for hidden in ["mcp_only", "html_only", "rust_only"] {
        let (status, _) = send(
            &app,
            Some(&alice),
            "POST",
            &format!("/api/docs/{id}/{hidden}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{hidden} has no JSON route");
    }
    // `/schema` lists what the edge serves, with each action's arguments
    let (_, schema) = send(&app, None, "GET", "/api/docs/schema", None).await;
    let actions = schema["actions"].as_array().unwrap();
    let names: Vec<&str> = actions
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    for want in ["publish", "retitle", "refile", "json_only"] {
        assert!(names.contains(&want), "{names:?}");
    }
    for gone in ["mcp_only", "html_only", "rust_only"] {
        assert!(!names.contains(&gone), "{names:?}");
    }
    let refile = actions.iter().find(|a| a["name"] == "refile").unwrap();
    assert_eq!(refile["typed"], true);
    assert_eq!(refile["edges"], json!(["html", "json", "mcp"]));
    let args = refile["args"].as_array().unwrap();
    assert_eq!(args[0]["name"], "kind");
    assert_eq!(args[0]["required"], true);
    assert_eq!(args[1]["name"], "note");
    assert_eq!(args[1]["required"], false);
    let json_only = actions.iter().find(|a| a["name"] == "json_only").unwrap();
    assert_eq!(json_only["edges"], json!(["json"]));
}

#[tokio::test]
async fn openapi_has_one_operation_per_action_built_from_the_argument_fields() {
    let doc = api().document(OpenApiInfo::default());
    let op = &doc["paths"]["/api/docs/{id}/publish"]["post"];
    assert_eq!(op["operationId"], "doc_publish");
    assert_eq!(op["description"], "Publish a draft so readers can see it.");
    assert_eq!(op["parameters"][0]["name"], "id");
    assert_eq!(op["parameters"][0]["schema"]["format"], "uuid");
    assert!(op.get("requestBody").is_none(), "no arguments, no body");
    assert_eq!(
        op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/DocOutput"
    );
    for code in ["403", "404", "422"] {
        assert!(op["responses"].get(code).is_some(), "{code}");
    }

    let refile = &doc["paths"]["/api/docs/{id}/refile"]["post"];
    assert_eq!(refile["operationId"], "doc_refile");
    let body = &refile["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(body["type"], "object");
    // required follows the "non-nullable arguments are required" rule; constraints carry over
    assert_eq!(body["required"], json!(["kind"]));
    assert_eq!(body["properties"]["kind"]["enum"], json!(["memo", "spec"]));
    assert_eq!(body["properties"]["note"]["maxLength"], 20);
    assert_eq!(
        body["properties"]["note"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(refile["requestBody"]["required"], true);
    let retitle = &doc["paths"]["/api/docs/{id}/retitle"]["post"]["requestBody"];
    assert_eq!(
        retitle["content"]["application/json"]["schema"]["properties"]["title"]["maxLength"],
        12
    );

    // the edges decide which operations exist
    assert!(doc["paths"]["/api/docs/{id}/json_only"]["post"].is_object());
    for hidden in ["mcp_only", "html_only", "rust_only"] {
        assert!(
            doc["paths"]
                .get(format!("/api/docs/{{id}}/{hidden}"))
                .is_none()
        );
    }

    // operation ids stay unique across every mount
    let mut ids: Vec<String> = Vec::new();
    for (_, item) in doc["paths"].as_object().unwrap() {
        for (_, op) in item.as_object().unwrap() {
            ids.push(op["operationId"].as_str().unwrap().to_string());
        }
    }
    let total = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), total, "{ids:?}");
}

#[tokio::test]
async fn the_same_resource_mounted_twice_keeps_operation_ids_unique() {
    let api = JsonApi::new()
        .resource::<Ticket>("/api/tickets")
        .resource::<Ticket>("/api/v2/tickets");
    let doc = api.document(OpenApiInfo::default());
    let first = doc["paths"]["/api/tickets/{id}/close"]["post"]["operationId"].clone();
    let second = doc["paths"]["/api/v2/tickets/{id}/close"]["post"]["operationId"].clone();
    assert_eq!(first, "ticket_close");
    assert_ne!(first, second);
}

#[tokio::test]
async fn a_body_must_be_json_like_patch_and_a_cross_site_post_is_refused() {
    let (_db, st) = state().await;
    let id = seed_doc(&st, 1, "draft", false).await;
    let app = app(st.clone(), None);
    let (cookie, token) = auth(1);
    let post = |uri: String, headers: Vec<(&'static str, String)>, body: &'static str| {
        let app = app.clone();
        async move {
            let mut req = Request::builder().method("POST").uri(uri);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            app.oneshot(req.body(Body::from(body)).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    let body = r#"{"title":"x"}"#;
    let retitle = format!("/api/docs/{id}/retitle");
    // `text/plain`, or no type at all, with a JSON body: 415, as PATCH answers
    for content_type in [Some("text/plain"), None] {
        let mut h = vec![("cookie", cookie.clone()), ("x-csrf-token", token.clone())];
        if let Some(ct) = content_type {
            h.push(("content-type", ct.to_string()));
        }
        let status = post(retitle.clone(), h.clone(), body).await;
        assert_eq!(
            status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{content_type:?}"
        );
        let mut req = Request::builder()
            .method("PATCH")
            .uri(format!("/api/docs/{id}"));
        for (k, v) in &h {
            req = req.header(*k, v);
        }
        let crud = app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap()
            .status();
        assert_eq!(status, crud, "{content_type:?}");
    }
    assert_eq!(doc(&st, &id).await.title, "draft");
    // `application/*+json` is JSON; an empty body needs no type
    let ok = post(
        retitle.clone(),
        vec![
            ("cookie", cookie.clone()),
            ("x-csrf-token", token.clone()),
            (
                "content-type",
                "application/merge-patch+json; charset=utf-8".into(),
            ),
        ],
        body,
    )
    .await;
    assert_eq!(ok, StatusCode::OK);
    let ok = post(
        format!("/api/docs/{id}/publish"),
        vec![("cookie", cookie.clone()), ("x-csrf-token", token.clone())],
        "",
    )
    .await;
    assert_eq!(ok, StatusCode::OK);
    // a cross-site POST carrying the session cookie: no token, or a cross-site origin, is a 403
    let missing = post(
        retitle.clone(),
        vec![
            ("cookie", cookie.clone()),
            ("content-type", "text/plain".into()),
        ],
        body,
    )
    .await;
    assert_eq!(missing, StatusCode::FORBIDDEN);
    let cross = post(
        retitle,
        vec![
            ("cookie", cookie),
            ("x-csrf-token", token),
            ("sec-fetch-site", "cross-site".into()),
            ("content-type", "application/json".into()),
        ],
        body,
    )
    .await;
    assert_eq!(cross, StatusCode::FORBIDDEN);
    assert_eq!(doc(&st, &id).await.title, "x");

    // the body is read before authorization, as PATCH's extractor reads it: an anonymous,
    // policy-less caller with a malformed request gets the same status on both routes
    let ticket = st
        .repo()
        .create_with::<Ticket>(Changeset::new().put(Ticket::TITLE, "t"))
        .await
        .unwrap()
        .id;
    for (content_type, body, want) in [
        (
            "text/plain",
            r#"{"level":"low"}"#,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        ("application/json", "{nope", StatusCode::BAD_REQUEST),
    ] {
        let h = vec![("content-type", content_type.to_string())];
        let action = post(format!("/api/tickets/{ticket}/relevel"), h, body).await;
        let crud = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/tickets/{ticket}"))
                    .header("content-type", content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status();
        assert_eq!((action, crud), (want, want), "{content_type}");
    }
}

#[tokio::test]
async fn action_operation_ids_never_repeat_a_crud_id_and_a_nullable_enum_admits_null() {
    let mounts = JsonApi::new().resource::<Ticket>("/api/tickets");
    let doc = mounts.document(OpenApiInfo::default());
    let crud = doc["paths"]["/api/tickets"]["get"]["operationId"].clone();
    let action = doc["paths"]["/api/tickets/{id}/list_0"]["post"]["operationId"].clone();
    assert_eq!(crud, "ticket_list_0");
    assert_ne!(action, crud);
    let level = &doc["paths"]["/api/tickets/{id}/relevel"]["post"]["requestBody"]["content"]["application/json"]
        ["schema"]["properties"]["level"];
    assert_eq!(level["type"], json!(["string", "null"]));
    assert_eq!(level["enum"], json!(["low", "high", null]));
}

#[tokio::test]
async fn schema_without_typed_actions_is_the_schema_as_it_serializes() {
    let (_db, st) = state().await;
    let app = JsonApi::new()
        .resource::<Plain>("/api/plains")
        .into_router()
        .with_state(st);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/plains/schema")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    assert_eq!(
        String::from_utf8(bytes.to_vec()).unwrap(),
        serde_json::to_string(Plain::resource_schema()).unwrap(),
        "field order included"
    );
}
