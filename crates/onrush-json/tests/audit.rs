//! The audit trail (ADR 0033) on the JSON edge. A resource that is not actor-aware is written
//! trusted as the caller, so every audit row names the caller, the delete included. The edge
//! never serves the trail.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::JsonApi;
use onrush_orm::audit::AuditActor;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_audit_prices"]
#[rush(audited)]
struct Price {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    amount: i64,
    #[rush(private)]
    cost: Option<String>,
}

fn app(state: AppState) -> axum::Router {
    JsonApi::new()
        .resource::<Price>("/api/prices")
        .into_router()
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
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

async fn send(
    app: &axum::Router,
    who: &(String, String),
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("cookie", &who.0)
                .header("X-CSRF-Token", &who.1)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn json_writes_name_the_caller() {
    let repo = Repo::builder()
        .register::<Price>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let st = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let app = app(st);
    let me = auth(4);

    let (status, body) = send(
        &app,
        &me,
        "POST",
        "/api/prices",
        json!({ "label": "Tea", "amount": 100 }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    let (status, body) = send(
        &app,
        &me,
        "PATCH",
        &format!("/api/prices/{id}"),
        json!({ "amount": 120 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("history").is_none() && body.get("audit").is_none());
    let (status, _) = send(&app, &me, "DELETE", &format!("/api/prices/{id}"), json!({})).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let log = repo.audit_log::<Price>(id).await.unwrap();
    let ops: Vec<&str> = log.iter().map(|e| e.operation.as_str()).collect();
    assert_eq!(ops, ["create", "update", "destroy"], "{log:?}");
    for entry in &log {
        assert_eq!(entry.actor, AuditActor::User("4".to_string()), "{entry:?}");
    }
}
