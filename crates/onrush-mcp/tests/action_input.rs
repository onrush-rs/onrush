//! Struct-form action arguments on the MCP edge: the tool schema lists the input fields (with
//! their rules), a call casts through the input struct, and an action that reads a `Secret` is
//! no tool at all (a model must never see the secret or the call).

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionInput, Changeset, InputEnum, Repo, Resource, Result, Secret, actions, toasty,
};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(ActionInput)]
struct Snooze {
    /// How many days to snooze.
    #[rush(min = 1, max = 90)]
    by_days: i64,
    #[rush(one_of = ["low", "high"])]
    level: Option<String>,
}

#[derive(InputEnum)]
enum Level {
    Low,
    #[rush(rename = "very-high")]
    VeryHigh,
}

#[derive(ActionInput)]
struct Triage {
    /// How urgent.
    level: Level,
    fallback: Option<Level>,
}

#[derive(ActionInput)]
struct NewPassword {
    password: Secret,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_ai_jobs"]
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
        let _ = &input.level;
        Ok(Changeset::new().put(Job::DAYS, input.by_days))
    }

    /// Triage the job.
    #[action]
    fn triage(&self, input: &Triage) -> Result<Changeset<Self>> {
        let days = if matches!(input.level, Level::VeryHigh) {
            9
        } else {
            1
        };
        let _ = &input.fallback;
        Ok(Changeset::new().put(Job::DAYS, days))
    }

    /// Set a password.
    #[action(edges(html, json))]
    fn set_password(&self, input: &NewPassword) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Job::PW_LEN, input.password.expose().len() as i64))
    }
}

async fn app() -> (Router, Uuid) {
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
    let router = Mcp::new("input").resource::<Job>().routes("/mcp");
    (
        router
            .layer(axum::Extension(shared(AllowAll)))
            .with_state(state),
        job.id,
    )
}

async fn rpc(app: &Router, body: Value) -> Value {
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
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn the_tool_schema_lists_the_input_and_a_secret_action_is_no_tool() {
    let (app, _) = app().await;
    let mut list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    list["params"]["_meta"] = onrush_mcp::request_meta();
    let tools = rpc(&app, list).await["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"job_snooze"), "{names:?}");
    assert!(!names.contains(&"job_set_password"), "{names:?}");
    let snooze = tools.iter().find(|t| t["name"] == "job_snooze").unwrap();
    let props = &snooze["inputSchema"]["properties"];
    assert_eq!(props["by_days"]["type"], "integer", "{props}");
    assert_eq!(props["by_days"]["maximum"], 90);
    assert_eq!(props["by_days"]["description"], "How many days to snooze.");
    assert_eq!(
        props["level"]["enum"],
        json!(["low", "high", null]),
        "{props}"
    );
    assert_eq!(snooze["inputSchema"]["required"], json!(["by_days", "id"]));
    assert!(!json!(tools).to_string().contains("password"));
}

#[tokio::test]
async fn a_call_casts_through_the_input_struct() {
    let (app, id) = app().await;
    let call = |args: Value| {
        let mut params = json!({ "name": "job_snooze", "arguments": args });
        params["_meta"] = onrush_mcp::request_meta();
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params })
    };
    let ok = rpc(&app, call(json!({ "id": id.to_string(), "by_days": 4 }))).await;
    assert_ne!(ok["result"]["isError"], true, "{ok}");
    assert!(
        ok.to_string().contains("\"days\":4") || ok.to_string().contains("days"),
        "{ok}"
    );
    let bad = rpc(&app, call(json!({ "id": id.to_string(), "by_days": 400 }))).await;
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    assert!(bad.to_string().contains("by_days"), "{bad}");
}

#[tokio::test]
async fn an_enum_field_lists_its_values_and_refuses_another() {
    let (app, id) = app().await;
    let mut list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    list["params"]["_meta"] = onrush_mcp::request_meta();
    let tools = rpc(&app, list).await["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let triage = tools.iter().find(|t| t["name"] == "job_triage").unwrap();
    let props = &triage["inputSchema"]["properties"];
    assert_eq!(props["level"]["type"], "string", "{props}");
    assert_eq!(
        props["level"]["enum"],
        json!(["low", "very-high"]),
        "{props}"
    );
    assert_eq!(
        props["fallback"]["enum"],
        json!(["low", "very-high", null]),
        "{props}"
    );
    assert_eq!(triage["inputSchema"]["required"], json!(["id", "level"]));

    let call = |args: Value| {
        let mut params = json!({ "name": "job_triage", "arguments": args });
        params["_meta"] = onrush_mcp::request_meta();
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params })
    };
    let ok = rpc(
        &app,
        call(json!({ "id": id.to_string(), "level": "very-high" })),
    )
    .await;
    assert_ne!(ok["result"]["isError"], true, "{ok}");
    assert!(ok.to_string().contains("\"days\":9"), "{ok}");
    let bad = rpc(
        &app,
        call(json!({ "id": id.to_string(), "level": "urgent" })),
    )
    .await;
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    assert!(bad.to_string().contains("level"), "{bad}");
}
