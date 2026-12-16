use onrush::json::JsonApi;
use onrush::mcp::Mcp;
use onrush::prelude::*;
use onrush::web::authz::{AllowAll, shared};
use onrush::web::crud::DefaultPages;
use onrush_test::TestClient;
use serde_json::{Value, json};

#[onrush::resource(id = i64)]
struct Book {
    title: String,
    #[many_to_many(through = BookTag, editable)]
    tags: ManyToMany<Tag>,
}

#[onrush::resource(id = i64)]
struct Tag {
    #[rush(label)]
    name: String,
}

#[onrush::resource(id = i64)]
#[unique(book_id, tag_id)]
struct BookTag {
    #[index]
    book_id: i64,
    #[belongs_to(key = book_id, references = id)]
    book: BelongsTo<Book>,
    #[index]
    tag_id: i64,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
}

async fn app() -> Result<(TestClient, Repo)> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    repo.create_with::<Book>(Changeset::new().put(Book::TITLE, "Title"))
        .await?;
    for label in ["<One>", "Two"] {
        repo.create_with::<Tag>(Changeset::new().put(Tag::NAME, label))
            .await?;
    }
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let html = Router::<AppState>::new()
        .derived_resources::<Book, DefaultPages>("/books", &[])
        .derived_resources::<Tag, DefaultPages>("/tags", &[])
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let api = JsonApi::new()
        .resource::<Book>("/api/books")
        .resource_read_only::<Book>("/read/books")
        .into_router()
        .layer(Extension(shared(AllowAll)))
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    let locked = JsonApi::new()
        .resource::<Book>("/locked/books")
        .into_router()
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    let readonly = Mcp::new("read")
        .resource_read_only::<Book>()
        .routes("/read/mcp")
        .layer(Extension(shared(AllowAll)));
    let mcp = Mcp::new("links")
        .resource::<Book>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)));
    Ok((
        TestClient::new(
            html.merge(api).merge(locked).merge(mcp).merge(readonly),
            state,
        ),
        repo,
    ))
}
async fn mcp(client: &TestClient, path: &str, method: &str, params: Value) -> Value {
    let mut params = params;
    params["_meta"] = onrush::mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let headers = onrush::mcp::standard_headers(&body);
    let mut refs: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    refs.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
    let resp = client.request("POST", path, &refs, body.to_string()).await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    resp.json()["result"].clone()
}

#[tokio::test]
async fn separate_html_picker() -> Result<()> {
    let (client, repo) = app().await?;
    let page = client.get("/books/1/edit").await;
    page.assert_ok();
    assert!(page.text().contains("select multiple"), "{}", page.text());
    assert!(page.text().contains("&lt;One&gt;"));
    let fields = [
        ("_method", "patch"),
        ("_rush_relation", "tags"),
        ("_rush_ids", "1"),
        ("_rush_ids", "2"),
    ];
    let response = client.post_form("/books/1", &fields).await;
    assert_eq!(response.status(), 303, "{}", response.text());
    assert_eq!(repo.count::<BookTag>().await?, 2);
    client
        .post_form(
            "/books/1",
            &[
                ("_method", "patch"),
                ("title", "Mixed"),
                ("_rush_relation", "tags"),
            ],
        )
        .await
        .assert_status(400);
    let form = client.get("/books/1/edit").await;
    assert_eq!(form.text().matches(" selected").count(), 2);
    client
        .post_form("/books/1", &[("_method", "patch"), ("title", "New")])
        .await
        .assert_status(303);
    assert_eq!(repo.count::<BookTag>().await?, 2);
    client
        .post_form("/books/1", &fields[..2])
        .await
        .assert_status(303);
    assert_eq!(repo.count::<BookTag>().await?, 0);
    Ok(())
}

#[tokio::test]
async fn json_and_mcp_share_the_selection() -> Result<()> {
    let (client, repo) = app().await?;
    let url = "/api/books/1/relationships/tags";
    let headers = [("content-type", "application/json")];
    let put = client
        .request("PUT", url, &headers, json!({"ids":[2,1,1]}).to_string())
        .await;
    assert_eq!(put.status(), 200, "{}", put.text());
    assert_eq!(put.json(), json!({"ids":[1,2]}));
    client
        .request("PUT", url, &headers, json!({"ids":[3]}).to_string())
        .await
        .assert_status(422);
    client
        .request(
            "PUT",
            "/read/books/1/relationships/tags",
            &headers,
            json!({"ids":[]}).to_string(),
        )
        .await
        .assert_status(405);
    assert_eq!(
        client.get("/read/books/1/relationships/tags").await.json(),
        put.json()
    );
    let doc = onrush::json::openapi_document(
        &JsonApi::new().resource::<Book>("/books"),
        Default::default(),
    );
    assert!(doc["paths"]["/books/{id}/relationships/tags"]["put"]["requestBody"].is_object());
    let result = mcp(
        &client,
        "/mcp",
        "tools/call",
        json!({"name":"book_show_tags","arguments":{"id":1}}),
    )
    .await;
    assert_eq!(
        result["structuredContent"]["ids"],
        json!([1, 2]),
        "{result}"
    );
    let result = mcp(
        &client,
        "/mcp",
        "tools/call",
        json!({"name":"book_sync_tags","arguments":{"id":1,"ids":[2]}}),
    )
    .await;
    assert_eq!(result["structuredContent"]["ids"], json!([2]), "{result}");
    assert_eq!(repo.count::<BookTag>().await?, 1);
    assert_eq!(client.get(url).await.json(), json!({"ids":[2]}));
    let result = mcp(
        &client,
        "/mcp",
        "tools/call",
        json!({"name":"book_sync_tags","arguments":{"id":1,"ids":[]}}),
    )
    .await;
    assert_eq!(result["structuredContent"]["ids"], json!([]));
    assert_eq!(repo.count::<BookTag>().await?, 0);
    Ok(())
}

#[tokio::test]
async fn relationship_tools_and_routes_obey_the_mount() -> Result<()> {
    let (client, repo) = app().await?;
    let locked = "/locked/books/1/relationships/tags";
    client.get(locked).await.assert_status(403);
    client
        .request(
            "PUT",
            locked,
            &[("content-type", "application/json")],
            r#"{"ids":[1]}"#,
        )
        .await
        .assert_status(403);
    let tools = mcp(&client, "/read/mcp", "tools/list", json!({})).await;
    let names = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(names.contains(&"book_show_tags"));
    assert!(!names.contains(&"book_sync_tags"));
    assert_eq!(repo.count::<BookTag>().await?, 0);
    Ok(())
}

#[tokio::test]
async fn large_picker_keeps_selected_values_and_rejects_stale_saves() -> Result<()> {
    let (client, repo) = app().await?;
    repo.transaction(async |tx| {
        for i in 0..205 {
            tx.create_with::<Tag>(Changeset::new().put(Tag::NAME, format!("topic {i:03}")))
                .await?;
        }
        Ok(())
    })
    .await?;
    let fields = [
        ("_method", "patch"),
        ("_rush_relation", "tags"),
        ("_rush_previous", ""),
        ("_rush_ids", "207"),
    ];
    client
        .post_form("/books/1", &fields)
        .await
        .assert_status(303);
    let page = client.get("/books/1/edit").await;
    page.assert_ok()
        .assert_text_contains("_rush_search_tags")
        .assert_text_contains("selected>topic 204");
    let found = client
        .request(
            "GET",
            "/books/1/edit?_rush_search_tags=topic%20077&_rush_ids=207",
            &[("hx-request", "true")],
            "",
        )
        .await;
    found
        .assert_ok()
        .assert_text_contains("topic 077")
        .assert_text_contains("selected>topic 204");
    assert!(!found.text().contains("topic 078"));
    assert!(!found.text().contains("<form"));
    client
        .post_form("/books/1", &fields[..3])
        .await
        .assert_status(409);
    assert_eq!(repo.count::<BookTag>().await?, 1);
    Ok(())
}
