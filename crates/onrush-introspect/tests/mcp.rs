//! End-to-end tests for the introspection MCP endpoint, driven through axum.

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Config;
use onrush_introspect::IntrospectServer;
use onrush_orm::{Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
}

async fn state_with_notes(n: usize) -> AppState {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for i in 0..n {
        let mut p = BTreeMap::new();
        p.insert("body".to_string(), format!("note {i}"));
        repo.create::<Note>(&p).await.unwrap();
    }
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

/// POST a JSON-RPC request and return the parsed JSON response.
async fn rpc(app: &axum::Router, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "localhost")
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

/// The `structuredContent` of a successful (non-error) tool result.
fn ok_content(resp: &Value) -> Value {
    let result = &resp["result"];
    assert_eq!(result["isError"], json!(false), "tool errored: {result:?}");
    result["structuredContent"].clone()
}

fn app_for(state: AppState, allow_prod: bool) -> axum::Router {
    let server = if allow_prod {
        IntrospectServer::new().allow_in_production()
    } else {
        IntrospectServer::new()
    };
    server.routes("/mcp").with_state(state)
}

#[tokio::test]
async fn lists_tools_and_resources() {
    let app = app_for(state_with_notes(0).await, true);

    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(resp["result"]["resultType"], "complete");
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "onrush-introspect"
    );
    // A CacheableResult (spec: server/utilities/caching) — the registry is fixed at
    // `.routes(...)` time, identical for every caller.
    assert_eq!(resp["result"]["cacheScope"], "public");
    assert!(resp["result"]["ttlMs"].as_u64().unwrap() > 0);

    let names: Vec<String> = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for expected in [
        "list_resources",
        "execute_sql",
        "get_logs",
        "get_metrics",
        "app_info",
    ] {
        assert!(
            names.contains(&expected.to_string()),
            "missing tool {expected}"
        );
    }

    // `tools/list` "SHOULD return tools in a deterministic order" — `introspect_tools()`
    // builds a plain `Vec` in this exact literal order (never a `HashMap`), so `tools/list`
    // must echo it verbatim: not sorted alphabetically (which would put `app_info` first) and
    // not any other reordering.
    let non_jobs: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| *n != "jobs_stats")
        .collect();
    assert_eq!(
        non_jobs,
        [
            "list_resources",
            "describe_resource",
            "list_routes",
            "list_tables",
            "execute_sql",
            "index_advice",
            "explain_query",
            "get_logs",
            "get_metrics",
            "app_info",
        ]
    );
    // The feature-gated `jobs_stats` tool, when present, is appended last.
    #[cfg(feature = "jobs")]
    assert_eq!(names.last().map(String::as_str), Some("jobs_stats"));

    // The jobs tool is strictly feature-gated: listed with `--features jobs`,
    // absent (and uncallable) without.
    #[cfg(feature = "jobs")]
    assert!(names.contains(&"jobs_stats".to_string()), "{names:?}");
    #[cfg(not(feature = "jobs"))]
    assert!(!names.contains(&"jobs_stats".to_string()), "{names:?}");

    let content = ok_content(&rpc(&app, call("list_resources", json!({}))).await);
    let resources = content["resources"].as_array().unwrap();
    assert!(resources.iter().any(|r| r["name"] == "Note"));
}

#[tokio::test]
async fn execute_sql_sees_the_apps_own_data() {
    let app = app_for(state_with_notes(2).await, true);

    // An expression read works; the unaliased expression text becomes the label.
    let content = ok_content(
        &rpc(
            &app,
            call("execute_sql", json!({ "query": "SELECT 1 + 1" })),
        )
        .await,
    );
    assert_eq!(content["rows"], json!([{"1 + 1": 2}]));

    // list_tables finds the app's table…
    let tables = ok_content(&rpc(&app, call("list_tables", json!({}))).await);
    let rows = tables["rows"].as_array().unwrap();
    assert!(!rows.is_empty(), "expected at least one table");
    let table = rows[0]["name"].as_str().unwrap().to_string();

    // …and querying it sees the two rows created through the app's repo — proving the
    // introspection connection shares the app's (in-memory) database.
    let counted = ok_content(
        &rpc(
            &app,
            call(
                "execute_sql",
                json!({ "query": format!("SELECT count(*) FROM \"{table}\"") }),
            ),
        )
        .await,
    );
    assert_eq!(counted["rows"], json!([{"count(*)": 2}]));
}

#[tokio::test]
async fn execute_sql_rejects_writes() {
    let app = app_for(state_with_notes(1).await, true);
    let resp = rpc(
        &app,
        call("execute_sql", json!({ "query": "DELETE FROM notes" })),
    )
    .await;
    assert_eq!(resp["result"]["isError"], json!(true));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("read-only") || text.contains("non-read-only"));

    // A write that starts with SELECT (`SELECT … INTO` is DDL on PostgreSQL) is rejected
    // too — the first word is not what makes a statement a read.
    let resp = rpc(
        &app,
        call(
            "execute_sql",
            json!({ "query": "SELECT * INTO exfil FROM notes" }),
        ),
    )
    .await;
    assert_eq!(resp["result"]["isError"], json!(true));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("read-only") || text.contains("non-read-only"),
        "{text}"
    );
}

#[tokio::test]
async fn app_info_and_metrics_report() {
    use onrush_web::alerts::{Alerts, Metric};
    let app = onrush_web::Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .alerts(Alerts::new("shop").above(Metric::MeanLatencyMs, 300.0))
        .unwrap();
    let app = app_for(app.state().clone(), true);

    let info = ok_content(&rpc(&app, call("app_info", json!({}))).await);
    assert_eq!(info["framework"], "onrush");
    assert!(info["resources"].as_u64().unwrap() >= 1);

    let metrics = ok_content(&rpc(&app, call("get_metrics", json!({}))).await);
    assert!(metrics["metrics"]["uptime_seconds"].is_number());
    assert_eq!(metrics["alerts"]["service"], "shop");
    assert_eq!(
        metrics["alerts"]["readings"][0]["metric"],
        "mean_latency_ms"
    );
    assert_eq!(metrics["alerts"]["readings"][0]["threshold"], 300.0);
    assert!(
        metrics["prometheus"]
            .as_str()
            .unwrap()
            .contains("http_requests_total")
    );
}

#[tokio::test]
async fn server_discover_carries_the_2026_07_28_result_shape() {
    let app = app_for(state_with_notes(0).await, true);
    let resp = rpc(
        &app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover",
                "params": with_meta(json!({})) }),
    )
    .await;
    assert_eq!(resp["result"]["resultType"], "complete");
    // Both eras: onrush-introspect doesn't call `Mcp::modern_only()`, so its endpoint is dual-era
    // like any other, and advertises the legacy revision it will also serve.
    assert_eq!(
        resp["result"]["supportedVersions"],
        json!(onrush_mcp::supported_versions(true))
    );
    assert_eq!(
        resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "onrush-introspect"
    );
    assert_eq!(resp["result"]["cacheScope"], "public");
    assert!(resp["result"]["ttlMs"].as_u64().unwrap() > 0);
}

/// A request whose `_meta` names a protocol version this server doesn't implement never reaches a
/// tool handler, let alone the dev-gate — proves the protocol-version/capability gate is wired
/// through `onrush-introspect`'s router, not bypassed by its own `guard`. The refusal rides
/// `400 Bad Request` (not `rpc`'s usual `200`), so this builds the request by hand.
///
/// This used to send a request with **no** `_meta` at all, which is no longer a rejection: absent
/// `_meta` is the legacy (2025-11-25) request shape, and an onrush endpoint serves those unless it
/// opted into `Mcp::modern_only()`. That path has its own end-to-end coverage in onrush-mcp's
/// `tests/legacy.rs`; what matters *here* is only that dispatch's validation runs before the
/// guard does, which an unsupported version exercises just as well.
#[tokio::test]
async fn a_request_with_a_bad_protocol_version_is_rejected_before_the_dev_gate_runs() {
    let app = app_for(state_with_notes(0).await, true);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": { "name": "app_info", "arguments": {},
                                    "_meta": {
                                        "io.modelcontextprotocol/protocolVersion": "1900-01-01",
                                        "io.modelcontextprotocol/clientCapabilities": {},
                                    } } });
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
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let resp: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(resp["error"]["code"], -32022);
    assert_eq!(resp["error"]["data"]["requested"], "1900-01-01");
}

#[tokio::test]
async fn disabled_outside_development_unless_opted_in() {
    // Config::for_test() => Environment::Test (not development), and we do NOT opt in.
    let app = app_for(state_with_notes(0).await, false);
    let response = app
        .oneshot(Request::post("/mcp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn development_sql_requires_an_independently_trusted_host() {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let mut config = Config::for_test();
    config.host = "http://localhost:4321".to_owned();
    config.environment = onrush_core::Environment::Development;
    let state = AppState::new(&config, repo, PubSub::new()).manage(
        onrush_web::dev_hosts::DevHosts::default()
            .allow("dev.example")
            .unwrap(),
    );
    let app = app_for(state, false);
    for host in [
        "attacker.invalid:4321",
        "localhost:4321",
        "127.0.0.1:4321",
        "[::1]:4321",
        "dev.example:4321",
    ] {
        for fetch_site in [None, Some("same-origin")] {
            let body = call("execute_sql", json!({"query": "SELECT 42 AS proof"}));
            let mut request = Request::post("/mcp")
                .header("content-type", "application/json")
                .header("host", host)
                .header("origin", "http://localhost:4321");
            if let Some(site) = fetch_site {
                request = request.header("sec-fetch-site", site);
            }
            for (name, value) in onrush_mcp::standard_headers(&body) {
                request = request.header(name, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::from(body.to_string())).unwrap())
                .await
                .unwrap();
            if host != "localhost:4321" {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            } else {
                assert_eq!(response.status(), StatusCode::OK, "{host}");
                let value: Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap())
                        .unwrap();
                assert_eq!(value["result"]["isError"], false, "{value}");
            }
        }
    }
    for host in [
        None,
        Some("localhost:bad"),
        Some("localhost,attacker.invalid"),
    ] {
        let mut request = Request::post("/mcp");
        if let Some(host) = host {
            request = request.header("host", host);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[cfg(feature = "alert-history")]
#[tokio::test]
async fn metrics_can_read_a_bounded_history_from_the_running_service() {
    use onrush_web::alerts::{AlertStatus, Alerts, Metric};
    use std::time::Duration;
    let dir = onrush_test::ScratchDir::create("metric-history").unwrap();
    let rules = Alerts::new("orders")
        .above(Metric::Gauge("pending"), 10.0)
        .interval(Duration::from_secs(1))
        .consecutive(1)
        .persist(dir.path().join("history.db"), Duration::from_secs(600));
    let app = onrush_web::Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .alerts(rules)
        .unwrap()
        .start_services();
    let state = app.state().clone();
    let status = state.get::<AlertStatus>().unwrap();
    status.record("pending", 12.0).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (stop, done) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        app.serve_on(listener, axum::Router::new(), |r| r, async move {
            let _ = done.await;
        })
        .await
    });
    tokio::time::timeout(Duration::from_secs(8), async {
        while status
            .snapshot()
            .persistence
            .and_then(|h| h.last_saved_at)
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let router = app_for(state.clone(), true);
    let response = rpc(
        &router,
        call(
            "get_metrics",
            json!({"metric":"pending","since":0,"limit":100}),
        ),
    )
    .await;
    let data = ok_content(&response);
    assert_eq!(data["history"]["samples"][0]["value"], 12.0);
    assert_eq!(
        data["history"]["samples"][0]["event_id"],
        data["alerts"]["recent"][0]["id"]
    );
    assert!(
        data["prometheus"]
            .as_str()
            .unwrap()
            .contains("onrush_alert_history_timestamp_seconds")
    );
    for args in [
        json!({"metric":"other"}),
        json!({"metric":"pending","limit":1001}),
        json!({"since":1}),
    ] {
        assert_eq!(
            rpc(&router, call("get_metrics", args)).await["result"]["isError"],
            true
        );
    }
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn index_tools_are_development_only_and_explain_one_select() {
    let state = state_with_notes(1).await;
    let query = "SELECT body FROM notes WHERE body = 'example'";
    let other = app_for(state.clone(), true);
    for tool in [
        call("index_advice", json!({})),
        call("explain_query", json!({"query":query})),
    ] {
        assert_eq!(rpc(&other, tool).await["result"]["isError"], true);
    }
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Development;
    let app = app_for(
        AppState::new(&config, state.repo().clone(), PubSub::new()),
        false,
    );
    let advice = ok_content(&rpc(&app, call("index_advice", json!({}))).await);
    assert_eq!(advice["suggestions"], json!([]));
    let plan = ok_content(&rpc(&app, call("explain_query", json!({"query":query}))).await);
    assert!(plan["rows"].to_string().contains("SCAN notes"), "{plan}");
    for sql in [
        "EXPLAIN ANALYZE SELECT 1",
        "SELECT 1; SELECT 2",
        "DELETE FROM notes",
        "PRAGMA table_info(notes)",
    ] {
        let response = rpc(&app, call("explain_query", json!({"query":sql}))).await;
        assert_eq!(response["result"]["isError"], true, "{sql}");
    }
}
