//! `#[rush(operations(..))]`: a resource that leaves a CRUD operation out of the list has no
//! route, tool or control for it on any generated edge (derived HTML, JSON, MCP), while Rust
//! code (`repo.destroy`) still runs it.

use onrush::json::JsonApi;
use onrush::mcp::Mcp;
use onrush::prelude::*;
use onrush::web::authz::{AllowAll, shared};
use onrush::web::crud::DefaultPages;
use onrush_test::TestClient;
use serde_json::{Value, json};

/// A ledger entry: readable and appendable, never edited and never deleted.
#[onrush::resource]
#[rush(operations(list, show, create))]
struct Entry {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    memo: String,
}

/// A read-only list: no create, update or destroy on any edge.
#[onrush::resource]
#[rush(operations(list, show))]
struct Notice {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    memo: String,
}

/// Write-only: a drop box takes entries and shows none of them.
#[onrush::resource]
#[rush(operations(create))]
struct DropBox {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    memo: String,
}

/// The same fields with every operation, as the control.
#[onrush::resource]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    memo: String,
}

async fn app() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Entry>()
        .register::<Plain>()
        .register::<Notice>()
        .register::<DropBox>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let html = Router::<AppState>::new()
        .derived_resources::<Entry, DefaultPages>("/entries", &[])
        .derived_resources::<Plain, DefaultPages>("/plains", &[])
        .derived_resources_live_any::<Notice, DefaultPages>("/notices", &[])
        .derived_resources_live_any::<DropBox, DefaultPages>("/drop_boxes", &[])
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let api = JsonApi::new()
        .resource::<Entry>("/api/entries")
        .resource::<Plain>("/api/plains")
        .into_router()
        .layer(Extension(shared(AllowAll)))
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    let mcp = Mcp::new("operations")
        .resource::<Entry>()
        .resource::<Plain>()
        .resource::<Notice>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)));
    let router = html.merge(api).merge(mcp);
    (TestClient::new(router, state), repo)
}

async fn mcp(client: &TestClient, method: &str, params: Value) -> Value {
    let mut params = params;
    params["_meta"] = onrush::mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let headers = onrush::mcp::standard_headers(&body);
    let mut refs: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    refs.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
    let resp = client
        .request("POST", "/mcp", &refs, body.to_string())
        .await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    resp.json()["result"].clone()
}

#[test]
fn the_schema_lists_only_the_exposed_operations() {
    let names = |schema: &onrush::orm::ResourceSchema| {
        schema
            .actions
            .iter()
            .filter(|a| a.projected())
            .map(|a| a.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(Entry::resource_schema()), ["create", "list", "show"]);
    assert_eq!(
        names(Plain::resource_schema()),
        ["create", "list", "show", "update", "destroy"]
    );
    let json = onrush::orm::schema_json(Entry::resource_schema());
    let listed: Vec<&str> = json["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["create", "list", "show"]);
}

#[tokio::test]
async fn mcp_lists_only_the_exposed_tools() {
    let (client, _repo) = app().await;
    let result = mcp(&client, "tools/list", json!({})).await;
    let names: Vec<&str> = result["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for tool in ["entry_list", "entry_show", "entry_create"] {
        assert!(names.contains(&tool), "{names:?}");
    }
    for tool in ["entry_update", "entry_destroy"] {
        assert!(!names.contains(&tool), "{tool} is listed: {names:?}");
    }
    for tool in ["plain_update", "plain_destroy"] {
        assert!(names.contains(&tool), "{names:?}");
    }
}

#[tokio::test]
async fn json_serves_only_the_exposed_verbs() {
    let (client, repo) = app().await;
    let created = client
        .post_json("/api/entries", &json!({ "memo": "opening balance" }))
        .await;
    assert_eq!(created.status(), 201, "{}", created.text());
    let id = created.json()["id"].as_str().unwrap().to_string();
    client.get("/api/entries").await.assert_ok();
    client.get(&format!("/api/entries/{id}")).await.assert_ok();
    // No route for the others: `405` on the member path, whatever the policy says.
    let put = client
        .request(
            "PUT",
            &format!("/api/entries/{id}"),
            &[("content-type", "application/json")],
            json!({ "memo": "edited" }).to_string(),
        )
        .await;
    assert_eq!(put.status(), 405, "{}", put.text());
    let delete = client
        .request("DELETE", &format!("/api/entries/{id}"), &[], String::new())
        .await;
    assert_eq!(delete.status(), 405, "{}", delete.text());
    assert_eq!(
        repo.fetch::<Entry>(created.json()["id"].as_str().unwrap().parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .memo,
        "opening balance"
    );
    // The control resource keeps its routes.
    let plain = client
        .post_json("/api/plains", &json!({ "memo": "x" }))
        .await;
    let pid = plain.json()["id"].as_str().unwrap().to_string();
    let delete = client
        .request("DELETE", &format!("/api/plains/{pid}"), &[], String::new())
        .await;
    assert_eq!(delete.status(), 204, "{}", delete.text());
    // OpenAPI lists what the router serves.
    let doc = onrush::json::openapi_document(
        &JsonApi::new().resource::<Entry>("/api/entries"),
        onrush::json::OpenApiInfo::default(),
    );
    let member = &doc["paths"]["/api/entries/{id}"];
    assert!(member.get("get").is_some(), "{member}");
    assert!(
        member.get("put").is_none() && member.get("delete").is_none(),
        "{member}"
    );
}

#[tokio::test]
async fn derived_pages_have_no_route_or_control_for_the_rest() {
    let (client, repo) = app().await;
    let entry = repo
        .create_with::<Entry>(Changeset::new().put(Entry::MEMO, "opening"))
        .await
        .unwrap();
    client.get("/entries").await.assert_ok();
    let page = client.get(&format!("/entries/{}", entry.id)).await;
    page.assert_ok();
    let html = page.text();
    // The href is escaped (`&#x2f;`): match the link text.
    assert!(!html.contains(">Edit</a>"), "an edit link: {html}");
    assert!(!html.contains("_method"), "a delete form: {html}");
    client.get("/entries/new").await.assert_ok();
    client
        .get(&format!("/entries/{}/edit", entry.id))
        .await
        .assert_status(404);
    client
        .submit(
            "patch",
            &format!("/entries/{}", entry.id),
            &[("memo", "edited")],
        )
        .await
        .assert_status(404);
    client
        .submit("delete", &format!("/entries/{}", entry.id), &[])
        .await
        .assert_status(404);
    // The control resource shows the link that the assertion above looks for.
    let plain = repo
        .create_with::<Plain>(Changeset::new().put(Plain::MEMO, "x"))
        .await
        .unwrap();
    let shown = client.get(&format!("/plains/{}", plain.id)).await;
    assert!(shown.text().contains(">Edit</a>"), "{}", shown.text());
    // Rust code is not an edge: it still destroys.
    assert!(repo.destroy::<Entry>(entry.id).await.unwrap());
}

#[tokio::test]
async fn mcp_refuses_a_call_of_a_hidden_tool_by_name() {
    let (client, repo) = app().await;
    let entry = repo
        .create_with::<Entry>(Changeset::new().put(Entry::MEMO, "opening"))
        .await
        .unwrap();
    // `tools/list` omits the tool; a client that calls it by name anyway is refused.
    for (tool, args) in [
        ("entry_destroy", json!({ "id": entry.id.to_string() })),
        (
            "entry_update",
            json!({ "id": entry.id.to_string(), "memo": "edited" }),
        ),
    ] {
        let mut params = json!({ "name": tool, "arguments": args });
        params["_meta"] = onrush::mcp::request_meta();
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
        let headers = onrush::mcp::standard_headers(&body);
        let mut refs: Vec<(&str, &str)> = vec![("content-type", "application/json")];
        refs.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
        let resp = client
            .request("POST", "/mcp", &refs, body.to_string())
            .await;
        let out = resp.json();
        assert!(
            out.get("error").is_some() || out["result"]["isError"] == json!(true),
            "{tool} was served: {out}"
        );
    }
    let stored = repo.fetch::<Entry>(entry.id).await.unwrap().unwrap();
    assert_eq!(stored.memo, "opening");
}

#[tokio::test]
async fn a_trusted_index_without_create_has_no_new_button() {
    let (client, repo) = app().await;
    let notice = repo
        .create_with::<Notice>(Changeset::new().put(Notice::MEMO, "hello"))
        .await
        .unwrap();
    let page = client.get("/notices").await;
    page.assert_ok();
    let html = page.text();
    assert!(!html.contains(">New notice</a>"), "a New button: {html}");
    client.get("/notices/new").await.assert_status(404);
    client
        .submit("post", "/notices", &[("memo", "x")])
        .await
        .assert_status(404);
    // The control resource keeps its button.
    let plain = client.get("/plains").await;
    assert!(plain.text().contains(">New plain</a>"), "{}", plain.text());
    let _ = notice;
}

#[tokio::test]
async fn a_live_stream_follows_list_and_show() {
    let (client, repo) = app().await;
    let drop_box = repo
        .create_with::<DropBox>(Changeset::new().put(DropBox::MEMO, "secret"))
        .await
        .unwrap();
    client.get("/drop_boxes").await.assert_status(404);
    client.get("/drop_boxes/live").await.assert_status(404);
    client
        .get(&format!("/drop_boxes/{}/live", drop_box.id))
        .await
        .assert_status(404);
    // A resource that exposes both keeps its streams: `crates/onrush-web/tests/derived_live.rs`.
}
