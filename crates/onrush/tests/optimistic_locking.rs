//! All three editors use the same precondition, even when a different edge made the last edit.
use onrush::json::{JsonApi, OpenApiInfo, openapi_document};
use onrush::mcp::Mcp;
use onrush::prelude::*;
use onrush::web::authz::{AllowAll, shared};
use onrush_test::TestClient;
use serde_json::{Value, json};

onrush::routes! {
    resources "/notes" => derived Note;
}

#[onrush::resource]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(lock_version)]
    revision: i64,
}

async fn rpc(client: &TestClient, method: &str, mut params: Value) -> Value {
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

#[tokio::test]
async fn stale_edits_across_html_json_and_mcp() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let note = repo
        .create_with(Changeset::new().put(Note::TITLE, "first"))
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let html = TestClient::new(
        routes().layer(from_fn_with_state(state.clone(), browser_pipeline)),
        state.clone(),
    );
    let api = JsonApi::new().resource::<Note>("/api/notes");
    let doc = openapi_document(&api, OpenApiInfo::default());
    let schemas = &doc["components"]["schemas"];
    assert_eq!(schemas["NoteUpdate"]["required"], json!(["revision"]));
    assert_eq!(
        schemas["NoteUpdate"]["properties"]["revision"]["type"],
        "integer"
    );
    assert!(
        schemas["NoteCreate"]["properties"]
            .get("revision")
            .is_none()
    );
    let api = TestClient::new(
        api.into_router()
            .layer(Extension(shared(AllowAll)))
            .layer(from_fn_with_state(state.clone(), api_pipeline)),
        state.clone(),
    );
    let mcp = TestClient::new(
        Mcp::new("edits")
            .resource::<Note>()
            .routes("/mcp")
            .layer(Extension(shared(AllowAll))),
        state,
    );
    let tools = rpc(&mcp, "tools/list", json!({})).await;
    let tool = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "note_update")
        .unwrap();
    assert_eq!(tool["inputSchema"]["required"], json!(["id", "revision"]));

    let url = format!("/notes/{}", note.id);
    let page = html.get(&format!("{url}/edit?revision=33")).await;
    page.assert_ok()
        .assert_text_contains("name=\"revision\" value=\"1\"");
    let endpoint = format!("/api{url}");
    let patch = |body: Value| {
        api.request(
            "PATCH",
            &endpoint,
            &[("content-type", "application/json")],
            body.to_string(),
        )
    };
    assert_eq!(patch(json!({"title":"missing"})).await.status(), 422);
    let ok = patch(json!({"title":"second", "revision":1})).await;
    assert_eq!(ok.status(), 200, "{}", ok.text());
    assert_eq!(ok.json()["revision"], 2);
    let stale = patch(json!({"title":"stale", "revision":1})).await;
    assert_eq!(stale.status(), 409);
    assert_eq!(stale.json()["code"], "conflict");
    let form = |revision| {
        [
            ("_method", "PATCH"),
            ("title", "from form"),
            ("revision", revision),
        ]
    };
    let stale = html.post_form(&url, &form("1")).await;
    assert_eq!(stale.status(), 409, "{}", stale.text());
    let edit = |version| json!({"name":"note_update","arguments":{"id":note.id, "title":"third", "revision":version}});
    let stale = rpc(&mcp, "tools/call", edit(1)).await;
    assert_eq!(stale["isError"], true, "{stale}");
    let ok = rpc(&mcp, "tools/call", edit(2)).await;
    assert_ne!(ok["isError"], true, "{ok}");
    html.post_form(&url, &form("3")).await.assert_redirect(&url);
    let stored = repo.fetch_or_404::<Note>(note.id).await.unwrap();
    assert_eq!(stored.title, "from form");
    assert_eq!(stored.revision, 4);
}
