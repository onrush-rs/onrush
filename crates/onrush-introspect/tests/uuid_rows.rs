//! K4: `execute_sql` renders a 16-byte BLOB as `x'<hex>'` only when its result column is a
//! uuid model field; every other blob (digests, nonces, keys) keeps its redaction.

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_introspect::IntrospectServer;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[index]
    owner_ref: Option<Uuid>,
}

/// Not a rush resource: a model with a 16-byte digest, which must stay redacted. Its key is a
/// uuid like `Doc`'s, so the id renders as `x'hex'` while the digest beside it stays redacted.
#[derive(toasty::Model)]
struct Token {
    #[key]
    #[auto]
    id: Uuid,
    digest: Vec<u8>,
}

/// The id of the one raw-inserted `tokens` row.
const TOKEN_ID: Uuid = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f60);

async fn app() -> (axum::Router, Doc) {
    let repo = Repo::builder()
        .register::<Doc>()
        .register::<Token>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let doc = repo
        .create::<Doc>(&BTreeMap::from([(
            "title".to_string(),
            "hello".to_string(),
        )]))
        .await
        .unwrap();
    {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(format!(
            "INSERT INTO tokens (id, digest) VALUES ({}, x'000102030405060708090a0b0c0d0e0f')",
            hex_of(TOKEN_ID)
        ))
        .exec(&mut conn)
        .await
        .unwrap();
    }
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    (
        IntrospectServer::new()
            .allow_in_production()
            .routes("/mcp")
            .with_state(state),
        doc,
    )
}

async fn sql(app: &axum::Router, query: &str) -> Value {
    let result = sql_raw(app, query).await;
    assert_eq!(result["isError"], json!(false), "tool errored: {result:?}");
    result["structuredContent"].clone()
}

async fn sql_raw(app: &axum::Router, query: &str) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "execute_sql", "arguments": { "query": query },
                    "_meta": onrush_mcp::request_meta() } });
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
    let resp: Value = serde_json::from_slice(&bytes).unwrap();
    resp["result"].clone()
}

fn hex_of(u: Uuid) -> String {
    format!("x'{}'", u.simple())
}

#[tokio::test]
async fn a_uuid_model_column_renders_as_a_pasteable_literal() {
    let (app, doc) = app().await;
    let want = json!(hex_of(doc.id));

    // explicit projection, qualified and aliased
    let out = sql(&app, "SELECT id, title FROM docs").await;
    assert_eq!(out["rows"], json!([{ "id": want, "title": "hello" }]));
    let out = sql(&app, "SELECT d.id AS doc FROM docs d").await;
    assert_eq!(out["rows"], json!([{ "doc": want }]));
    // a nullable uuid column is a uuid column too (NULL stays null)
    let out = sql(&app, "SELECT owner_ref FROM docs").await;
    assert_eq!(out["rows"], json!([{ "owner_ref": null }]));
    // SELECT * over one table: positional, each uuid column resolved by live column order
    let out = sql(&app, "SELECT * FROM docs").await;
    let row = out["rows"][0].as_array().unwrap();
    assert!(row.contains(&want), "got: {row:?}");

    // a comment between the table and its alias does not hide the alias
    let out = sql(&app, "SELECT d.id AS doc FROM docs /* the docs */ d").await;
    assert_eq!(out["rows"], json!([{ "doc": want }]));
    let out = sql(&app, "SELECT d.id AS doc FROM docs -- c\n d").await;
    assert_eq!(out["rows"], json!([{ "doc": want }]));

    // ...and the literal finds the row
    let found = sql(
        &app,
        &format!("SELECT title FROM docs WHERE id = {}", hex_of(doc.id)),
    )
    .await;
    assert_eq!(found["rows"], json!([{ "title": "hello" }]));
}

#[tokio::test]
async fn other_blobs_stay_redacted() {
    let (app, doc) = app().await;
    let redacted = json!("<binary 16 bytes>");

    // a 16-byte digest in a model table that is not a uuid column
    let out = sql(&app, "SELECT digest FROM tokens").await;
    assert_eq!(out["rows"], json!([{ "digest": redacted }]));
    let out = sql(&app, "SELECT * FROM tokens").await;
    assert_eq!(out["rows"], json!([[hex_of(TOKEN_ID), redacted]]));
    // an expression over a uuid column is not a uuid column
    let out = sql(&app, "SELECT CAST(id AS BLOB) AS e FROM docs").await;
    assert_eq!(out["rows"][0]["e"], redacted);
    // a join: the digest still resolves to its own (non-uuid) column, the uuid to its own
    let out = sql(&app, "SELECT digest, docs.id FROM tokens, docs").await;
    assert_eq!(
        out["rows"],
        json!([{ "digest": redacted, "id": hex_of(doc.id) }])
    );
    // a subquery's sources are too uncertain to name: never guess, stay redacted
    let out = sql(&app, "SELECT id FROM (SELECT id FROM docs)").await;
    assert_eq!(out["rows"], json!([{ "id": redacted }]));
    // a commented-out `from docs d` cannot unmask a digest either
    let out = sql(&app, "SELECT d.digest FROM tokens d -- , docs d\n").await;
    assert_eq!(out["rows"], json!([{ "digest": redacted }]));
    // a digest cannot be unmasked by naming a uuid table in a string literal
    let out = sql(&app, "SELECT digest FROM tokens WHERE 'from docs' = 'x'").await;
    assert!(out["rows"].as_array().unwrap().is_empty());
    let out = sql(&app, "SELECT digest FROM tokens WHERE 'from docs d' <> 'x'").await;
    assert_eq!(out["rows"], json!([{ "digest": redacted }]));
}

#[tokio::test]
async fn quoted_commas_and_comments_cannot_shift_the_uuid_flags() {
    let (app, doc) = app().await;
    let redacted = json!("<binary 16 bytes>");
    let _ = doc;
    // A comma inside a quoted alias or a comment must not misalign the flags: the digest
    // stays redacted and no neighbouring column is unmasked in its place.
    for q in [
        r#"SELECT 1 AS "a,b", digest, docs.id FROM tokens, docs"#,
        "SELECT 1 /* , */, digest, docs.id FROM tokens, docs",
        "SELECT 1 -- , \n, digest, docs.id FROM tokens, docs",
        "SELECT 1 AS `a,b`, digest, docs.id FROM tokens, docs",
        "SELECT 1 AS [a,b], digest, docs.id FROM tokens, docs",
    ] {
        let out = sql(&app, q).await;
        // Labelled (object) rows when the parse agrees with the row, positional otherwise.
        let row = &out["rows"][0];
        let (digest, id) = match row {
            Value::Object(o) => (o["digest"].clone(), o["id"].clone()),
            other => (other[1].clone(), other[2].clone()),
        };
        assert_eq!(digest, redacted, "{q}: {row:?}");
        assert!(id.as_str().unwrap().starts_with("x'"), "{q}: {row:?}");
    }
}

#[tokio::test]
async fn non_ascii_sql_never_panics_the_projection_parser() {
    let (app, _doc) = app().await;
    // A multi-byte character spanning byte 9 after `select` used to panic the parser
    // (valid and failing queries alike); Polish aliases and identifiers are normal here.
    let out = sql(&app, "select 1 as żółwżż").await;
    assert_eq!(out["rows"][0]["żółwżż"], json!(1), "{out:?}");
    let result = sql_raw(&app, "select żółwżż from docs").await;
    assert_eq!(result["isError"], json!(true), "{result:?}");
    let text = result.to_string();
    assert!(text.contains("SQL error"), "{text}");
}
