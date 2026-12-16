//! A9: doc comments on the struct and its fields reach the JSON `/schema` endpoint and
//! the OpenAPI document as `description`s.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use onrush_core::Config;
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

/// A blog article.
///
/// MAINTAINER-NOTE: drafts are visible only to their author. (Only the first paragraph
/// of a doc comment is published.)
#[derive(Clone, toasty::Model, Resource)]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    /// Headline shown
    /// in lists.
    #[rush(required, max_length = 140)]
    title: String,
    body: String,
    /// When it goes live.
    #[rush(datetime)]
    starts_at: i64,
    /// When it closes
    #[rush(datetime)]
    ends_at: i64,
}

/// Kept out of every schema.
///
/// Struct-level opt-out: neither this doc nor the fields' reach any edge.
#[derive(Clone, toasty::Model, Resource)]
#[rush(describe = false)]
struct Quiet {
    #[key]
    #[auto]
    id: Uuid,
    /// QUIET-FIELD-DOC maintainer note.
    secret_note: String,
}

// Deliberately undocumented (a plain comment, not a doc comment).
#[derive(Clone, toasty::Model, Resource)]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

#[test]
fn derive_reads_struct_and_field_docs_into_the_schema() {
    let schema = Article::resource_schema();
    assert_eq!(schema.description, Some("A blog article."));
    let title = schema.fields.iter().find(|f| f.name == "title").unwrap();
    assert_eq!(title.description, Some("Headline shown in lists."));
    let body = schema.fields.iter().find(|f| f.name == "body").unwrap();
    assert_eq!(body.description, None);
    // Queryable columns (which include the key) carry the same text.
    assert_eq!(
        schema.field_description("title"),
        Some("Headline shown in lists.")
    );
    // An undocumented resource stays byte-identical in JSON (no `description` keys).
    let plain = serde_json::to_value(Plain::resource_schema()).unwrap();
    assert!(plain.get("description").is_none(), "{plain}");
    assert!(plain["fields"][0].get("description").is_none(), "{plain}");
}

#[test]
fn openapi_components_carry_the_doc_text() {
    let doc = JsonApi::new()
        .resource::<Article>("/api/articles")
        .resource::<Plain>("/api/plain")
        .document(OpenApiInfo::default());
    let schemas = &doc["components"]["schemas"];
    for name in ["ArticleCreate", "ArticleUpdate", "ArticleOutput"] {
        assert_eq!(schemas[name]["description"], "A blog article.", "{name}");
        assert_eq!(
            schemas[name]["properties"]["title"]["description"], "Headline shown in lists.",
            "{name}"
        );
    }
    // The type hint for a datetime follows the author's sentence.
    let starts = schemas["ArticleCreate"]["properties"]["starts_at"]["description"]
        .as_str()
        .unwrap();
    assert!(starts.starts_with("When it goes live. "), "{starts}");
    assert!(starts.contains("epoch seconds"), "{starts}");
    // An author sentence without terminal punctuation gets a separator before the hint.
    let ends = schemas["ArticleCreate"]["properties"]["ends_at"]["description"]
        .as_str()
        .unwrap();
    assert!(ends.starts_with("When it closes. Date-time"), "{ends}");
    // Only the first paragraph is published.
    assert!(!doc.to_string().contains("MAINTAINER-NOTE"));
    // Undocumented: no description keys introduced.
    assert!(schemas["PlainCreate"].get("description").is_none());
    assert!(
        schemas["PlainCreate"]["properties"]["name"]
            .get("description")
            .is_none()
    );
}

#[tokio::test]
async fn schema_endpoint_serves_the_descriptions() {
    let repo = Repo::builder()
        .register::<Article>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let app = JsonApi::new()
        .resource::<Article>("/api/articles")
        .into_router()
        .with_state(state);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/articles/schema")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let schema: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(schema["description"], "A blog article.");
    assert_eq!(
        schema["fields"][0],
        json!({
            "name": "title", "type": "text",
            "constraints": ["required", {"max_len": 140}],
            "description": "Headline shown in lists.",
        })
    );
}

/// Says "hi" \ to */ readers: <b>not</b> HTML.
#[derive(Clone, toasty::Model, Resource)]
struct Guarded {
    #[key]
    #[auto]
    id: Uuid,
    /// PRIVATE-DOC: rotated nightly by the ops cron.
    #[rush(private)]
    api_token: String,
    /// HIDDEN-DOC: internal note for maintainers.
    #[doc(hidden)]
    note: String,
    /// Line one,
    /// line two.
    ///
    /// ```
    /// CODE-DOC never published
    /// ```
    label: String,
}

#[test]
fn describe_false_suppresses_struct_and_field_descriptions() {
    let schema = Quiet::resource_schema();
    assert_eq!(schema.description, None);
    assert_eq!(schema.field_description("secret_note"), None);
    let doc = JsonApi::new()
        .resource::<Quiet>("/api/quiet")
        .document(OpenApiInfo::default());
    let text = serde_json::to_string(&doc).unwrap();
    assert!(!text.contains("QUIET-FIELD-DOC"), "{text}");
    assert!(!text.contains("Kept out of every schema"), "{text}");
}

#[test]
fn private_and_hidden_docs_never_reach_any_edge_and_text_is_escaped() {
    let schema = serde_json::to_string(Guarded::resource_schema()).unwrap();
    let doc = JsonApi::new()
        .resource::<Guarded>("/api/guarded")
        .document(OpenApiInfo::default());
    let openapi = serde_json::to_string(&doc).unwrap();
    for (edge, text) in [("schema", &schema), ("openapi", &openapi)] {
        for leak in ["PRIVATE-DOC", "HIDDEN-DOC", "CODE-DOC"] {
            assert!(!text.contains(leak), "{edge} leaks {leak}: {text}");
        }
    }
    // Quotes, backslashes and `*/` survive the trip as data (serde escapes them).
    let want = "Says \"hi\" \\ to */ readers: <b>not</b> HTML.";
    assert_eq!(Guarded::resource_schema().description, Some(want));
    assert_eq!(
        doc["components"]["schemas"]["GuardedCreate"]["description"],
        want
    );
    assert_eq!(
        Guarded::resource_schema().field_description("label"),
        Some("Line one, line two.")
    );
}
