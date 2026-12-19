//! K4, PostgreSQL lane: a native `uuid` column shows as its text form through
//! `execute_sql` (the driver already types it), while a `bytea` column (a digest, a nonce)
//! stays redacted. Opt-in by environment like `onrush-orm`'s `postgres.rs`: set
//! `TEST_DATABASE_URL` and build with `--features onrush-orm/postgres`.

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
#[table = "ur_docs"]
struct UrDoc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[derive(toasty::Model)]
#[table = "ur_tokens"]
struct UrToken {
    #[key]
    #[auto]
    id: Uuid,
    digest: Vec<u8>,
}

async fn exec(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn sql(app: &axum::Router, query: &str) -> Value {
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
    let result = &resp["result"];
    assert_eq!(result["isError"], json!(false), "tool errored: {result:?}");
    result["structuredContent"].clone()
}

#[tokio::test]
async fn a_native_uuid_shows_as_text_and_bytea_stays_redacted_on_postgres() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    let repo = match Repo::builder()
        .register::<UrDoc>()
        .register::<UrToken>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return;
        }
        Err(e) => panic!("could not connect to TEST_DATABASE_URL: {e}"),
    };
    exec(&repo, "DROP TABLE IF EXISTS ur_docs CASCADE").await;
    exec(&repo, "DROP TABLE IF EXISTS ur_tokens CASCADE").await;
    repo.sync_schema().await.unwrap();
    let doc = repo
        .create::<UrDoc>(&BTreeMap::from([(
            "title".to_string(),
            "hello".to_string(),
        )]))
        .await
        .unwrap();
    exec(
        &repo,
        "INSERT INTO ur_tokens (id, digest) VALUES ('0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60'::uuid, decode('000102030405060708090a0b0c0d0e0f', 'hex'))",
    )
    .await;
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Development;
    let state = AppState::new(&config, repo.clone(), PubSub::new());
    let plan =
        onrush_introspect::explain_query(&state, "SELECT id FROM ur_docs WHERE title = 'hello'")
            .await
            .unwrap();
    assert!(plan["rows"].to_string().contains("ur_docs"), "{plan}");
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let app = IntrospectServer::new()
        .allow_in_production()
        .routes("/mcp")
        .with_state(state);

    let out = sql(&app, "SELECT id, title FROM ur_docs").await;
    assert_eq!(
        out["rows"],
        json!([{ "id": doc.id.to_string(), "title": "hello" }])
    );
    let out = sql(&app, "SELECT digest FROM ur_tokens").await;
    assert_eq!(out["rows"], json!([{ "digest": "<binary 16 bytes>" }]));

    exec(&repo, "DROP TABLE IF EXISTS ur_docs CASCADE").await;
    exec(&repo, "DROP TABLE IF EXISTS ur_tokens CASCADE").await;
}
