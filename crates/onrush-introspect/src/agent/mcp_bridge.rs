//! The MCP server the spawned `claude` CLI talks back to — the app serving itself.
//!
//! # Why a bridge exists at all
//!
//! The model no longer runs in this process, so the two tool families it needs cannot be handed
//! to it as function pointers any more:
//!
//! * **Browser tools** have no server-side implementation *by construction* — only the overlay
//!   can run them (see [`super::browser_tools`]).
//! * **Introspection tools** answer from this process's live state: the resource registry, the
//!   route table, the log ring, the app's own database connection. A separate process has none
//!   of that.
//!
//! MCP over loopback HTTP is the one channel the CLI already speaks, so both families are served
//! here, from one URL configured per spawn via `--mcp-config`. Serving them together means the
//! dev agent works whether or not the app also mounted [`IntrospectServer`](crate::
//! IntrospectServer), and there is one thing to configure rather than two.
//!
//! # Why the turn id is in the path, and why it travels in a task-local
//!
//! A browser tool has to know *which tab* to ask, and that is a per-turn fact. `--mcp-config` is
//! rebuilt on every spawn, so the turn id can simply be part of the URL:
//! `/__rush/dev/agent/mcp/{turn_id}`.
//!
//! Getting it from there to a tool handler is the awkward part: `McpCtx` carries state, actor,
//! scopes and session, but no request URI, path parameters or headers — a handler cannot see the
//! path it was reached through. Rather than widen onrush-mcp's context for one caller, [`bridge`]
//! reads the id out of the path and **scopes a task-local around the whole request**.
//! That works because nothing between it and the handler spawns: it awaits the MCP router,
//! `transport::handle` awaits `call_tool`, and `call_tool` awaits the handler, all on
//! one task. If any of that ever moved to a spawned task the browser tools would start reporting
//! "outside a dev-agent turn" — loudly, not silently, which is why the handler treats a missing
//! id as a bug rather than a fallback.
//!
//! # Admission
//!
//! This is the most dangerous route in the feature — it serves read-only SQL against the live
//! database, the log ring, and the four tools that drive the developer's open tab — so it runs
//! **literally the same [`super::admit`]** as every other agent route rather than a second copy
//! of the four checks. An earlier version did have a copy, as a `middleware::from_fn` layer,
//! because a `from_fn` middleware cannot see `AppState` and so could not call `admit`; the cost
//! was two gates that disagreed about what "development" meant (one read `AppState::is_dev`, the
//! other the process-global flag that the *last* `AppState::new` in the process wins) and three
//! of the four checks untested on this path.
//!
//! The way out is that an axum **handler** does see `AppState`. So the route mounted here is a
//! handler that admits the request, scopes the turn-id task-local, and then forwards the request
//! into the `Mcp` router as a plain `tower` service. One gate, one implementation.
//!
//! Two admission facts beyond `admit`:
//!
//! * The CLI supplies `X-Rush-Agent` from the `headers` map in `--mcp-config`, which is what
//!   gets it past the custom-header requirement a cross-origin page cannot meet.
//! * **The turn id in the path is a capability, not decoration.** A request naming a turn that
//!   is not in the registry is a 404 before anything is served. Without that check the
//!   introspection family needed no turn id at all — any parseable integer served
//!   `execute_sql` against the live database to any local process — and the browser family
//!   needed only a *live* id, which is not a secret: it travels in `--mcp-config`, i.e. in the
//!   spawned CLI's argv, readable by `ps`.
//!
//! `Mcp::guard` additionally refuses `tools/call` when `!ctx.is_dev()`, exactly as
//! `IntrospectServer` does — defence in depth behind the handler, not the primary gate.

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use onrush_mcp::Mcp;
use onrush_web::AppState;
use tower::ServiceExt;

use super::Guard;
use super::browser_tools;
use super::cli::MCP_SERVER_NAME;

tokio::task_local! {
    /// The turn whose MCP request is currently being served. See the module doc.
    static CURRENT_TURN: u64;
}

/// The turn this MCP call belongs to, if it arrived through [`routes`].
pub(crate) fn current_turn() -> Option<u64> {
    CURRENT_TURN.try_with(|id| *id).ok()
}

/// Run `f` as though it were serving a bridge request for `turn_id`.
///
/// Test-only, and it exists because the task-local is the *only* way a browser-tool handler
/// learns its turn: a test that wants to exercise a handler's own behaviour (the five-second
/// timeout, say) has to stand in for [`bridge`] without also standing up a router. The scoping
/// call is the same one `bridge` makes, so a test using this cannot pass while the real path is
/// broken.
#[cfg(test)]
pub(crate) async fn with_turn<F: std::future::Future>(turn_id: u64, f: F) -> F::Output {
    CURRENT_TURN.scope(turn_id, f).await
}

/// How many turn ids to remember having been contacted. Only ever read once, at the end of the
/// turn that wrote it, so this only has to outlive a handful of concurrent turns — the registry
/// itself keeps eight.
const CONTACTED_RING: usize = 64;

fn contacted() -> &'static std::sync::Mutex<std::collections::VecDeque<u64>> {
    static CONTACTED: std::sync::OnceLock<std::sync::Mutex<std::collections::VecDeque<u64>>> =
        std::sync::OnceLock::new();
    CONTACTED.get_or_init(Default::default)
}

/// Largest bridge request the gate will buffer in order to read its JSON-RPC `method`. MCP
/// requests here carry selectors and SQL, never file bodies; onrush-mcp's own handler buffers the
/// same bytes a moment later via `Json<Value>`, so this adds a bound rather than a copy.
const MAX_BRIDGE_BODY: usize = 1 << 20;

/// Record that the CLI actually reached this turn's bridge.
fn mark_contacted(turn_id: u64) {
    let mut ring = contacted().lock().expect("contact ring is not poisoned");
    if ring.contains(&turn_id) {
        return;
    }
    if ring.len() == CONTACTED_RING {
        ring.pop_front();
    }
    ring.push_back(turn_id);
}

/// Did this turn's CLI actually *receive* the bridge's tool list?
///
/// **This is the trustworthy MCP health signal**, and it exists because the obvious one is not.
/// `init.mcp_servers[].status` was measured reporting `"pending"` for a server that went on to
/// complete `initialize`, `tools/list` and a successful `tools/call` — the init event is emitted
/// before the connection resolves, so "not connected" there means nothing at all.
///
/// What is recorded here is narrower than "a request arrived", and deliberately: it is
/// `tools/list` specifically, the one exchange that hands the model our tools. A CLI that
/// handshakes and then fails before listing has contacted us and still has nothing to call, so
/// counting `initialize` would report health that does not exist. `tools/list` happens at CLI
/// startup regardless of whether the model goes on to call anything, so a quiet turn is not a
/// false alarm.
pub(crate) fn was_contacted(turn_id: u64) -> bool {
    contacted()
        .lock()
        .expect("contact ring is not poisoned")
        .contains(&turn_id)
}

/// The path template the bridge is mounted at, given the agent's base path.
pub(crate) fn path_for(base: &str) -> String {
    format!("{base}/mcp/{{turn_id}}")
}

/// The URL a spawned CLI should be pointed at for `turn_id`.
///
/// Built from the app's own advertised origin (`state.host()`, i.e. `RUSH_HOST` or
/// `http://localhost:{port}`) because the CLI is a *separate process* and has no other way to
/// find us. It is therefore the one piece of configuration that can silently break the bridge:
/// an app that advertises an origin it is not actually reachable at will hand the CLI a URL that
/// never connects. [`was_contacted`] is what notices.
pub(crate) fn url_for(state: &AppState, base: &str, turn_id: u64) -> String {
    format!("{}{base}/mcp/{turn_id}", state.host().trim_end_matches('/'))
}

/// Mount the bridge under `base`, admitted by the same [`Guard`] as every other agent route.
///
/// The MCP router is built once and forwarded into per request rather than being mounted
/// directly, because only a handler — not a `from_fn` layer — can see `AppState`, and seeing
/// `AppState` is what lets [`bridge`] call the shared [`super::admit`]. See the module doc.
pub(crate) fn routes(base: &str, guard: Guard) -> Router<AppState> {
    let path = path_for(base);
    let allow_in_production = guard.allow_in_production;
    let inner = Mcp::new(MCP_SERVER_NAME)
        .version(env!("CARGO_PKG_VERSION"))
        .instructions(
            "The running onrush application, serving itself. The introspection tools report its \
             live state; the four browser tools run inside the developer's open tab; the write tools \
             perform edits with onrush's own project-root containment.",
        )
        // Defence in depth behind the handler's own `admit`, at the `tools/call` seam.
        .guard(move |ctx| {
            if ctx.is_dev() || allow_in_production {
                Ok(())
            } else {
                Err("the onrush dev agent is disabled outside development".to_string())
            }
        })
        // Deliberately NOT `modern_only()`: Claude Code 2.1.220 handshakes with protocol
        // 2025-11-25, which onrush-mcp's dual-era default accepts and `modern_only` would refuse.
        .add_tools(crate::tools())
        .add_tools(browser_tools::defs())
        .add_tools(super::write_tools::defs())
        .routes(&path);

    Router::new().route(
        &path,
        axum::routing::any(
            move |State(state): State<AppState>, req: Request| async move {
                bridge(inner, state, guard, req).await
            },
        ),
    )
}

/// The admission gate, the turn-id capability check, and the task-local scope every browser
/// tool depends on — then the request is forwarded to the MCP router.
///
/// Every refusal is a bare 404, never a 403 — a refusal would confirm the endpoint exists to
/// something that should not know, which is the whole reason [`super::admit`] answers the way it
/// does.
async fn bridge(inner: Router<AppState>, state: AppState, guard: Guard, req: Request) -> Response {
    if super::admit(&state, &guard, req.headers()).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Parsed from the path rather than taken from a `Path` extractor: an extractor rejection is
    // a 400 that would outrun the checks above and confirm the route exists. Same reasoning as
    // the `String` path parameters on the other agent routes.
    let Some(turn_id) = req
        .uri()
        .path()
        .rsplit('/')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The id names a live turn or it names nothing. Without this the segment carried no
    // authority at all: any integer served the introspection family (read-only SQL against the
    // live database) to any local process, and a *guessed or observed* live id served the
    // browser family — and the id is not a secret, it rides in the spawned CLI's argv. The
    // lookup is a `HashMap` hit behind a mutex that is already taken on every `push`.
    if !super::turns::exists(turn_id) {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Buffered so the JSON-RPC `method` can be read before the request is handled — that is what
    // turns "something knocked" into "the CLI has our tool list" (see [`was_contacted`]). The
    // body is put back verbatim; onrush-mcp parses it again a moment later.
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_BRIDGE_BODY).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    if serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .as_ref()
        .and_then(|v| v.get("method"))
        .and_then(serde_json::Value::as_str)
        == Some("tools/list")
    {
        // Recorded after admission, never before: a request the gate refused did not reach the
        // bridge, and counting it would tell the driver the CLI had tools it never got.
        mark_contacted(turn_id);
    }
    let req = Request::from_parts(parts, axum::body::Body::from(bytes));

    let service = inner.with_state(state);
    CURRENT_TURN
        .scope(turn_id, async move {
            match service.oneshot(req).await {
                Ok(resp) => resp,
                // `Router`'s error type is `Infallible`, so this arm is uninhabited.
                Err(never) => match never {},
            }
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bridge must serve BOTH families. Serving only one is the failure mode this module
    /// exists to prevent: the model would still answer, just blind in one eye.
    #[test]
    fn the_bridge_serves_the_browser_and_introspection_tools_together() {
        let names: Vec<String> = crate::tools()
            .into_iter()
            .chain(browser_tools::defs())
            .map(|d| d.name)
            .collect();
        for expected in [
            "list_resources",
            "list_routes",
            "execute_sql",
            "get_logs",
            "inspect_element",
            "dom_snapshot",
            "matched_rules",
            "read_console",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "`{expected}` is missing from the bridge"
            );
        }
    }

    /// Tool names must be unique across the two families or one of them is unreachable — MCP
    /// dispatches by name and the first match wins.
    #[test]
    fn tool_names_are_unique_across_the_two_families() {
        let mut seen = std::collections::HashSet::new();
        for def in crate::tools().into_iter().chain(browser_tools::defs()) {
            assert!(
                seen.insert(def.name.clone()),
                "`{}` is served twice",
                def.name
            );
        }
    }

    /// The turn id has to survive the whole request, including across await points, or a browser
    /// tool has no tab to talk to.
    #[tokio::test]
    async fn the_turn_id_is_visible_for_the_whole_scoped_call() {
        assert_eq!(current_turn(), None);
        CURRENT_TURN
            .scope(7, async {
                tokio::task::yield_now().await;
                assert_eq!(current_turn(), Some(7));
            })
            .await;
        assert_eq!(current_turn(), None);
    }

    /// The end-to-end signal the driver trusts. Marked only after admission, so a refused
    /// request cannot make a bridge that was never reachable look reachable.
    #[test]
    fn contact_is_recorded_per_turn() {
        let id: u64 = rand::random();
        assert!(!was_contacted(id));
        mark_contacted(id);
        mark_contacted(id);
        assert!(was_contacted(id));
        assert!(!was_contacted(id.wrapping_add(1)));
    }

    async fn state_for(environment: onrush_core::Environment) -> AppState {
        let repo = onrush_orm::Repo::builder()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let config = onrush_core::Config {
            environment,
            host: "http://localhost:4321".into(),
            ..onrush_core::Config::for_test()
        };
        AppState::new(&config, repo, onrush_pubsub::PubSub::new())
    }

    async fn dev_state() -> AppState {
        state_for(onrush_core::Environment::Development).await
    }

    /// The guard the shipped mount uses: **not** `allow_in_production`, which short-circuits
    /// the dev, `Origin` and `Host` checks and so tests none of them.
    fn dev_guard() -> Guard {
        Guard {
            allow_in_production: false,
            base: "/__rush/dev/agent".into(),
        }
    }

    /// A bridge request as the CLI sends it: the agent header, a loopback `Host`, JSON body.
    fn bridge_post(turn: u64, body: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::post(format!("/__rush/dev/agent/mcp/{turn}"))
            .header("x-rush-agent", "1")
            .header("host", "localhost:4321")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    }

    /// The bridge is reachable only by something that can set a custom header — which a
    /// cross-origin page cannot do without a preflight nothing here answers. A refusal is a bare
    /// 404, never a 403.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn the_bridge_refuses_a_request_without_the_agent_header() {
        use tower::ServiceExt;
        let _serial = super::super::turns::test_serial();
        let turn = super::super::turns::create();
        let app = routes("/__rush/dev/agent", dev_guard()).with_state(dev_state().await);
        let resp = app
            .oneshot(
                axum::http::Request::post(format!("/__rush/dev/agent/mcp/{turn}"))
                    .header("host", "localhost:4321")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The bridge runs the *same* gate as every other agent route, so it must refuse everything
    /// that gate refuses — with the gate actually live (`allow_in_production: false`), which is
    /// the configuration the shipped mount uses and the only one in which these four checks run
    /// at all.
    ///
    /// This is the RCE-adjacent surface: `execute_sql` against the live database, `get_logs`,
    /// and the four tools that drive the developer's open tab. Its containment is exactly these
    /// assertions.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn the_bridge_refuses_production_a_remote_origin_and_a_rebound_host() {
        use tower::ServiceExt;
        let _serial = super::super::turns::test_serial();
        let turn = super::super::turns::create();
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

        // Outside development the route is a plain 404, exactly like the other agent routes.
        let production = routes("/__rush/dev/agent", dev_guard())
            .with_state(state_for(onrush_core::Environment::Production).await);
        assert_eq!(
            production
                .oneshot(bridge_post(turn, body))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "the bridge must be invisible outside development"
        );

        // A page on the open internet, sending the custom header anyway.
        let app = routes("/__rush/dev/agent", dev_guard()).with_state(dev_state().await);
        let cross_origin = axum::http::Request::post(format!("/__rush/dev/agent/mcp/{turn}"))
            .header("x-rush-agent", "1")
            .header("host", "localhost:4321")
            .header("origin", "https://evil.example.com")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(cross_origin).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "a remote origin must be refused at the bridge too"
        );

        // DNS rebinding: same-origin to the browser, but the Host still names the attacker.
        let rebound = axum::http::Request::post(format!("/__rush/dev/agent/mcp/{turn}"))
            .header("x-rush-agent", "1")
            .header("host", "attacker.example:4321")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(rebound).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "a rebound host must be refused at the bridge too"
        );

        // And fail-closed: no Host header at all is not a way around the check.
        let hostless = axum::http::Request::post(format!("/__rush/dev/agent/mcp/{turn}"))
            .header("x-rush-agent", "1")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        assert_eq!(
            app.oneshot(hostless).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "a Host-less request must not skip the loopback check"
        );
    }

    /// The turn id in the path is a **capability**, not decoration.
    ///
    /// Before this check, `/mcp/<any integer>` served the introspection family to anything that
    /// could reach loopback — `execute_sql` against the live application database with no turn
    /// in existence at all. The id is not a secret either (it rides in the spawned CLI's argv,
    /// readable with `ps`), so the registry lookup is what turns it into one.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_request_naming_a_turn_that_does_not_exist_is_refused() {
        use tower::ServiceExt;
        let _serial = super::super::turns::test_serial();
        let app = routes("/__rush/dev/agent", dev_guard()).with_state(dev_state().await);

        for body in [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"execute_sql","arguments":{"query":"SELECT 1"}}}"#,
        ] {
            let resp = app
                .clone()
                // Never created, so never in the registry.
                .oneshot(bridge_post(u64::MAX, body))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "an unknown turn id must not reach the tool handlers: {body}"
            );
        }
        assert!(
            !was_contacted(u64::MAX),
            "a refused request must not poison the health signal the driver trusts"
        );
    }

    /// `tools/list` over the real MCP stack, proving both families are actually *served* rather
    /// than merely registered on a builder — and that serving it is what marks the turn's bridge
    /// healthy, while a bare handshake does not. A CLI that connects and then fails before
    /// listing has contacted us and still has no tools to call.
    // Held across the await deliberately; see `turns::test_serial`.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn serving_tools_list_is_what_marks_the_bridge_healthy() {
        use tower::ServiceExt;
        let _serial = super::super::turns::test_serial();
        // A *real* turn: the path segment is a capability now, so a random integer is a 404.
        let turn = super::super::turns::create();
        let app = routes("/__rush/dev/agent", dev_guard()).with_state(dev_state().await);

        let resp = app
            .clone()
            .oneshot(bridge_post(
                turn,
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            !was_contacted(turn),
            "a handshake alone does not mean the model received our tools"
        );

        let resp = app
            .oneshot(bridge_post(
                turn,
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("list_routes"), "got: {body}");
        assert!(body.contains("inspect_element"), "got: {body}");
        assert!(was_contacted(turn));
    }

    /// The round trip the whole bridge exists for, through the real MCP transport: a
    /// `tools/call` for a browser tool pushes `BrowserTool` onto the turn's stream and blocks
    /// until the overlay answers.
    ///
    /// This is also the test that proves the task-local survives the trip — the handler learns
    /// its turn id from nothing but the request path.
    // Held across the await deliberately; see `turns::test_serial`.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_browser_tool_call_round_trips_through_the_overlay() {
        use tower::ServiceExt;
        let _serial = super::super::turns::test_serial();
        let turn_id = super::super::turns::create();

        let app = routes("/__rush/dev/agent", dev_guard()).with_state(dev_state().await);
        let call = tokio::spawn(async move {
            app.oneshot(bridge_post(
                turn_id,
                &serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": "inspect_element",
                                "arguments": { "selector": "#save" } }
                })
                .to_string(),
            ))
            .await
            .unwrap()
        });

        // Wait for the handler to register its pending call and announce it on the stream.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let call_id = loop {
            let found = super::super::turns::subscribe(turn_id, None).and_then(|sub| {
                sub.replay.iter().find_map(|(_, e)| match e {
                    super::super::turns::AgentEvent::BrowserTool { call_id, .. } => {
                        Some(call_id.clone())
                    }
                    _ => None,
                })
            });
            if let Some(id) = found {
                break id;
            }
            assert!(std::time::Instant::now() < deadline, "no BrowserTool event");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };

        assert!(super::super::turns::resolve_browser_tool(
            turn_id,
            &call_id,
            serde_json::json!({ "tag": "button", "id": "save" })
        ));

        let resp = call.await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("button"),
            "the overlay's answer must reach the model: {body}"
        );
    }

    #[test]
    fn the_url_and_the_route_template_agree() {
        let template = path_for("/__rush/dev/agent");
        assert_eq!(template, "/__rush/dev/agent/mcp/{turn_id}");
        // The literal a real spawn produces must match that template with the id substituted.
        assert_eq!(
            template.replace("{turn_id}", "42"),
            "/__rush/dev/agent/mcp/42"
        );
    }
}
