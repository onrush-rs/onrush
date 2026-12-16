//! Sign-in required and refusal reasons through the JSON API.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_core::error::MessageKey;
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, Actor, Changeset, Filter, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Everyone who signs in may read a ticket. Anonymous callers are refused.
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
    // A read policy that lets everyone through: without `sign_in_required`, an anonymous
    // caller would get a 200 here.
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

    #[policy(destroy)]
    fn removable(_actor: &Actor, _ticket: &Ticket) -> Access {
        Access::deny()
    }

    #[policy(action = lock)]
    fn lockable(actor: &Actor, _ticket: &Ticket) -> Access {
        // `require_key`, and an argument that fills the English text.
        Access::require_key(
            matches!(actor, Actor::System),
            MessageKey::new(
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

    /// Refuse with a translatable base error.
    #[action]
    fn nag_key(&self) -> Result<Changeset<Self>> {
        Err(onrush_core::Error::invalid_key(MessageKey::new(
            "tickets-too-many-nags",
            "Too many nags.",
        )))
    }

    /// Close a ticket.
    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::CLOSED, true))
    }

    /// Refuse with a base error.
    #[action]
    fn nag(&self) -> Result<Changeset<Self>> {
        Err(onrush_core::Error::invalid("Too many nags."))
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn app(state: AppState) -> axum::Router {
    JsonApi::new()
        .resource::<Ticket>("/api/tickets")
        .into_router()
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
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("cookie", &who.0).header("X-CSRF-Token", &who.1);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed(state: &AppState, closed: bool) -> String {
    state
        .repo()
        .create_with::<Ticket>(
            Changeset::new()
                .put(Ticket::TITLE, "t")
                .put(Ticket::CLOSED, closed)
                .put(Ticket::OWNER_ID, 1),
        )
        .await
        .unwrap()
        .id
        .to_string()
}

#[tokio::test]
async fn an_anonymous_json_call_is_401_not_an_empty_list() {
    let st = state().await;
    let id = seed(&st, false).await;
    let app = app(st);
    let (status, body) = send(&app, None, "GET", "/api/tickets", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], "unauthorized");
    let (status, _) = send(&app, None, "GET", &format!("/api/tickets/{id}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A signed-in user reads the list as before.
    let who = auth(1);
    let (status, body) = send(&app, Some(&who), "GET", "/api/tickets", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_refusal_reason_is_the_403_error_text() {
    let st = state().await;
    let closed = seed(&st, true).await;
    let open = seed(&st, false).await;
    let app = app(st);
    let who = auth(1);
    let (status, body) = send(
        &app,
        Some(&who),
        "PATCH",
        &format!("/api/tickets/{closed}"),
        Some(json!({"title": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "A closed ticket cannot change.");
    // A bare `deny()` keeps the generic text.
    let (status, body) = send(
        &app,
        Some(&who),
        "DELETE",
        &format!("/api/tickets/{open}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "not permitted");
}

#[tokio::test]
async fn error_invalid_is_a_base_422() {
    let st = state().await;
    let id = seed(&st, false).await;
    let app = app(st);
    let who = auth(1);
    let (status, body) = send(
        &app,
        Some(&who),
        "POST",
        &format!("/api/tickets/{id}/nag"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("_base"), "{body}");
    assert!(body.to_string().contains("Too many nags."), "{body}");
}

/// `sign_in_required` on a resource that no actor scope reaches: this edge would read it
/// trusted, so the flag would refuse nobody. The mount refuses it at startup.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ux_json_plain_gated"]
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
    let _ = JsonApi::new().resource::<PlainGated>("/api/plain");
}

/// A Polish catalogue that translates every message id. Used to prove that the machine edge
/// ignores it.
fn polish_everything(_head: &onrush_web::RequestHead) -> Option<onrush_web::error::ErrorLocale> {
    Some(
        onrush_web::error::ErrorLocale::new("pl", |_| Some("PL".to_string()))
            .with_messages(|_, _| Some("PL".to_string())),
    )
}

/// JSON is a machine edge: the messages stay English, whatever the request locale is, and the
/// `code` and the field names are stable. The message keys do not change the wire form.
#[tokio::test]
async fn json_messages_stay_english_with_stable_codes_under_a_locale() {
    let st = state()
        .await
        .error_pages(onrush_web::error_pages::from_fn(|_, _| None).locale(polish_everything));
    let id = seed(&st, false).await;
    let app = app(st);
    let who = auth(1);

    // A keyed refusal: `403`, the code `forbidden`, the English default.
    let (status, body) = send(
        &app,
        Some(&who),
        "POST",
        &format!("/api/tickets/{id}/lock?locale=pl"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "forbidden", "{body}");
    assert_eq!(body["error"], "Only a manager can lock a ticket.", "{body}");

    // A keyed base error: `422`, the code `validation`, `_base`, the English default.
    let (status, body) = send(
        &app,
        Some(&who),
        "POST",
        &format!("/api/tickets/{id}/nag_key?locale=pl"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "validation", "{body}");
    assert_eq!(body["errors"]["_base"][0], "Too many nags.", "{body}");

    // A built-in message: the English text, the field name `title`.
    let (status, body) = send(
        &app,
        Some(&who),
        "POST",
        "/api/tickets?locale=pl",
        Some(json!({"title": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "validation", "{body}");
    assert_eq!(body["errors"]["title"][0], "can't be blank", "{body}");
}
