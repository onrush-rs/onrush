//! B5: MCP tools of a parent-scoped resource (`#[rush(parent)]`).
//!
//! Every tool of `Doc` takes a required `folder_id` argument (named after the key column). The
//! parent is read under its own scope first (a hidden or missing one is a tool error before the
//! child is touched), the key is stamped from the argument on create and never read from the
//! child's own fields, and show/update/destroy/actions match the child on it.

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
#[rush(workspace)]
struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    docs: onrush_orm::HasMany<Doc>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 30)]
    title: String,
    #[rush(readonly)]
    approved: bool,
    #[rush(parent)]
    #[index]
    folder_id: Uuid,
    #[rush(actor)]
    writer_id: i64,
    #[belongs_to(key = folder_id, references = id)]
    folder: onrush_orm::BelongsTo<Folder>,
}

#[actions]
impl Doc {
    /// Approve the doc.
    #[action]
    fn approve(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::APPROVED, true))
    }
}

/// A parent whose visibility is a `#[policy(read)]` filter: its owner's, or anyone's once public.
#[derive(Clone, toasty::Model, Resource)]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    public: bool,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    pins: onrush_orm::HasMany<Pin>,
}

#[actions]
impl Board {
    #[policy(read)]
    fn visible(actor: &onrush_orm::Actor) -> onrush_orm::Filter<Board> {
        onrush_orm::Filter::owned_by(actor).or(Board::PUBLIC.eq(true))
    }
}

/// A plain (not actor-aware) child: the parent's read policy is its only protection.
#[derive(Clone, toasty::Model, Resource)]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
    #[rush(readonly)]
    starred: bool,
    #[rush(parent)]
    #[index]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    board: onrush_orm::BelongsTo<Board>,
}

#[actions]
impl Pin {
    /// Star the pin.
    #[action]
    fn star(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Pin::STARRED, true))
    }
}

async fn board(state: &AppState, public: bool) -> Board {
    state
        .repo()
        .create_with::<Board>(
            Changeset::new()
                .put(Board::NAME, "b")
                .put(Board::PUBLIC, public)
                .put(Board::OWNER_ID, 2i64),
        )
        .await
        .unwrap()
}

async fn pin(state: &AppState, board: &Board, note: &str) -> Pin {
    state
        .repo()
        .create_with::<Pin>(
            Changeset::new()
                .put(Pin::NOTE, note)
                .put(Pin::BOARD_ID, board.id),
        )
        .await
        .unwrap()
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Folder>()
        .register::<Doc>()
        .register::<Board>()
        .register::<Pin>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> Router {
    Mcp::new("nested")
        .resource::<Doc>()
        .resource::<Pin>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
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

async fn rpc(app: &Router, user: i64, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("cookie", cookie_for(user));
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

async fn call(app: &Router, user: i64, name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    rpc(
        app,
        user,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }),
    )
    .await
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn payload(result: &Value) -> Value {
    assert_ne!(result["isError"], true, "{result}");
    serde_json::from_str(&text(result)).unwrap()
}

async fn folder(state: &AppState, name: &str, owner: i64) -> Folder {
    state
        .repo()
        .create_with::<Folder>(
            Changeset::new()
                .put(Folder::NAME, name)
                .put(Folder::OWNER_ID, owner),
        )
        .await
        .unwrap()
}

async fn doc(state: &AppState, folder: &Folder, title: &str, writer: i64) -> Doc {
    state
        .repo()
        .create_with::<Doc>(
            Changeset::new()
                .put(Doc::TITLE, title)
                .put(Doc::FOLDER_ID, folder.id)
                .put(Doc::WRITER_ID, writer),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn every_tool_takes_the_parent_id_as_a_required_argument() {
    let app = app(state().await);
    let mut list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    list["params"]["_meta"] = onrush_mcp::request_meta();
    let tools = rpc(&app, 1, list).await["tools"]
        .as_array()
        .unwrap()
        .clone();
    for name in [
        "doc_list",
        "doc_show",
        "doc_create",
        "doc_update",
        "doc_destroy",
        "doc_approve",
    ] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        let schema = &tool["inputSchema"];
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("folder_id")),
            "{name}: {schema}"
        );
        assert_eq!(
            schema["properties"]["folder_id"]["format"], "uuid",
            "{name}"
        );
    }
    // The key is the parent argument, never one of the child's writable fields.
    let create = tools.iter().find(|t| t["name"] == "doc_create").unwrap();
    assert_eq!(
        create["inputSchema"]["required"],
        json!(["folder_id", "title"])
    );
}

#[tokio::test]
async fn the_key_is_stamped_from_the_argument_and_never_from_fields() {
    let state = state().await;
    let app = app(state.clone());
    let mine = folder(&state, "mine", 1).await;
    let other = folder(&state, "other", 1).await;

    let created = payload(
        &call(
            &app,
            1,
            "doc_create",
            json!({ "folder_id": mine.id.to_string(), "title": "one" }),
        )
        .await,
    );
    assert_eq!(created["folder_id"], mine.id.to_string());
    let id = created["id"].as_str().unwrap().to_string();

    // A key smuggled in as a field is the same argument: it cannot name a second parent.
    let shown = payload(
        &call(
            &app,
            1,
            "doc_update",
            json!({ "folder_id": mine.id.to_string(), "id": id, "title": "two" }),
        )
        .await,
    );
    assert_eq!(
        (shown["title"].as_str(), shown["folder_id"].as_str()),
        (Some("two"), Some(mine.id.to_string().as_str()))
    );
    let moved = state
        .repo()
        .fetch::<Doc>(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.folder_id, mine.id);

    let listed = payload(
        &call(
            &app,
            1,
            "doc_list",
            json!({ "folder_id": mine.id.to_string() }),
        )
        .await,
    );
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    let listed = payload(
        &call(
            &app,
            1,
            "doc_list",
            json!({ "folder_id": other.id.to_string() }),
        )
        .await,
    );
    assert_eq!(listed["items"].as_array().unwrap().len(), 0);

    let approved = payload(
        &call(
            &app,
            1,
            "doc_approve",
            json!({ "folder_id": mine.id.to_string(), "id": id }),
        )
        .await,
    );
    assert_eq!(approved["approved"], true);
    // The argument is required.
    let missing = call(&app, 1, "doc_list", json!({})).await;
    assert_eq!(missing["isError"], true);
    assert!(text(&missing).contains("folder_id"), "{missing}");
}

#[tokio::test]
async fn a_hidden_or_missing_parent_is_a_tool_error_on_every_tool() {
    let state = state().await;
    let app = app(state.clone());
    let theirs = folder(&state, "bob's", 2).await;
    let their_doc = doc(&state, &theirs, "private", 2).await;
    let id = their_doc.id.to_string();

    for parent in [
        theirs.id.to_string(),
        Uuid::now_v7().to_string(),
        "nope".to_string(),
    ] {
        for (tool, args) in [
            ("doc_list", json!({})),
            ("doc_create", json!({ "title": "sneaky" })),
            ("doc_show", json!({ "id": id })),
            ("doc_update", json!({ "id": id, "title": "sneaky" })),
            ("doc_destroy", json!({ "id": id })),
            ("doc_approve", json!({ "id": id })),
        ] {
            let mut args = args;
            args["folder_id"] = json!(parent);
            let result = call(&app, 1, tool, args).await;
            assert_eq!(result["isError"], true, "{tool} under {parent}: {result}");
            assert!(
                text(&result).to_lowercase().contains("not found"),
                "{tool} under {parent}: {}",
                text(&result)
            );
        }
    }
    let still = state
        .repo()
        .fetch::<Doc>(their_doc.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((still.title.as_str(), still.approved), ("private", false));
    assert_eq!(state.repo().count::<Doc>().await.unwrap(), 1);
}

#[tokio::test]
async fn another_parents_child_is_not_found_through_a_visible_parent() {
    let state = state().await;
    let app = app(state.clone());
    let a = folder(&state, "a", 1).await;
    let b = folder(&state, "b", 1).await;
    let in_b = doc(&state, &b, "in b", 1).await;
    for (tool, extra) in [
        ("doc_show", json!({})),
        ("doc_update", json!({ "title": "moved" })),
        ("doc_destroy", json!({})),
        ("doc_approve", json!({})),
    ] {
        let mut args = extra;
        args["folder_id"] = json!(a.id.to_string());
        args["id"] = json!(in_b.id.to_string());
        let result = call(&app, 1, tool, args).await;
        assert_eq!(result["isError"], true, "{tool}: {result}");
    }
    let still = state.repo().fetch::<Doc>(in_b.id).await.unwrap().unwrap();
    assert_eq!(
        (still.title.as_str(), still.folder_id, still.approved),
        ("in b", b.id, false)
    );
}

// The child's own scope must not be what hides it: the doc is *mine* (writer 1) but its folder
// is not (owner 2), so only the parent read makes every tool "not found".
#[tokio::test]
async fn my_own_child_under_a_parent_i_cannot_read_is_not_found_on_every_tool() {
    let state = state().await;
    let app = app(state.clone());
    let theirs = folder(&state, "bob's", 2).await;
    let mine = doc(&state, &theirs, "mine", 1).await;
    let id = mine.id.to_string();
    for (tool, mut args) in [
        ("doc_list", json!({})),
        ("doc_create", json!({ "title": "sneaky" })),
        ("doc_show", json!({ "id": id })),
        ("doc_update", json!({ "id": id, "title": "sneaky" })),
        ("doc_destroy", json!({ "id": id })),
        ("doc_approve", json!({ "id": id })),
    ] {
        args["folder_id"] = json!(theirs.id.to_string());
        let result = call(&app, 1, tool, args).await;
        assert_eq!(result["isError"], true, "{tool}: {result}");
        assert!(
            text(&result).to_lowercase().contains("not found"),
            "{tool}: {result}"
        );
    }
    let still = state.repo().fetch::<Doc>(mine.id).await.unwrap().unwrap();
    assert_eq!((still.title.as_str(), still.approved), ("mine", false));
    assert_eq!(state.repo().count::<Doc>().await.unwrap(), 1);
}

// A parent's `#[policy(read)]` guards a plain child on every tool.
#[tokio::test]
async fn a_parent_read_policy_guards_a_plain_child_on_every_tool() {
    let state = state().await;
    let app = app(state.clone());
    let private = board(&state, false).await;
    let public = board(&state, true).await;
    let hidden = pin(&state, &private, "hidden").await;
    let open = pin(&state, &public, "open").await;
    let id = hidden.id.to_string();
    for (tool, mut args) in [
        ("pin_list", json!({})),
        ("pin_create", json!({ "note": "sneaky" })),
        ("pin_show", json!({ "id": id })),
        ("pin_update", json!({ "id": id, "note": "sneaky" })),
        ("pin_destroy", json!({ "id": id })),
        ("pin_star", json!({ "id": id })),
    ] {
        args["board_id"] = json!(private.id.to_string());
        let result = call(&app, 1, tool, args).await;
        assert_eq!(result["isError"], true, "{tool}: {result}");
    }
    let still = state.repo().fetch::<Pin>(hidden.id).await.unwrap().unwrap();
    assert_eq!((still.note.as_str(), still.starred), ("hidden", false));
    assert_eq!(state.repo().count::<Pin>().await.unwrap(), 2);

    let shown = call(
        &app,
        1,
        "pin_show",
        json!({ "board_id": public.id.to_string(), "id": open.id.to_string() }),
    )
    .await;
    assert_eq!(payload(&shown)["note"], "open");
    let crossed = call(
        &app,
        1,
        "pin_show",
        json!({ "board_id": public.id.to_string(), "id": id }),
    )
    .await;
    assert_eq!(crossed["isError"], true, "{crossed}");
    let owner = call(
        &app,
        2,
        "pin_show",
        json!({ "board_id": private.id.to_string(), "id": id }),
    )
    .await;
    assert_eq!(payload(&owner)["note"], "hidden");
}

// ADR 0020: a parent-scoped child that is not actor-aware is **read** under its parent's read
// rule with no edge `Policy`, as on the JSON edge. No rule says who may write it, so its write
// tools stay deny-by-default, for the board's owner too.
#[tokio::test]
async fn a_plain_child_is_read_under_its_parent_but_not_written_without_a_policy() {
    let state = state().await;
    let app = Mcp::new("nested")
        .resource::<Pin>()
        .routes("/mcp")
        .with_state(state.clone());
    let private = board(&state, false).await;
    let public = board(&state, true).await;
    let hidden = pin(&state, &private, "hidden").await;
    let open = pin(&state, &public, "open").await;
    let at = |b: &Board, p: &Pin| json!({ "board_id": b.id.to_string(), "id": p.id.to_string() });
    let shown = call(&app, 1, "pin_show", at(&public, &open)).await;
    assert_eq!(payload(&shown)["note"], "open");
    let listed = call(
        &app,
        1,
        "pin_list",
        json!({ "board_id": public.id.to_string() }),
    )
    .await;
    assert_eq!(listed["isError"], false, "{listed}");
    let denied = call(&app, 1, "pin_show", at(&private, &hidden)).await;
    assert_eq!(denied["isError"], true, "{denied}");
    for user in [1, 2] {
        for (tool, args) in [
            (
                "pin_create",
                json!({ "board_id": public.id.to_string(), "note": "sneaky" }),
            ),
            ("pin_update", {
                let mut a = at(&public, &open);
                a["note"] = json!("sneaky");
                a
            }),
            ("pin_destroy", at(&public, &open)),
            ("pin_star", at(&public, &open)),
        ] {
            let refused = call(&app, user, tool, args).await;
            assert_eq!(refused["isError"], true, "{tool}: {refused}");
        }
    }
    let still = state.repo().fetch::<Pin>(open.id).await.unwrap().unwrap();
    assert_eq!(still.note, "open");
    assert_eq!(state.repo().count::<Pin>().await.unwrap(), 2);
}
