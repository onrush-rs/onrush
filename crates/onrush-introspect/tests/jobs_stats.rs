//! End-to-end tests for the feature-gated `jobs_stats` tool: counts by state
//! and queue, the recent-discarded read, the periodic-schedule listing, and
//! the missing-table error path. Run with `--features jobs`.
#![cfg(feature = "jobs")]

use std::path::PathBuf;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_introspect::IntrospectServer;
use onrush_jobs::{Job, JobContext, JobRunner, Schedule};
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

// --- jobs under test ---------------------------------------------------------

#[derive(Serialize, Deserialize, Default)]
struct Steady;

impl Job for Steady {
    const NAME: &'static str = "introspect_steady";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

/// The schedules test gets its own job type: tests share one process (and the
/// schedule registry is process-wide), so the counts test must not assert
/// about a name another test registers periodically.
#[derive(Serialize, Deserialize, Default)]
struct Pulse;

impl Job for Pulse {
    const NAME: &'static str = "introspect_pulse";

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Boom {
    n: i64,
}

impl Job for Boom {
    const NAME: &'static str = "introspect_boom";
    const QUEUE: &'static str = "explosions";
    const MAX_ATTEMPTS: u32 = 1;

    async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
        Err(onrush_core::Error::internal(format!("kaboom #{}", self.n)))
    }

    fn backoff(_attempt: u32) -> Duration {
        Duration::ZERO
    }
}

// --- scaffolding (mirrors tests/mcp.rs) ---------------------------------------

async fn jobs_state(url: &str) -> AppState {
    let repo = Repo::builder().connect(url).await.unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

/// A scratch on-disk SQLite database (the runner refuses `sqlite::memory:`),
/// removed with its WAL siblings on drop.
struct FileDb {
    path: PathBuf,
}

impl FileDb {
    fn new(tag: &str) -> Self {
        let dir = onrush_test::unique_temp_dir(&format!("introspect-{tag}"));
        std::fs::create_dir_all(&dir).unwrap();
        FileDb {
            path: dir.join("jobs.sqlite"),
        }
    }

    fn url(&self) -> String {
        format!("sqlite:{}", self.path.display())
    }
}

impl Drop for FileDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
    }
}

async fn rpc(app: &axum::Router, body: Value) -> Value {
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

/// Merge the required per-request `_meta` into `params` — every request needs this now that
/// MCP has no `initialize` handshake (2026-07-28 statelessness).
fn with_meta(mut params: Value) -> Value {
    params["_meta"] = onrush_mcp::request_meta();
    params
}

fn call(name: &str, args: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": with_meta(json!({ "name": name, "arguments": args })) })
}

fn ok_content(resp: &Value) -> Value {
    let result = &resp["result"];
    assert_eq!(result["isError"], json!(false), "tool errored: {result:?}");
    result["structuredContent"].clone()
}

fn app_for(state: AppState) -> axum::Router {
    IntrospectServer::new()
        .allow_in_production()
        .routes("/mcp")
        .with_state(state)
}

// --- the tests ----------------------------------------------------------------

#[tokio::test]
async fn jobs_stats_reports_states_queues_and_recent_discarded() {
    let state = jobs_state("sqlite::memory:").await;
    let repo = state.repo().clone();
    let app = app_for(state);

    // Two pending jobs on the default queue…
    onrush_jobs::enqueue(&repo, Steady).await.unwrap();
    onrush_jobs::enqueue(&repo, Steady).await.unwrap();
    // …and three doomed ones on `explosions`, drained inline to `discarded`
    // (only Boom is registered, so the Steady jobs stay available).
    for n in 0..3 {
        onrush_jobs::enqueue(&repo, Boom { n }).await.unwrap();
    }
    let runner = JobRunner::new(repo.clone()).register::<Boom>();
    let report = onrush_jobs::testing::drain(&repo, &runner).await.unwrap();
    assert_eq!(report.discarded, 3);

    let content = ok_content(&rpc(&app, call("jobs_stats", json!({}))).await);

    // Counts by state, with the derived totals.
    assert_eq!(content["states"]["available"], 2);
    assert_eq!(content["states"]["discarded"], 3);
    assert_eq!(content["total"], 5);
    assert_eq!(content["pending"], 2);

    // The per-queue breakdown (sorted by queue name).
    assert_eq!(
        content["queues"],
        json!([
            { "queue": "default", "available": 2, "scheduled": 0, "running": 0,
              "completed": 0, "retryable": 0, "discarded": 0 },
            { "queue": "explosions", "available": 0, "scheduled": 0, "running": 0,
              "completed": 0, "retryable": 0, "discarded": 3 },
        ])
    );

    // The most recent discarded jobs, newest first, with their errors.
    let discarded = content["recent_discarded"].as_array().unwrap();
    assert_eq!(discarded.len(), 3);
    assert_eq!(discarded[0]["name"], "introspect_boom");
    assert_eq!(discarded[0]["queue"], "explosions");
    assert!(
        discarded[0]["error"].as_str().unwrap().contains("kaboom"),
        "{discarded:?}"
    );
    assert!(discarded[0]["finished_at"].as_str().unwrap().ends_with('Z'));

    // The bound is honored.
    let bounded = ok_content(&rpc(&app, call("jobs_stats", json!({ "discarded_limit": 2 }))).await);
    assert_eq!(bounded["recent_discarded"].as_array().unwrap().len(), 2);

    // No runner is running here: the schedules list is present but empty for
    // this test's jobs (other tests in this process may have live runners).
    assert!(
        content["periodic_schedules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["job"] != "introspect_steady" && s["job"] != "introspect_boom")
    );
}

#[tokio::test]
async fn jobs_stats_lists_periodic_schedules_of_running_runners() {
    let file = FileDb::new("schedules");
    let state = jobs_state(&file.url()).await;
    let repo = state.repo().clone();
    let app = app_for(state);

    let handle = JobRunner::new(repo.clone())
        .register_periodic::<Pulse>(Schedule::cron("*/5 * * * *"))
        .poll_interval(Duration::from_millis(10))
        .start()
        .unwrap();

    let content = ok_content(&rpc(&app, call("jobs_stats", json!({}))).await);
    let schedules = content["periodic_schedules"].as_array().unwrap();
    let mine: Vec<&Value> = schedules
        .iter()
        .filter(|s| s["job"] == "introspect_pulse")
        .collect();
    assert_eq!(mine.len(), 1, "{schedules:?}");
    assert_eq!(mine[0]["queue"], "default");
    assert_eq!(mine[0]["schedule"], "cron */5 * * * *");
    let next_at = mine[0]["next_at"].as_str().unwrap();
    assert!(
        next_at.contains('T') && next_at.ends_with('Z'),
        "next_at should be RFC 3339 UTC: {next_at}"
    );

    // Withdrawn once the runner shuts down.
    handle.shutdown().await;
    let content = ok_content(&rpc(&app, call("jobs_stats", json!({}))).await);
    assert!(
        content["periodic_schedules"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["job"] != "introspect_pulse"),
        "shutdown must withdraw the schedule"
    );
}

#[tokio::test]
async fn jobs_stats_surfaces_the_missing_table_error() {
    // No onrush_jobs::sync_schema: the tool must point at the fix, not return
    // an opaque "internal error".
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let app = app_for(AppState::new(&Config::for_test(), repo, PubSub::new()));

    let resp = rpc(&app, call("jobs_stats", json!({}))).await;
    assert_eq!(resp["result"]["isError"], json!(true));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("sync_schema"), "got: {text}");
}
