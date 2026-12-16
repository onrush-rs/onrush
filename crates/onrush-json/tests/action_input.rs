//! Struct-form action arguments (`#[derive(ActionInput)]`) on the JSON edge: the route casts the
//! body through the input struct (422 with field keys), OpenAPI and `/schema` describe the
//! fields, and a `Secret` is `writeOnly`, never echoed and never in a response or an error.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionInput, Changeset, InputEnum, Repo, Resource, Result, Secret, actions, toasty,
};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

/// Snooze input.
#[allow(dead_code)]
#[derive(ActionInput)]
struct Snooze {
    /// How many days.
    #[rush(min = 1, max = 90)]
    by_days: i64,
    /// A note.
    #[rush(max_length = 10)]
    note: Option<String>,
}

#[derive(InputEnum)]
enum Level {
    Low,
    #[rush(rename = "very-high")]
    VeryHigh,
}

/// Triage input.
#[derive(ActionInput)]
struct Triage {
    /// How urgent.
    level: Level,
    /// A fallback.
    fallback: Option<Level>,
}

#[derive(ActionInput)]
struct NewPassword {
    #[rush(min_length = 8)]
    password: Secret,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "json_ai_jobs"]
struct Job {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    days: i64,
    #[rush(private)]
    pw_len: Option<i64>,
}

#[actions]
impl Job {
    /// Snooze the job.
    #[action]
    fn snooze(&self, input: &Snooze) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Job::DAYS, input.by_days))
    }

    /// Triage the job.
    #[action]
    fn triage(&self, input: &Triage) -> Result<Changeset<Self>> {
        let days = match (&input.level, &input.fallback) {
            (Level::VeryHigh, Some(Level::Low)) => 3,
            (Level::VeryHigh, _) => 2,
            _ => 1,
        };
        Ok(Changeset::new().put(Job::DAYS, days))
    }

    /// Set a password.
    #[action(edges(html, json))]
    fn set_password(&self, input: &NewPassword) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Job::PW_LEN, input.password.expose().len() as i64))
    }

    /// Set a password on many jobs.
    #[action(many, edges(json))]
    fn set_password_many(&self, input: &NewPassword) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Job::PW_LEN, input.password.expose().len() as i64))
    }
}

async fn app() -> (axum::Router, Uuid) {
    let repo = Repo::builder()
        .register::<Job>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let job = repo
        .create::<Job>(&[("title".to_string(), "t".to_string())].into())
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = JsonApi::new()
        .resource::<Job>("/api/jobs")
        .into_router()
        .layer(axum::Extension(onrush_web::authz::shared(
            onrush_web::authz::AllowAll,
        )))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state);
    (router, job.id)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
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
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn the_route_casts_the_body_through_the_input_struct() {
    let (app, id) = app().await;
    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/snooze"),
        Some(json!({"by_days": 5})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["days"], 5);
    // Every error comes at once, keyed by field.
    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/snooze"),
        Some(json!({"by_days": 500, "note": "far too long a note"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("by_days") && body.contains("note"), "{body}");
    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/snooze"),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("by_days"), "{body}");
}

#[tokio::test]
async fn an_enum_field_takes_its_wire_name_and_refuses_another() {
    let (app, id) = app().await;
    let uri = format!("/api/jobs/{id}/triage");
    let (s, body) = call(&app, "POST", &uri, Some(json!({"level": "very-high"}))).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["days"], 2);
    let (s, body) = call(
        &app,
        "POST",
        &uri,
        Some(json!({"level": "very-high", "fallback": "low"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["days"], 3);
    // `null` is the absent optional.
    let (s, body) = call(
        &app,
        "POST",
        &uri,
        Some(json!({"level": "low", "fallback": null})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    // An unknown name, the Rust name and a wrong case are 422, keyed by the field.
    for bad in ["urgent", "VeryHigh", "LOW"] {
        let (s, body) = call(&app, "POST", &uri, Some(json!({"level": bad}))).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert!(
            body.contains("level") && body.contains("must be one of"),
            "{body}"
        );
    }
    let (s, body) = call(
        &app,
        "POST",
        &uri,
        Some(json!({"level": "low", "fallback": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("fallback"), "{body}");
}

#[tokio::test]
async fn openapi_and_schema_list_the_enum_values() {
    let (app, _) = app().await;
    let doc = JsonApi::new()
        .resource::<Job>("/api/jobs")
        .document(OpenApiInfo::default());
    let schema = &doc["paths"]["/api/jobs/{id}/triage"]["post"]["requestBody"]["content"]["application/json"]
        ["schema"];
    assert_eq!(schema["properties"]["level"]["type"], "string", "{schema}");
    assert_eq!(
        schema["properties"]["level"]["enum"],
        json!(["low", "very-high"])
    );
    assert_eq!(
        schema["properties"]["fallback"]["enum"],
        json!(["low", "very-high", null])
    );
    assert_eq!(schema["required"], json!(["level"]));
    let (s, body) = call(&app, "GET", "/api/jobs/schema", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("very-high"), "{body}");
}

/// The tests that run a secret action hold this lock. `tracing` caches whether an event site is
/// enabled when the site first fires. A first call on another thread, while the capture test
/// installs its subscriber, can cache "disabled" and hide the `onrush::secret_scrub` events.
static SECRET_CALLS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn a_secret_is_write_only_and_never_comes_back() {
    let _serial = SECRET_CALLS.lock().await;
    let (app, id) = app().await;
    let secret = "hunter2-hunter2";
    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/set_password"),
        Some(json!({"password": secret})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(!body.contains(secret), "{body}");
    // A 422 does not echo the value either.
    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/set_password"),
        Some(json!({"password": "short"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains("password") && !body.contains("short\""),
        "{body}"
    );
}

#[tokio::test]
async fn openapi_and_schema_describe_the_input_fields() {
    let (app, _) = app().await;
    let doc = JsonApi::new()
        .resource::<Job>("/api/jobs")
        .document(OpenApiInfo::default());
    let text = doc.to_string();
    assert!(
        text.contains("\"writeOnly\":true") && text.contains("\"format\":\"password\""),
        "{text}"
    );
    let op = &doc["paths"]["/api/jobs/{id}/snooze"]["post"];
    let schema = &op["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(
        schema["properties"]["by_days"]["type"], "integer",
        "{schema}"
    );
    assert_eq!(schema["properties"]["by_days"]["maximum"], 90);
    assert_eq!(schema["required"], json!(["by_days"]));
    let pw = &doc["paths"]["/api/jobs/{id}/set_password"]["post"]["requestBody"]["content"]["application/json"]
        ["schema"]["properties"]["password"];
    assert_eq!(pw["writeOnly"], true);
    assert_eq!(pw["format"], "password");
    // `/schema` flags the secret and holds no value.
    let (s, body) = call(&app, "GET", "/api/jobs/schema", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("\"secret\":true"), "{body}");
}

// ---- zeroing (ADR 0004, section 6): the edge reports each secret value that it zeroed ----

#[derive(Clone, Default)]
struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

impl LogBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test]
async fn the_json_edge_zeroes_the_secret_of_a_call_on_success_and_on_error() {
    use tracing_subscriber::util::SubscriberInitExt;
    let _serial = SECRET_CALLS.lock().await;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .finish()
        .set_default();
    let (app, id) = app().await;
    let url = format!("/api/jobs/{id}/set_password");
    let secret = "hunter2-hunter2";
    let (s, _) = call(&app, "POST", &url, Some(json!({"password": secret}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        logs.text().matches("zeroed=1").count(),
        1,
        "{}",
        logs.text()
    );
    let (s, _) = call(&app, "POST", &url, Some(json!({"password": "short"}))).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        logs.text().matches("zeroed=1").count(),
        2,
        "{}",
        logs.text()
    );
    // An action with no secret input reports nothing.
    let (s, _) = call(
        &app,
        "POST",
        &format!("/api/jobs/{id}/snooze"),
        Some(json!({"by_days": 5})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(logs.text().matches("zeroed=1").count(), 2);
    assert!(!logs.text().contains(secret), "a secret reached the log");
}

#[tokio::test]
async fn the_json_many_route_zeroes_the_secret_on_success_and_on_error() {
    use tracing_subscriber::util::SubscriberInitExt;
    let _serial = SECRET_CALLS.lock().await;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .finish()
        .set_default();
    let (app, id) = app().await;
    let url = "/api/jobs/set_password_many";
    let secret = "hunter2-hunter2";
    let (s, body) = call(
        &app,
        "POST",
        url,
        Some(json!({"ids": [id.to_string()], "password": secret})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        logs.text().matches("zeroed=1").count(),
        1,
        "{}",
        logs.text()
    );
    // A value that fails validation is zeroed too.
    let (s, _) = call(
        &app,
        "POST",
        url,
        Some(json!({"ids": [id.to_string()], "password": "short"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        logs.text().matches("zeroed=1").count(),
        2,
        "{}",
        logs.text()
    );
    // A refused call (an unknown id is a 404) is zeroed as well.
    let (s, _) = call(
        &app,
        "POST",
        url,
        Some(json!({"ids": [Uuid::now_v7().to_string()], "password": secret})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        logs.text().matches("zeroed=1").count(),
        3,
        "{}",
        logs.text()
    );
    assert!(!logs.text().contains(secret), "a secret reached the log");
}
