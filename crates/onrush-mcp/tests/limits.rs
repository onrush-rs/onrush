//! B3: execution limits on MCP calls: a per-call timeout (server default and per-tool
//! override), a concurrency cap that refuses instead of queueing, and `McpCtx::cancelled()`
//! tripping when a call is abandoned.

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use onrush_core::{Config, Result};
use onrush_mcp::{
    Mcp, McpCtx, McpResourceDef, ResourceContents, ToolDef, ToolResult, mcp_prompt, mcp_tool,
};
use onrush_web::{Onrush, PolicyRouter};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn app(mcp: Mcp) -> Router {
    let state = onrush_test::app_state().build().await;
    mcp.routes("/mcp").with_state(state)
}

fn request(method: &str, params: Value) -> Request<Body> {
    let mut params = params;
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (k, v) in onrush_mcp::standard_headers(&body) {
        req = req.header(k, v);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

async fn rpc(app: &Router, method: &str, params: Value) -> Value {
    let resp = app.clone().oneshot(request(method, params)).await.unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn call(app: &Router, name: &str) -> Value {
    rpc(app, "tools/call", json!({ "name": name, "arguments": {} })).await
}

fn text(v: &Value) -> String {
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn sleeper(name: &'static str, ms: u64) -> ToolDef {
    ToolDef::from_handler(
        name,
        "sleeps",
        json!({ "type": "object" }),
        move |_c, _a| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(ToolResult::json(json!({ "slept": ms })))
        },
    )
}

fn quick() -> ToolDef {
    ToolDef::from_handler(
        "quick",
        "returns",
        json!({ "type": "object" }),
        |_c, _a| async { Ok(ToolResult::json(json!({ "ok": true }))) },
    )
}

/// Wait (bounded) until `cond` holds.
async fn eventually(cond: impl Fn() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached in 2s");
}

// --- timeouts -------------------------------------------------------------------------------

#[tokio::test]
async fn a_slow_tool_returns_timed_out() {
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(80))
        .add_tool(sleeper("slow", 5_000))
        .add_tool(quick()))
    .await;
    let r = call(&app, "slow").await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text(&r).contains("timed out"), "{r}");
    assert!(text(&r).contains("slow"), "{r}");
    // A fast tool on the same server is unaffected.
    let r = call(&app, "quick").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

/// Generous, so it beats the 50ms server default.
#[mcp_tool(timeout = "5s")]
async fn patient() -> Result<String> {
    tokio::time::sleep(Duration::from_millis(250)).await;
    Ok("done".into())
}

/// Strict, so it loses to the 5s server default.
#[mcp_tool(timeout = "60ms")]
async fn impatient() -> Result<String> {
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    Ok("done".into())
}

#[tokio::test]
async fn a_per_tool_timeout_beats_the_server_default() {
    let longer = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(50))
        .tool(patient))
    .await;
    let r = call(&longer, "patient").await;
    assert_ne!(r["result"]["isError"], true, "{r}");

    let shorter = app(Mcp::new("t")
        .tool_timeout(Duration::from_secs(5))
        .tool(impatient))
    .await;
    let r = call(&shorter, "impatient").await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text(&r).contains("timed out"), "{r}");
}

#[test]
fn the_attribute_sets_the_tool_timeout() {
    assert_eq!(patient().timeout, Some(Duration::from_secs(5)));
    assert_eq!(impatient().timeout, Some(Duration::from_millis(60)));
    assert_eq!(sleeper("x", 1).timeout, None);
    assert_eq!(
        sleeper("x", 1).with_timeout(Duration::from_secs(3)).timeout,
        Some(Duration::from_secs(3))
    );
}

/// A prompt that outlives the server default.
#[mcp_prompt]
async fn slow_prompt() -> Vec<onrush_mcp::PromptMessage> {
    tokio::time::sleep(Duration::from_secs(5)).await;
    vec![onrush_mcp::PromptMessage::user("late")]
}

#[tokio::test]
async fn the_server_default_also_bounds_prompts() {
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(60))
        .prompt(slow_prompt))
    .await;
    let r = rpc(&app, "prompts/get", json!({ "name": "slow_prompt" })).await;
    assert_eq!(r["error"]["code"], -32011, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timed out"),
        "{r}"
    );
}

// --- concurrency ----------------------------------------------------------------------------

/// A tool that signals it started and then waits for `gate` to open.
fn gated(
    name: &'static str,
    entered: Arc<AtomicUsize>,
    gate: Arc<tokio::sync::Semaphore>,
) -> ToolDef {
    ToolDef::from_handler(name, "waits", json!({ "type": "object" }), move |_c, _a| {
        let entered = entered.clone();
        let gate = gate.clone();
        async move {
            entered.fetch_add(1, Ordering::SeqCst);
            let _ = gate.acquire().await.unwrap();
            Ok(ToolResult::json(json!({ "ok": true })))
        }
    })
}

#[tokio::test]
async fn the_n_plus_one_th_concurrent_call_is_busy() {
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let app = app(Mcp::new("t")
        .max_concurrent_calls(2)
        .add_tool(gated("wait", entered.clone(), gate.clone()))
        .add_tool(quick()))
    .await;

    let a = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "wait").await }
    });
    let b = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "wait").await }
    });
    eventually(|| entered.load(Ordering::SeqCst) == 2).await;

    // A third call to the GATED tool: were it started it would bump `entered`.
    let r = call(&app, "wait").await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text(&r).contains("busy"), "{r}");
    assert!(text(&r).contains("retry"), "{r}");
    assert_eq!(
        entered.load(Ordering::SeqCst),
        2,
        "the refused handler never started"
    );

    gate.add_permits(2);
    for done in [a.await.unwrap(), b.await.unwrap()] {
        assert_ne!(done["result"]["isError"], true, "{done}");
    }
    // Slots are back.
    let r = call(&app, "quick").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

/// `max_concurrent_calls(0)` is "unlimited", like a zero timeout is "none".
#[tokio::test]
async fn a_zero_cap_means_unlimited() {
    let app = app(Mcp::new("t").max_concurrent_calls(0).add_tool(quick())).await;
    for _ in 0..3 {
        let r = call(&app, "quick").await;
        assert_ne!(r["result"]["isError"], true, "{r}");
    }
}

#[tokio::test]
async fn a_zero_server_timeout_means_none() {
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::ZERO)
        .add_tool(sleeper("nap", 150)))
    .await;
    let r = call(&app, "nap").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

#[tokio::test]
async fn a_zero_tool_timeout_switches_the_server_default_off_for_that_tool() {
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(50))
        .add_tool(sleeper("nap", 200).with_timeout(Duration::ZERO))
        .add_tool(sleeper("nap2", 200)))
    .await;
    let r = call(&app, "nap").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
    let r = call(&app, "nap2").await;
    assert!(text(&r).contains("timed out"), "{r}");
}

#[mcp_tool(timeout = "0s")]
async fn unbounded() -> Result<String> {
    tokio::time::sleep(Duration::from_millis(150)).await;
    Ok("done".into())
}

#[test]
fn the_attribute_takes_zero() {
    assert_eq!(unbounded().timeout, Some(Duration::ZERO));
}

#[tokio::test]
async fn the_attribute_zero_is_no_timeout() {
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(50))
        .tool(unbounded))
    .await;
    let r = call(&app, "unbounded").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

// --- the handler is built only for a call that runs ------------------------------------------

#[tokio::test]
async fn a_busy_refusal_does_not_run_a_handlers_synchronous_prologue() {
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let prologue = Arc::new(AtomicUsize::new(0));
    let spawned_saw_cancel = Arc::new(AtomicBool::new(false));

    // Hand-written closures whose synchronous part (before the `async` block) counts itself and
    // spawns a task waiting on `ctx.cancelled()`.
    let tool = {
        let (prologue, saw) = (prologue.clone(), spawned_saw_cancel.clone());
        ToolDef::from_handler(
            "pro",
            "prologue",
            json!({ "type": "object" }),
            move |ctx: McpCtx, _a| {
                prologue.fetch_add(1, Ordering::SeqCst);
                let saw = saw.clone();
                tokio::spawn(async move {
                    ctx.cancelled().await;
                    saw.store(true, Ordering::SeqCst);
                });
                async { Ok(ToolResult::json(json!({ "ok": true }))) }
            },
        )
    };
    let resource = {
        let prologue = prologue.clone();
        McpResourceDef::from_handler("pro://r", "pro_r", move |_c, _m| {
            prologue.fetch_add(1, Ordering::SeqCst);
            async { Ok(ResourceContents::text("pro://r", "x")) }
        })
    };
    let prompt = {
        let prologue = prologue.clone();
        onrush_mcp::PromptDef::from_handler("pro_p", move |_c, _a| {
            prologue.fetch_add(1, Ordering::SeqCst);
            async { Ok(vec![onrush_mcp::PromptMessage::user("x")]) }
        })
    };
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(gated("wait", entered.clone(), gate.clone()))
        .add_tool(tool)
        .add_mcp_resource(resource)
        .add_prompt(prompt))
    .await;
    let held = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "wait").await }
    });
    eventually(|| entered.load(Ordering::SeqCst) == 1).await;

    assert!(text(&call(&app, "pro").await).contains("busy"));
    let r = rpc(&app, "resources/read", json!({ "uri": "pro://r" })).await;
    assert_eq!(r["error"]["code"], -32010, "{r}");
    let r = rpc(&app, "prompts/get", json!({ "name": "pro_p" })).await;
    assert_eq!(r["error"]["code"], -32010, "{r}");
    assert_eq!(
        prologue.load(Ordering::SeqCst),
        0,
        "a refused call must not run any of the handler"
    );

    gate.add_permits(1);
    held.await.unwrap();
    // Once free, each runs its prologue exactly once.
    assert_ne!(call(&app, "pro").await["result"]["isError"], true);
    assert!(
        rpc(&app, "resources/read", json!({ "uri": "pro://r" }))
            .await
            .get("error")
            .is_none()
    );
    assert!(
        rpc(&app, "prompts/get", json!({ "name": "pro_p" }))
            .await
            .get("error")
            .is_none()
    );
    assert_eq!(prologue.load(Ordering::SeqCst), 3);
    // The finished call never tripped its signal, so the task spawned by the one tool call that
    // ran is still waiting; the refused one never spawned any.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!spawned_saw_cancel.load(Ordering::SeqCst));
}

// --- output_schema tools and legacy clients ---------------------------------------------------

#[derive(serde::Serialize, onrush_mcp::ArgSchema)]
struct Shaped {
    id: i64,
}

#[mcp_tool(output_schema, timeout = "50ms")]
async fn shaped_slow() -> Result<Shaped> {
    tokio::time::sleep(Duration::from_secs(5)).await;
    Ok(Shaped { id: 1 })
}

fn legacy_request(name: &str) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": {} },
    });
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn legacy_call(app: &Router, name: &str) -> Value {
    let resp = app.clone().oneshot(legacy_request(name)).await.unwrap();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn a_timed_out_output_schema_tool_is_an_error_without_structured_content() {
    let app = app(Mcp::new("t").tool(shaped_slow)).await;
    for r in [
        call(&app, "shaped_slow").await,
        legacy_call(&app, "shaped_slow").await,
    ] {
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(r["result"].get("structuredContent").is_none(), "{r}");
        assert!(text(&r).contains("timed out"), "{r}");
    }
}

#[tokio::test]
async fn a_legacy_client_gets_the_busy_refusal_and_the_server_default_timeout() {
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .tool_timeout(Duration::from_millis(80))
        .add_tool(gated("wait", entered.clone(), gate.clone()))
        .add_tool(sleeper("slow", 5_000)))
    .await;
    // Legacy client times out at the server default.
    let r = legacy_call(&app, "slow").await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text(&r).contains("timed out"), "{r}");
    // And is refused as busy while the single slot is held.
    let held = tokio::spawn({
        let app = app.clone();
        async move { legacy_call(&app, "wait").await }
    });
    eventually(|| entered.load(Ordering::SeqCst) == 1).await;
    let r = legacy_call(&app, "slow").await;
    assert_eq!(r["result"]["isError"], true, "{r}");
    assert!(text(&r).contains("busy"), "{r}");
    assert!(text(&r).contains("retry"), "{r}");
    held.abort();
}

#[tokio::test]
async fn a_slot_is_released_after_a_timeout() {
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(sleeper("slow", 5_000).with_timeout(Duration::from_millis(60)))
        .add_tool(quick()))
    .await;
    let r = call(&app, "slow").await;
    assert!(text(&r).contains("timed out"), "{r}");
    let r = call(&app, "quick").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

#[tokio::test]
async fn a_slot_is_released_after_a_panic() {
    let boom = ToolDef::from_handler(
        "boom",
        "panics",
        json!({ "type": "object" }),
        |_c, _a| async {
            if true {
                panic!("tool exploded (expected by this test)");
            }
            Ok(ToolResult::json(json!({})))
        },
    );
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(boom)
        .add_tool(quick()))
    .await;
    let handle = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "boom").await }
    });
    assert!(handle.await.unwrap_err().is_panic());
    let r = call(&app, "quick").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

#[tokio::test]
async fn a_slot_is_released_when_the_client_goes_away() {
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(gated("wait", entered.clone(), gate))
        .add_tool(quick()))
    .await;
    let handle = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "wait").await }
    });
    eventually(|| entered.load(Ordering::SeqCst) == 1).await;
    // Occupied: refused.
    assert!(text(&call(&app, "quick").await).contains("busy"));
    // The connection drops: hyper drops the in-flight future, which is what abort does.
    handle.abort();
    let _ = handle.await;
    let r = call(&app, "quick").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
}

// --- cancellation ---------------------------------------------------------------------------

/// A tool that hands `ctx.cancelled()` to a detached task (the future itself is dropped on
/// abandonment, so only work that outlives it can observe the signal) and then runs for `ms`.
fn watching(ms: u64, started: Arc<AtomicBool>, fired: Arc<AtomicBool>) -> ToolDef {
    ToolDef::from_handler(
        "watch",
        "watches",
        json!({ "type": "object" }),
        move |ctx: McpCtx, _a| {
            let started = started.clone();
            let fired = fired.clone();
            async move {
                assert!(!ctx.is_cancelled());
                tokio::spawn({
                    let ctx = ctx.clone();
                    async move {
                        ctx.cancelled().await;
                        fired.store(true, Ordering::SeqCst);
                    }
                });
                started.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(ToolResult::json(json!({ "ok": true })))
            }
        },
    )
}

#[tokio::test]
async fn a_client_disconnect_fires_cancelled() {
    let started = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    let app = app(Mcp::new("t").add_tool(watching(30_000, started.clone(), fired.clone()))).await;
    let handle = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "watch").await }
    });
    eventually(|| started.load(Ordering::SeqCst)).await;
    assert!(!fired.load(Ordering::SeqCst));
    handle.abort();
    eventually(|| fired.load(Ordering::SeqCst)).await;
}

#[tokio::test]
async fn a_timeout_fires_cancelled() {
    let started = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(80))
        .add_tool(watching(30_000, started, fired.clone())))
    .await;
    let r = call(&app, "watch").await;
    assert!(text(&r).contains("timed out"), "{r}");
    eventually(|| fired.load(Ordering::SeqCst)).await;
}

#[tokio::test]
async fn a_call_that_finishes_never_fires_cancelled() {
    let started = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));
    let app = app(Mcp::new("t").add_tool(watching(10, started, fired.clone()))).await;
    let r = call(&app, "watch").await;
    assert_ne!(r["result"]["isError"], true, "{r}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!fired.load(Ordering::SeqCst));
}

// --- resources ------------------------------------------------------------------------------

fn slow_resource(ms: u64) -> McpResourceDef {
    McpResourceDef::from_handler("slow://r", "slow_r", move |_c, _m| async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(ResourceContents::text("slow://r", "late"))
    })
}

#[tokio::test]
async fn the_server_default_also_bounds_resource_reads() {
    let app = app(Mcp::new("t")
        .tool_timeout(Duration::from_millis(60))
        .add_mcp_resource(slow_resource(5_000)))
    .await;
    let r = rpc(&app, "resources/read", json!({ "uri": "slow://r" })).await;
    assert_eq!(r["error"]["code"], -32011, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timed out"),
        "{r}"
    );
}

#[tokio::test]
async fn a_resource_read_is_refused_when_the_cap_is_full() {
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(gated("wait", entered.clone(), gate.clone()))
        .add_mcp_resource(slow_resource(1)))
    .await;
    let held = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "wait").await }
    });
    eventually(|| entered.load(Ordering::SeqCst) == 1).await;
    let r = rpc(&app, "resources/read", json!({ "uri": "slow://r" })).await;
    assert_eq!(r["error"]["code"], -32010, "{r}");
    assert_eq!(r["error"]["code"], onrush_mcp::SERVER_BUSY, "{r}");
    assert!(
        r["error"]["message"].as_str().unwrap().contains("busy"),
        "{r}"
    );
    gate.add_permits(1);
    let r = held.await.unwrap();
    assert_ne!(r["result"]["isError"], true, "{r}");
    // The slot is back.
    let r = rpc(&app, "resources/read", json!({ "uri": "slow://r" })).await;
    assert!(r.get("error").is_none(), "{r}");
}

// --- a real socket --------------------------------------------------------------------------

/// A raw HTTP/1.1 `tools/call` written to a real socket: dropping the returned stream is a
/// genuine client disconnect, which hyper must notice on its own.
fn raw_call(addr: std::net::SocketAddr, name: &str) -> std::net::TcpStream {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": {}, "_meta": onrush_mcp::request_meta() },
    });
    let text = body.to_string();
    let mut head = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n",
        text.len()
    );
    for (k, v) in onrush_mcp::standard_headers(&body) {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(text.as_bytes()).unwrap();
    s
}

async fn serve(app: Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    addr
}

/// Sets the flag when dropped: proves the handler future itself was dropped.
struct OnDrop(Arc<AtomicBool>);
impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn real_disconnect(
    app: Router,
    started: Arc<AtomicBool>,
    fired: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
) {
    let addr = serve(app.clone()).await;
    let socket = raw_call(addr, "watch");
    eventually(|| started.load(Ordering::SeqCst)).await;
    assert!(!fired.load(Ordering::SeqCst));
    // In flight: the single slot is taken.
    assert!(text(&call(&app, "quick").await).contains("busy"));
    drop(socket);
    eventually(|| fired.load(Ordering::SeqCst)).await;
    eventually(|| dropped.load(Ordering::SeqCst)).await;
    let r = call(&app, "quick").await;
    assert_ne!(r["result"]["isError"], true, "slot not released: {r}");
}

fn watching_dropped(
    started: Arc<AtomicBool>,
    fired: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
) -> ToolDef {
    ToolDef::from_handler(
        "watch",
        "watches",
        json!({ "type": "object" }),
        move |ctx: McpCtx, _a| {
            let (started, fired, dropped) = (started.clone(), fired.clone(), dropped.clone());
            async move {
                let _g = OnDrop(dropped);
                tokio::spawn({
                    let ctx = ctx.clone();
                    async move {
                        ctx.cancelled().await;
                        fired.store(true, Ordering::SeqCst);
                    }
                });
                started.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(ToolResult::json(json!({ "ok": true })))
            }
        },
    )
}

#[tokio::test]
async fn a_real_socket_disconnect_cancels_the_call() {
    let (started, fired, dropped) = Default::default();
    let app = app(Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(watching_dropped(
            Arc::clone(&started),
            Arc::clone(&fired),
            Arc::clone(&dropped),
        ))
        .add_tool(quick()))
    .await;
    real_disconnect(app, started, fired, dropped).await;
}

#[tokio::test]
async fn a_real_socket_disconnect_cancels_the_call_through_the_full_pipeline() {
    let (started, fired, dropped) = Default::default();
    let mcp = Mcp::new("t")
        .max_concurrent_calls(1)
        .add_tool(watching_dropped(
            Arc::clone(&started),
            Arc::clone(&fired),
            Arc::clone(&dropped),
        ))
        .add_tool(quick());
    let app = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .final_router(PolicyRouter::independently_authenticated(
            mcp.routes("/mcp"),
        ))
        .await
        .unwrap();
    real_disconnect(app, started, fired, dropped).await;
}
