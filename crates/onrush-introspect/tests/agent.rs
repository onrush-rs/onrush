//! The dev agent's HTTP surface: what it refuses, and why.
//!
//! Every test here is about a *guard*, because the guards are the whole security story of an
//! endpoint that spends money and writes files. See `agent`'s module doc for the four layers;
//! this binary exercises the two that live in code (the dev gate and the cross-origin guard) —
//! the other two are structural (the app doesn't mount it; the layout doesn't inject it) and
//! are covered in `onrush-view`.
#![cfg(feature = "agent")]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use onrush_core::{Config, Environment};
use onrush_introspect::AgentServer;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use tower::ServiceExt;

const PATH: &str = "/__rush/dev/agent";

async fn state(environment: Environment) -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let config = Config {
        environment,
        ..Config::for_test()
    };
    AppState::new(&config, repo, PubSub::new())
}

async fn app(environment: Environment) -> Router {
    AgentServer::new()
        .routes(PATH)
        .with_state(state(environment).await)
}

/// Every route the server mounts, with a body each will accept if it gets that far.
///
/// The MCP bridge is in this table deliberately. It is the route that serves `execute_sql`
/// against the live database and the four tools that drive the developer's open tab, and it
/// used to be absent from every gate test in this file — its admission was held entirely by a
/// second, hand-copied implementation of these same checks that no test exercised in its
/// enforcing configuration.
fn every_route() -> Vec<(&'static str, String, &'static str)> {
    vec![
        ("GET", format!("{PATH}/status"), "{}"),
        ("POST", format!("{PATH}/turns"), r#"{"message":"hello"}"#),
        ("GET", format!("{PATH}/turns/1/events"), "{}"),
        (
            "POST",
            format!("{PATH}/turns/1/tool_result"),
            r#"{"call_id":"c","result":{}}"#,
        ),
        ("DELETE", format!("{PATH}/turns/1"), "{}"),
        (
            "POST",
            format!("{PATH}/mcp/1"),
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ),
    ]
}

/// A well-formed request from a dev process: the shape everything else is compared against.
///
/// The body is the **current** `POST /turns` shape — one `message`, no transcript, since Claude
/// Code owns the conversation now. It is only ever sent to routes that refuse before parsing it
/// (that is the property most of these tests pin), but a stale literal here would quietly
/// misstate the wire format for the next person reading the file.
///
/// `Host` is set because the gate is fail-closed on it: a request with no `Host` at all is a
/// 404 regardless of everything else, so a helper that omitted it would make every test in this
/// file pass for the wrong reason.
fn ok_request(method: &str, path: &str) -> Request<Body> {
    request(method, path, r#"{"message":"hello"}"#)
}

fn request(method: &str, path: &str, body: &'static str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("x-rush-agent", "1")
        .header("host", "localhost:4321")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

async fn status_of(app: Router, req: Request<Body>) -> StatusCode {
    app.oneshot(req).await.unwrap().status()
}

/// The baseline: in development, with the header, the probe answers.
#[tokio::test]
async fn the_status_probe_answers_in_development() {
    let code = status_of(
        app(Environment::Development).await,
        ok_request("GET", &format!("{PATH}/status")),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}

/// Layer 3 of the production-safety story: even if an app mounts this unconditionally by
/// mistake, every handler refuses outside development.
///
/// **404, not 403** — a refusal that says "forbidden" still confirms the endpoint exists, and
/// the whole point is that a production process looks like it has no such route.
#[tokio::test]
async fn every_route_is_a_404_outside_development() {
    for (method, path, body) in every_route() {
        let code = status_of(
            app(Environment::Production).await,
            request(method, &path, body),
        )
        .await;
        assert_eq!(
            code,
            StatusCode::NOT_FOUND,
            "{method} {path} must be invisible outside development"
        );
    }
}

/// The same table, against the two headers a page on the open internet controls. Every route —
/// **including the MCP bridge**, which serves read-only SQL against the live database — must
/// refuse a remote `Origin` and a rebound `Host`, and must refuse a request that simply omits
/// `Host` rather than treating absence as permission.
#[tokio::test]
async fn every_route_refuses_a_remote_origin_a_rebound_host_and_a_missing_host() {
    for (method, path, body) in every_route() {
        let cross_origin = Request::builder()
            .method(method)
            .uri(&path)
            .header("x-rush-agent", "1")
            .header("host", "localhost:4321")
            .header("origin", "https://evil.example.com")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        assert_eq!(
            status_of(app(Environment::Development).await, cross_origin).await,
            StatusCode::NOT_FOUND,
            "{method} {path} accepted a cross-origin request"
        );

        let rebound = Request::builder()
            .method(method)
            .uri(&path)
            .header("x-rush-agent", "1")
            .header("host", "attacker.example:4321")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        assert_eq!(
            status_of(app(Environment::Development).await, rebound).await,
            StatusCode::NOT_FOUND,
            "{method} {path} accepted a rebound Host"
        );

        // `Host` is mandatory only on HTTP/1.1, so "check it if present" is no check at all.
        let hostless = Request::builder()
            .method(method)
            .uri(&path)
            .header("x-rush-agent", "1")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        assert_eq!(
            status_of(app(Environment::Development).await, hostless).await,
            StatusCode::NOT_FOUND,
            "{method} {path} let a Host-less request skip the loopback check"
        );
    }
}

/// Regression: a **malformed** body outside development must still be a 404.
///
/// This failed once. axum runs extractors before the handler body, so a typed
/// `Json<T>` extractor rejected a bad body with `422` before the dev gate ran — and a `422`
/// from a production process confirms the route exists, defeating layer 3 of the safety story
/// just as surely as a `403` would. The handlers now take `Bytes` and parse after the gate.
#[tokio::test]
async fn a_malformed_body_outside_development_is_still_a_404() {
    for path in [
        format!("{PATH}/turns"),
        format!("{PATH}/turns/1/tool_result"),
    ] {
        // `{"messages":[]}` is in this list on purpose: it is the *previous* wire shape, so it
        // is now exactly as invalid as the others — and if the handler ever started accepting
        // it again, that would mean a transcript was being resent to a CLI that already has one.
        for body in [
            "not json at all",
            "{}",
            r#"{"wrong":"shape"}"#,
            r#"{"messages":[]}"#,
        ] {
            let req = Request::builder()
                .method("POST")
                .uri(&path)
                .header("x-rush-agent", "1")
                .header("host", "localhost:4321")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let code = status_of(app(Environment::Production).await, req).await;
            assert_eq!(
                code,
                StatusCode::NOT_FOUND,
                "POST {path} with body `{body}` leaked the route's existence"
            );
        }
    }
}

/// The flip side: *in* development a malformed body should say so, rather than being hidden
/// behind the same 404 and leaving the developer with no diagnostic.
#[tokio::test]
async fn a_malformed_body_in_development_reports_the_problem() {
    let req = Request::builder()
        .method("POST")
        .uri(format!("{PATH}/turns/1/tool_result"))
        .header("x-rush-agent", "1")
        .header("host", "localhost:4321")
        .header("content-type", "application/json")
        .body(Body::from("not json at all"))
        .unwrap();
    let code = status_of(app(Environment::Development).await, req).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
}

/// Regression: a NON-NUMERIC turn id outside development must still be a 404.
///
/// `Path<u64>` runs before the handler body, so it used to answer 400 for `/turns/abc/events`
/// even in production — and a 400 from a production process confirms the route exists, the
/// same extractor-outruns-the-gate leak as the Json-body case below. The handlers now take
/// `Path<String>` and parse after the gate.
#[tokio::test]
async fn a_non_numeric_turn_id_outside_development_is_still_a_404() {
    for (method, path) in [
        ("GET", format!("{PATH}/turns/not-a-number/events")),
        ("POST", format!("{PATH}/turns/not-a-number/tool_result")),
    ] {
        let code = status_of(
            app(Environment::Production).await,
            ok_request(method, &path),
        )
        .await;
        assert_eq!(
            code,
            StatusCode::NOT_FOUND,
            "{method} {path} leaked the route's existence"
        );
    }
}

/// And in development a non-numeric id is indistinguishable from an unknown turn — not found,
/// not a malformed-request diagnostic that implies ids have a guessable shape.
#[tokio::test]
async fn a_non_numeric_turn_id_in_development_is_not_found() {
    let code = status_of(
        app(Environment::Development).await,
        ok_request("GET", &format!("{PATH}/turns/not-a-number/events")),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

/// Test is not development either — the gate is `is_dev()`, not "anything but production".
#[tokio::test]
async fn the_gate_is_development_only_not_merely_non_production() {
    let code = status_of(
        app(Environment::Test).await,
        ok_request("GET", &format!("{PATH}/status")),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

/// The custom header is what forces a CORS preflight, and nothing here serves CORS headers —
/// so a cross-origin request can never reach the real handler. Dropping the requirement would
/// silently open the endpoint to any page the developer happens to have open.
#[tokio::test]
async fn a_request_without_the_agent_header_is_refused() {
    let req = Request::builder()
        .method("GET")
        .uri(format!("{PATH}/status"))
        // A loopback Host, so it is unambiguously the missing custom header that refuses this
        // and not the fail-closed Host check standing in for it.
        .header("host", "localhost:4321")
        .body(Body::empty())
        .unwrap();
    let code = status_of(app(Environment::Development).await, req).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

/// The second half of the cross-origin guard, for a client that would send the header anyway.
///
/// `dev_reload.rs` explicitly tolerates cross-origin POSTs because its worst case is an
/// unwanted page reload. This endpoint spends the developer's tokens and writes to their
/// filesystem, so that reasoning does not carry over.
#[tokio::test]
async fn a_cross_origin_request_is_refused_even_with_the_header() {
    for origin in [
        "https://evil.example.com",
        "http://attacker.test:8080",
        "https://localhost.evil.example.com",
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(format!("{PATH}/turns"))
            .header("x-rush-agent", "1")
            .header("host", "localhost:4321")
            .header("origin", origin)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"message":"hello"}"#))
            .unwrap();
        let code = status_of(app(Environment::Development).await, req).await;
        assert_eq!(
            code,
            StatusCode::NOT_FOUND,
            "origin `{origin}` must be refused"
        );
    }
}

/// A same-machine origin is the normal case and must pass — the guard has to refuse the
/// internet without also refusing the developer.
#[tokio::test]
async fn a_loopback_origin_is_accepted() {
    let req = Request::builder()
        .method("GET")
        .uri(format!("{PATH}/status"))
        .header("x-rush-agent", "1")
        .header("host", "localhost:4321")
        .header("origin", "http://localhost:4321")
        .body(Body::empty())
        .unwrap();
    let code = status_of(app(Environment::Development).await, req).await;
    assert_eq!(code, StatusCode::OK);
}

/// With no `claude` on `PATH` the probe reports *why* rather than failing: the overlay removes
/// itself from the page if this route answers anything but a 2xx, so "Claude Code is not
/// installed" has to be a **successful** response saying so.
///
/// The two outcomes are both legitimate and the test asserts both, because which one happens
/// depends on the machine: CI's runner has no Claude Code (so `configured` is false), while a
/// developer running the suite locally almost certainly does (so it is true). Pinning either
/// one would mean a test that only ever passes in one of the two places it runs.
#[tokio::test]
async fn the_probe_reports_a_missing_cli_rather_than_erroring() {
    let resp = app(Environment::Development)
        .await
        .oneshot(ok_request("GET", &format!("{PATH}/status")))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "a non-2xx here makes the overlay delete itself, so an uninstalled CLI must still be a 200"
    );
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // The overlay reads exactly three fields; the rest of the payload is for humans.
    assert!(
        json["epoch"]
            .as_str()
            .is_some_and(|e| e.parse::<u64>().is_ok()),
        "the probe must report the process epoch — it is how the overlay tells a rebuilt \
         server from a network blip — and as a STRING, because it is a random u64 that a JSON \
         number would round in the browser (same reason as the turn id): {json}"
    );
    let configured = json["configured"].as_bool().unwrap_or_else(|| {
        panic!("`configured` must be a boolean the overlay can gate on: {json}")
    });

    if configured {
        assert!(
            json["reason"].is_null(),
            "a working CLI must give the panel nothing to complain about: {json}"
        );
        assert!(
            json["version"].is_string(),
            "a configured probe reports what it found: {json}"
        );
    } else {
        let reason = json["reason"]
            .as_str()
            .unwrap_or_else(|| panic!("an unconfigured agent must say why: {json}"));
        assert!(
            reason.contains("Claude Code"),
            "the reason has to name the thing to install, since that is all the panel shows: \
             {reason}"
        );
    }

    // The backend does not hold an API key any more, so nothing here may tell a developer to
    // export one — that instruction would send them to buy API credit they do not need.
    assert!(
        !body_str(&body).contains("ANTHROPIC"),
        "the CLI backend has no API key; the probe must never ask for one: {json}"
    );
}

fn body_str(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The session id travels **request body → argv**, so anything that is not exactly a UUID is a
/// flag-injection attempt and must be refused before a process is spawned.
///
/// Refused with 422 rather than 503 even on a machine with no Claude Code installed: the check
/// is ordered ahead of the CLI probe precisely so that this is a property of the endpoint and
/// not of what happens to be on the developer's `PATH`.
#[tokio::test]
async fn a_session_id_that_is_not_a_uuid_is_refused_before_anything_is_spawned() {
    for smuggled in [
        "--dangerously-skip-permissions",
        "../../etc/passwd",
        "11111111-2222-4333-8444-555555555555 --model evil",
        "",
    ] {
        let body = serde_json::json!({ "message": "hi", "session_id": smuggled }).to_string();
        let req = Request::builder()
            .method("POST")
            .uri(format!("{PATH}/turns"))
            .header("x-rush-agent", "1")
            .header("host", "localhost:4321")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let code = status_of(app(Environment::Development).await, req).await;
        assert_eq!(
            code,
            StatusCode::UNPROCESSABLE_ENTITY,
            "`{smuggled}` reached the invocation instead of being refused"
        );
    }
}

/// A tool result for a turn that does not exist is reported as a conflict rather than
/// silently accepted. (This exercises the vanished-turn path; the sibling case — a live turn
/// with no pending call of that id — is covered at the unit level in `agent::turns`, since
/// creating a live turn requires internals an integration test cannot reach.)
#[tokio::test]
async fn an_unmatched_tool_result_is_a_conflict() {
    let req = Request::builder()
        .method("POST")
        .uri(format!("{PATH}/turns/999999/tool_result"))
        .header("x-rush-agent", "1")
        .header("host", "localhost:4321")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"call_id":"nope","result":{}}"#))
        .unwrap();
    let code = status_of(app(Environment::Development).await, req).await;
    assert_eq!(code, StatusCode::CONFLICT);
}

/// Cancelling a turn nobody has heard of is not found — the same answer as an id from a
/// process that has since been replaced, which is what the overlay will usually be holding when
/// it gets this wrong. (The live case is covered where a live turn can actually be made: at the
/// unit level in `agent::turns`, and end to end in `agent_cli`.)
#[tokio::test]
async fn cancelling_an_unknown_turn_is_not_found() {
    let code = status_of(
        app(Environment::Development).await,
        ok_request("DELETE", &format!("{PATH}/turns/999999")),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

/// The routes must be registered so `list_routes` can report them — the agent should be able
/// to see its own endpoints when asked what the app serves.
#[tokio::test]
async fn the_routes_are_registered_for_introspection() {
    let _ = app(Environment::Development).await;
    let routes = onrush_web::routes::all();
    let paths: Vec<String> = routes
        .iter()
        .filter(|r| r.source == "dev-agent")
        .map(|r| r.path.clone())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("/status")),
        "dev-agent routes should be registered: {paths:?}"
    );
}

#[tokio::test]
async fn configured_remote_dev_host_and_matching_origin_are_accepted() {
    let state = state(Environment::Development).await.manage(
        onrush_web::dev_hosts::DevHosts::default()
            .allow("dev.example")
            .unwrap(),
    );
    let app = AgentServer::new().routes(PATH).with_state(state);
    let request = Request::get(format!("{PATH}/status"))
        .header("x-rush-agent", "1")
        .header("host", "dev.example:4321")
        .header("origin", "http://dev.example:4321")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status_of(app, request).await, StatusCode::OK);
}
