//! The generated `{resource}_list` tool: deterministic paging, `sort`/`filter` arguments,
//! and the fallback for a resource whose `Resource` impl is written by hand (no query
//! bridge to build a spec against).

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_mcp::Mcp;
use onrush_orm::serde::Serialize;
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionSpec, Actions, Changes, FieldSpec, FieldType, FromValue, Resource, ResourceSchema,
    Returns, toasty,
};
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;

// Ordering by the integer primary key is the subject of this file (`Post` and `Flag` are paged
// in key order, and ties resolve by it), so those two stay `i64` and run on the
// `TEST_DATABASE_URL` backend (SQLite when it is unset); the hand-written `Legacy` resource is incidental and is a `Uuid`.

#[derive(Clone, toasty::Model, Resource)]
#[table = "u1b_mcp_list_posts"]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    title: String,
    published: bool,
}

/// Indexed sort column: SQLite walks the index backwards for DESC and so returns ties
/// in reverse id order unless the primary key tiebreaker is applied.
#[derive(Clone, toasty::Model, Resource)]
#[table = "u1b_mcp_list_flags"]
struct Flag {
    #[key]
    #[auto]
    id: i64,
    #[index]
    on: bool,
}

/// A hand-written resource: CRUD glue only, no derive-generated query bridge.
#[derive(Debug, Serialize, toasty::Model)]
#[serde(crate = "onrush_orm::serde")]
#[table = "u1b_mcp_list_legacies"]
struct Legacy {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

impl Resource for Legacy {
    type Id = Uuid;

    fn permitted() -> &'static [&'static str] {
        &["name"]
    }

    fn resource_schema() -> &'static ResourceSchema {
        static LIST: [ActionSpec; 1] = [ActionSpec::new(
            "list",
            onrush_orm::ActionKind::Read,
            &[],
            false,
            Returns::Collection,
            false,
        )];
        static SCHEMA: ResourceSchema = ResourceSchema::new("Legacy")
            .with_fields(&[FieldSpec::new("name", FieldType::Text, &[])])
            .with_actions(&LIST);
        &SCHEMA
    }

    async fn rush_create(
        exec: &mut dyn toasty::Executor,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        Legacy::create()
            .name(onrush_orm::from_changes::<String>(changes, "name")?)
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_get(
        exec: &mut dyn toasty::Executor,
        id: Uuid,
    ) -> onrush_orm::Result<Option<Self>> {
        Legacy::filter_by_id(id)
            .first()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_list(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<Vec<Self>> {
        Legacy::all()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_update(
        exec: &mut dyn toasty::Executor,
        id: Uuid,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        let mut update = Legacy::filter_by_id(id).update();
        if let Some(v) = changes.get("name") {
            update = update.name(String::from_value(v)?);
        }
        update
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)?;
        Self::rush_get(exec, id)
            .await?
            .ok_or_else(|| onrush_orm::Error::not_found("Legacy not found"))
    }

    async fn rush_delete(exec: &mut dyn toasty::Executor, id: Uuid) -> onrush_orm::Result<bool> {
        let existed = Self::rush_get(exec, id).await?.is_some();
        if existed {
            Legacy::filter_by_id(id)
                .delete()
                .exec(exec)
                .await
                .map_err(onrush_orm::map_toasty_err)?;
        }
        Ok(existed)
    }

    async fn rush_count(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<u64> {
        Legacy::all()
            .count()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_find_unique(
        _exec: &mut dyn toasty::Executor,
        field: &str,
        _value: &str,
    ) -> onrush_orm::Result<Option<Self>> {
        Err(onrush_orm::Error::internal(format!(
            "no unique-field lookup for `{field}` on `Legacy`"
        )))
    }
}

impl Actions for Legacy {}

/// `None` = skip (PostgreSQL requested but the driver is not built in).
async fn state() -> Option<AppState> {
    common::backend_state(
        onrush_orm::Repo::builder()
            .register::<Post>()
            .register::<Legacy>()
            .register::<Flag>(),
        &[
            "u1b_mcp_list_posts",
            "u1b_mcp_list_legacies",
            "u1b_mcp_list_flags",
        ],
    )
    .await
}

/// Only the hand-written `Legacy` (a `Uuid` key). Its test runs on both backends, like
/// `state()` (with the `i64` `Post` and `Flag`).
async fn legacy_state() -> Option<AppState> {
    common::backend_state_uuid(
        onrush_orm::Repo::builder().register::<Legacy>(),
        &["u1b_mcp_list_legacies"],
    )
    .await
}

fn app(state: AppState) -> Router {
    Mcp::new("list-test")
        .resource::<Post>()
        .resource::<Legacy>()
        .resource::<Flag>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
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

fn titles(resp: &Value) -> Vec<String> {
    resp["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {resp}"))
        .iter()
        .map(|p| p["title"].as_str().unwrap().to_string())
        .collect()
}

async fn seeded() -> Option<Router> {
    let state = state().await?;
    for n in 0..7 {
        let params = [
            ("title".to_string(), format!("Post {n}")),
            ("published".to_string(), (n % 2 == 0).to_string()),
        ]
        .into();
        state.repo().create::<Post>(&params).await.unwrap();
    }
    Some(app(state))
}

#[tokio::test]
async fn paging_visits_every_row_once_in_primary_key_order() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(app) = seeded().await else { return };
    let mut seen = Vec::new();
    for page in 1..=4 {
        let resp = rpc(
            &app,
            call("post_list", json!({"page": page, "per_page": 2})),
        )
        .await;
        seen.extend(titles(&resp));
    }
    let expected: Vec<String> = (0..7).map(|n| format!("Post {n}")).collect();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn sort_and_filter_arguments_are_applied() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(app) = seeded().await else { return };
    let resp = rpc(
        &app,
        call(
            "post_list",
            json!({"filter": {"published": true}, "sort": "-title"}),
        ),
    )
    .await;
    assert_eq!(titles(&resp), ["Post 6", "Post 4", "Post 2", "Post 0"]);
    assert_eq!(resp["result"]["structuredContent"]["meta"]["total"], 4);

    // Ties in the sort resolve by id, so a page boundary inside a tie is stable.
    let by_flag = rpc(
        &app,
        call(
            "post_list",
            json!({"sort": "-published", "per_page": 2, "page": 2}),
        ),
    )
    .await;
    assert_eq!(titles(&by_flag), ["Post 4", "Post 6"]);
}

#[tokio::test]
async fn contains_filter_is_a_case_insensitive_substring_match() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(app) = seeded().await else { return };
    let resp = rpc(
        &app,
        call(
            "post_list",
            json!({"filter": {"title": {"contains": "ST 3"}}}),
        ),
    )
    .await;
    assert_eq!(titles(&resp), ["Post 3"]);
    // `%` is literal, not a wildcard.
    let resp = rpc(
        &app,
        call("post_list", json!({"filter": {"title": {"contains": "%"}}})),
    )
    .await;
    assert!(titles(&resp).is_empty(), "{resp}");
    // Unknown operators and non-text fields are tool errors.
    for filter in [
        json!({"title": {"starts": "P"}}),
        json!({"published": {"contains": "t"}}),
    ] {
        let resp = rpc(&app, call("post_list", json!({ "filter": filter }))).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
    }
}

#[tokio::test]
async fn unknown_sort_or_filter_fields_are_tool_errors() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(app) = seeded().await else { return };
    for args in [json!({"sort": "nope"}), json!({"filter": {"nope": 1}})] {
        let resp = rpc(&app, call("post_list", args)).await;
        assert_eq!(resp["result"]["isError"], true, "{resp}");
    }
    let resp = rpc(&app, call("post_list", json!({"filter": "published"}))).await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
}

#[tokio::test]
async fn list_schema_offers_sort_and_filter() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(app) = seeded().await else { return };
    let mut params = json!({});
    params["_meta"] = onrush_mcp::request_meta();
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params }),
    )
    .await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let list = tools.iter().find(|t| t["name"] == "post_list").unwrap();
    let props = &list["inputSchema"]["properties"];
    assert!(
        props["sort"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("-title"))
    );
    // Every field is `anyOf` an exact value and an operator object.
    let published = &props["filter"]["properties"]["published"]["anyOf"];
    assert_eq!(published[0]["type"], "boolean");
    assert_eq!(published[1]["properties"]["ne"]["type"], "boolean");
    assert!(published[1]["properties"].get("gt").is_none());
    // Text fields also accept `{"contains": "x"}`.
    let title = props["filter"]["properties"]["title"]["anyOf"]
        .as_array()
        .expect("title offers exact and contains");
    assert_eq!(title[0]["type"], "string");
    assert_eq!(title[1]["properties"]["contains"]["type"], "string");

    // A resource without a query bridge cannot honor page/per_page/sort/filter, so its
    // tool must not advertise them.
    let legacy = tools.iter().find(|t| t["name"] == "legacy_list").unwrap();
    let props = legacy["inputSchema"]["properties"].as_object().unwrap();
    for key in ["page", "per_page", "sort", "filter"] {
        assert!(!props.contains_key(key), "legacy_list advertises {key}");
    }
}

#[tokio::test]
async fn ties_on_an_indexed_sort_column_resolve_by_primary_key() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(state) = state().await else { return };
    for n in 0..8 {
        let params = [("on".to_string(), (n % 2 == 0).to_string())].into();
        state.repo().create::<Flag>(&params).await.unwrap();
    }
    let app = app(state);
    let mut ids = Vec::new();
    for page in 1..=4 {
        let resp = rpc(
            &app,
            call(
                "flag_list",
                json!({"sort": "-on", "per_page": 2, "page": page}),
            ),
        )
        .await;
        ids.extend(
            resp["result"]["structuredContent"]["items"]
                .as_array()
                .unwrap_or_else(|| panic!("no items in {resp}"))
                .iter()
                .map(|f| f["id"].as_i64().unwrap()),
        );
    }
    assert_eq!(ids, [1, 3, 5, 7, 2, 4, 6, 8]);
}

#[tokio::test]
async fn resource_without_a_query_bridge_still_lists() {
    let _guard = common::BACKEND_LOCK.lock().await;
    let Some(state) = legacy_state().await else {
        return;
    };
    for name in ["a", "b"] {
        let params = [("name".to_string(), name.to_string())].into();
        state.repo().create::<Legacy>(&params).await.unwrap();
    }
    let app = app(state);

    let resp = rpc(&app, call("legacy_list", json!({}))).await;
    assert_eq!(resp["result"]["isError"], false, "{resp}");
    let content = &resp["result"]["structuredContent"];
    assert_eq!(content["items"].as_array().unwrap().len(), 2);
    assert_eq!(content["meta"]["total"], 2);

    // Asking for a window or a sort the resource cannot honor is a clear error.
    let resp = rpc(&app, call("legacy_list", json!({"page": 2}))).await;
    assert_eq!(resp["result"]["isError"], true, "{resp}");
    assert!(resp.to_string().contains("no query bridge"), "{resp}");
}
