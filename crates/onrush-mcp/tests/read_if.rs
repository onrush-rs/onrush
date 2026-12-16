//! `#[rush(read_if = path::fn)]` (ADR 0042) on the MCP edge: a tool result has no key for a
//! column that the caller may not read, a filter or sort on it is the unknown-field error, a
//! write of it is dropped, and the tool schema says that the field has a read rule.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{Claims, Config};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_ri_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    role: String,
}

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_ri_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(read_if = managers)]
    supplier_note: String,
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> Router {
    Mcp::new("read-if")
        .resource::<Product>()
        .routes("/mcp")
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
        .with_state(state)
}

async fn cookie(state: &AppState, role: &str) -> String {
    let row = state
        .repo()
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "x")
                .put(Staff::ROLE, role),
        )
        .await
        .unwrap();
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, row.id.to_string());
    format!(
        "{}={}",
        onrush_web::session::cookie_name(false),
        s.sign(&Config::for_test().secret_key_base)
    )
}

async fn rpc(app: &Router, who: Option<&str>, method: &str, mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    if let Some(cookie) = who {
        req = req.header("cookie", cookie);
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

async fn call(app: &Router, who: Option<&str>, name: &str, args: Value) -> Value {
    rpc(
        app,
        who,
        "tools/call",
        json!({ "name": name, "arguments": args }),
    )
    .await
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

async fn seed(st: &AppState) -> Product {
    st.repo()
        .create_with::<Product>(
            Changeset::new()
                .put(Product::NAME, "Tea")
                .put(Product::SUPPLIER_NOTE, "pays late"),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_tool_result_has_no_key_for_a_column_the_caller_cannot_read() {
    let st = state().await;
    let app = app(st.clone());
    let row = seed(&st).await;
    let (boss, till) = (cookie(&st, "manager").await, cookie(&st, "cashier").await);

    for who in [None, Some(till.as_str())] {
        let list = call(&app, who, "product_list", json!({})).await;
        assert!(
            list["isError"].is_null() || list["isError"] == false,
            "{list}"
        );
        let body = text(&list);
        assert!(
            body.contains("Tea") && !body.contains("supplier_note"),
            "{body}"
        );
        assert!(!body.contains("pays late"), "{body}");
        let show = call(
            &app,
            who,
            "product_show",
            json!({ "id": row.id.to_string() }),
        )
        .await;
        assert!(!text(&show).contains("supplier_note"), "{}", text(&show));
    }
    let list = call(&app, Some(&boss), "product_list", json!({})).await;
    assert!(text(&list).contains("pays late"), "{}", text(&list));
    let show = call(
        &app,
        Some(&boss),
        "product_show",
        json!({ "id": row.id.to_string() }),
    )
    .await;
    assert!(text(&show).contains("pays late"), "{}", text(&show));
}

#[tokio::test]
async fn a_filter_or_sort_on_a_hidden_column_is_the_unknown_field_error() {
    let st = state().await;
    let app = app(st.clone());
    seed(&st).await;
    let (boss, till) = (cookie(&st, "manager").await, cookie(&st, "cashier").await);

    for args in [
        json!({ "filter": { "supplier_note": "pays late" } }),
        json!({ "filter": { "supplier_note": { "contains": "late" } } }),
        json!({ "sort": "supplier_note" }),
    ] {
        let denied = call(&app, Some(&till), "product_list", args.clone()).await;
        assert_eq!(denied["isError"], true, "{args}: {denied}");
        assert!(
            text(&denied).contains("not a sortable/filterable field"),
            "{}",
            text(&denied)
        );
        assert!(!text(&denied).contains("pays late"));
        let allowed = call(&app, Some(&boss), "product_list", args.clone()).await;
        assert!(
            allowed["isError"].is_null() || allowed["isError"] == false,
            "{args}: {allowed}"
        );
    }
}

#[tokio::test]
async fn a_caller_who_cannot_read_a_column_cannot_write_it() {
    let st = state().await;
    let app = app(st.clone());
    let (boss, till) = (cookie(&st, "manager").await, cookie(&st, "cashier").await);

    let made = call(
        &app,
        Some(&till),
        "product_create",
        json!({ "name": "Jam", "supplier_note": "forged" }),
    )
    .await;
    assert!(
        made["isError"].is_null() || made["isError"] == false,
        "{made}"
    );
    assert!(!text(&made).contains("supplier_note"), "{}", text(&made));
    let id: Uuid = serde_json::from_str::<Value>(&text(&made)).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let stored = st.repo().fetch::<Product>(id).await.unwrap().unwrap();
    assert_eq!(stored.supplier_note, "", "the cashier's note was dropped");

    let edited = call(
        &app,
        Some(&boss),
        "product_update",
        json!({ "id": id.to_string(), "supplier_note": "real" }),
    )
    .await;
    assert!(text(&edited).contains("real"), "{}", text(&edited));
    assert_eq!(
        st.repo()
            .fetch::<Product>(id)
            .await
            .unwrap()
            .unwrap()
            .supplier_note,
        "real"
    );
}

#[tokio::test]
async fn the_tool_schema_says_the_field_has_a_read_rule() {
    let st = state().await;
    let app = app(st);
    let listed = rpc(&app, None, "tools/list", json!({})).await;
    let tools = listed["tools"].as_array().unwrap();
    let find = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    let create = find("product_create");
    let note = create["inputSchema"]["properties"]["supplier_note"]["description"]
        .as_str()
        .unwrap();
    assert!(note.contains("may read this field"), "{note}");
    let list = find("product_list");
    let filter =
        list["inputSchema"]["properties"]["filter"]["properties"]["supplier_note"].to_string();
    assert!(filter.contains("may read this field"), "{filter}");
    let sort = list["inputSchema"]["properties"]["sort"]["description"]
        .as_str()
        .unwrap();
    assert!(sort.contains("read rule"), "{sort}");
    // A field with no rule has no note.
    let name = create["inputSchema"]["properties"]["name"].to_string();
    assert!(!name.contains("read"), "{name}");
}
