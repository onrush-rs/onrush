//! Sign-in required and refusal reasons through the MCP edge.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Resource, Result, actions, toasty};
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[rush(sign_in_required)]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    closed: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Ticket {
    #[policy(read)]
    fn visible(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(update)]
    fn editable(_actor: &Actor, ticket: &Ticket) -> Access {
        if ticket.closed {
            Access::deny_with("A closed ticket cannot change.")
        } else {
            Access::allow()
        }
    }

    #[policy(action = lock)]
    fn lockable(actor: &Actor, _ticket: &Ticket) -> Access {
        // `require_key`, and an argument that fills the English text.
        Access::require_key(
            matches!(actor, Actor::System),
            onrush_core::error::MessageKey::new(
                "tickets-lock-manager-only",
                "Only a { $role } can lock a ticket.",
            )
            .arg("role", "manager"),
        )
    }

    /// Lock a ticket (always refused, with a translatable reason).
    #[action]
    fn lock(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
    }

    /// Refuse with a base error.
    #[action]
    fn nag(&self) -> Result<Changeset<Self>> {
        Err(onrush_core::Error::invalid("Too many nags."))
    }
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

async fn rpc(app: &Router, user: Option<i64>, name: &str, args: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": args, "_meta": onrush_mcp::request_meta() } });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    if let Some(u) = user {
        req = req.header("cookie", cookie_for(u));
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
    let v: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap();
    v["result"].clone()
}

async fn setup(closed: bool) -> (Router, Uuid) {
    let state: AppState = onrush_test::app_state().register::<Ticket>().build().await;
    let id = state
        .repo()
        .create_with::<Ticket>(
            Changeset::new()
                .put(Ticket::TITLE, "t")
                .put(Ticket::CLOSED, closed)
                .put(Ticket::OWNER_ID, 1_i64),
        )
        .await
        .unwrap()
        .id;
    let app = Mcp::new("ux")
        .resource::<Ticket>()
        .routes("/mcp")
        .with_state(state);
    (app, id)
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn an_anonymous_mcp_call_is_refused_not_an_empty_list() {
    let (app, _) = setup(false).await;
    let listed = rpc(&app, None, "ticket_list", json!({})).await;
    assert_eq!(listed["isError"], true, "{listed}");
    assert!(
        text(&listed).contains("authentication required"),
        "{listed}"
    );
    let signed_in = rpc(&app, Some(1), "ticket_list", json!({})).await;
    assert_ne!(signed_in["isError"], true, "{signed_in}");
}

#[tokio::test]
async fn a_refusal_reason_is_the_tool_error_text() {
    let (app, id) = setup(true).await;
    let r = rpc(
        &app,
        Some(1),
        "ticket_update",
        json!({ "id": id.to_string(), "title": "x" }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("A closed ticket cannot change."), "{r}");
}

/// A keyed refusal is a tool error with the English default: MCP is a machine edge.
#[tokio::test]
async fn a_keyed_refusal_is_the_english_tool_error_text() {
    let (app, id) = setup(false).await;
    let r = rpc(
        &app,
        Some(1),
        "ticket_lock",
        json!({ "id": id.to_string() }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        text(&r).contains("Only a manager can lock a ticket."),
        "{r}"
    );
}

#[tokio::test]
async fn error_invalid_is_a_base_error() {
    let (app, id) = setup(false).await;
    let r = rpc(&app, Some(1), "ticket_nag", json!({ "id": id.to_string() })).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("Too many nags."), "{r}");
}

/// `sign_in_required` on a resource that no actor scope reaches: refused when it is mounted.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_mcp_plain_gated"]
#[rush(sign_in_required)]
struct PlainGated {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

#[test]
#[should_panic(expected = "has #[rush(sign_in_required)] but is not actor-aware")]
fn sign_in_required_on_a_trusted_resource_is_a_startup_panic() {
    let _ = Mcp::new("t").resource::<PlainGated>();
}
