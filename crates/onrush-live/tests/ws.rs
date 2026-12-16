//! End-to-end protocol-v2 tests over a **real** WebSocket: axum's upgrade, the
//! session cookie, multiplexed joins (with signed params) routed by instance ref,
//! events, per-ref render skipping, pub/sub delivery to the right session, leave,
//! reconnect-style rejoins, keepalive ping/pong, and the per-ref error frames /
//! protocol-violation close the client's retry logic keys off.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use onrush_core::{Config, Environment};
use onrush_live::prelude::*;
use onrush_live::server;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// A counter whose start value comes from mount params, whose `inc` step comes
/// from the event payload (as a `rush-value-by` attribute would send it), and
/// which can request a redirect.
#[derive(Default)]
struct Counter {
    count: i64,
}

#[onrush_live::async_trait]
impl LiveView for Counter {
    async fn mount(&mut self, params: &Value, _socket: &mut Socket) {
        self.count = params.get("start").and_then(Value::as_i64).unwrap_or(0);
    }
    async fn handle_event(&mut self, event: &str, payload: &Value, s: &mut Socket) -> EventResult {
        match event {
            "inc" => {
                self.count += payload.get("by").and_then(Value::as_i64).unwrap_or(1);
                EventResult::Handled
            }
            "goto" => {
                s.redirect("/done");
                EventResult::Handled
            }
            "patch" => {
                s.push_patch(
                    payload
                        .get("to")
                        .and_then(Value::as_str)
                        .unwrap_or("/patched"),
                );
                EventResult::Handled
            }
            "replace" => {
                s.replace_patch(
                    payload
                        .get("to")
                        .and_then(Value::as_str)
                        .unwrap_or("/patched"),
                );
                EventResult::Handled
            }
            "patch_then_redirect" => {
                s.push_patch("/should-not-be-sent");
                s.redirect("/done");
                EventResult::Handled
            }
            _ => EventResult::Unhandled,
        }
    }
    fn render(&self) -> String {
        format!("<span>count={}</span>", self.count)
    }
}

/// A feed that subscribes to the topic named by its mount params and renders
/// everything delivered there — for asserting per-session pub/sub routing.
#[derive(Default)]
struct Feed {
    topic: String,
    seen: Vec<String>,
}

#[onrush_live::async_trait]
impl LiveView for Feed {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        self.topic = params
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("news")
            .to_string();
        socket.subscribe(&self.topic);
    }
    async fn handle_info(&mut self, _topic: &str, message: &[u8], _s: &mut Socket) {
        self.seen
            .push(String::from_utf8_lossy(message).into_owned());
    }
    fn render(&self) -> String {
        format!(
            "feed:{}={}",
            onrush_view::escape_html(&self.topic),
            onrush_view::escape_html(&self.seen.join(","))
        )
    }
}

/// A view whose mount always panics — the "database down at join time" stand-in.
#[derive(Default)]
struct Panicky;

#[onrush_live::async_trait]
impl LiveView for Panicky {
    async fn mount(&mut self, _params: &Value, _socket: &mut Socket) {
        panic!("mount blew up");
    }
    fn render(&self) -> String {
        "unreachable".to_string()
    }
}

/// A stream-backed chat: the message list lives in the DOM (a `rush-stream`
/// container), not in the view. `handle_info` (a pub/sub message) and
/// `handle_event` (a local post) both append one item; `posted` rides the shell
/// so a local post also changes `render()`, letting a test assert the
/// render-before-stream ordering. The item body is escaped, as the broadcast XSS
/// contract requires.
#[derive(Default)]
struct Chat {
    seq: i64,
    posted: i64,
}

#[onrush_live::async_trait]
impl LiveView for Chat {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        if socket.connected() {
            socket.subscribe("chat");
        }
    }
    async fn handle_event(&mut self, event: &str, _p: &Value, socket: &mut Socket) -> EventResult {
        match event {
            "post" => {
                self.seq += 1;
                self.posted += 1; // changes the shell → render() differs → a Render frame precedes the Stream
                let id = format!("m-{}", self.seq);
                socket.stream_append("log", &id, format!("<li id=\"{id}\">local</li>"));
                EventResult::Handled
            }
            _ => EventResult::Unhandled,
        }
    }
    async fn handle_info(&mut self, _topic: &str, message: &[u8], socket: &mut Socket) {
        self.seq += 1;
        let id = format!("m-{}", self.seq);
        let body = onrush_view::escape_html(&String::from_utf8_lossy(message));
        socket.stream_append("log", &id, format!("<li id=\"{id}\">{body}</li>"));
    }
    fn render(&self) -> String {
        format!(
            "<div><span id=\"n\">{}</span><ul id=\"log\" rush-stream></ul></div>",
            self.posted
        )
    }
}

/// A view that queues a stream op in an event and then panics in `render()` — the
/// stand-in for "the append is valid but the re-render blew up". Proves the queued
/// op still ships (the panic must not swallow it).
#[derive(Default)]
struct PanicRender {
    armed: bool,
}

#[onrush_live::async_trait]
impl LiveView for PanicRender {
    async fn handle_event(&mut self, event: &str, _p: &Value, socket: &mut Socket) -> EventResult {
        if event == "boom" {
            socket.stream_append("log", "x", "<li id=\"x\">survived</li>");
            self.armed = true;
            return EventResult::Handled;
        }
        EventResult::Unhandled
    }
    fn render(&self) -> String {
        assert!(!self.armed, "render boom");
        "<ul id=\"log\" rush-stream></ul>".to_string()
    }
}

/// Exercises the JS-hook interop channel: `hook:ping` replies (proving
/// `Socket::reply` routes back to whichever event carried a `hook_ref`, and only
/// that one), `hook:silent` is handled but never calls `reply` (proving silence
/// when a handler has nothing to say), and `hook:notify` pushes a server → hook
/// event unrelated to any particular incoming call. `render()` is constant, so a
/// handled event ships no `Render` frame — only whatever the handler queued.
/// `mount` and `handle_info` also misuse `Socket::reply` (documented as
/// meaningless outside `handle_event`) — a regression stand-in proving the
/// connection loop discards it there rather than letting it leak into a
/// later, unrelated hook event's answer.
#[derive(Default)]
struct HookView {
    // Folded into render() so a broadcast-triggered handle_info call produces
    // an observable Render frame — otherwise handle_info's misuse of
    // Socket::reply would have nothing to prove it ran before the next assert.
    info_count: i64,
}

#[onrush_live::async_trait]
impl LiveView for HookView {
    async fn mount(&mut self, _params: &Value, s: &mut Socket) {
        if s.connected() {
            s.subscribe("hookview-info");
        }
        s.reply(json!({"leak": "mount"}));
    }
    async fn handle_event(&mut self, event: &str, payload: &Value, s: &mut Socket) -> EventResult {
        match event {
            "hook:ping" => {
                let n = payload.get("n").and_then(Value::as_i64).unwrap_or(0);
                s.reply(json!({"pong": n + 1}));
                EventResult::Handled
            }
            "hook:silent" => EventResult::Handled,
            "hook:notify" => {
                s.push_event("chart:data", json!({"points": [1, 2, 3]}));
                s.push_event("chart:label", json!("done"));
                EventResult::Handled
            }
            _ => EventResult::Unhandled,
        }
    }
    async fn handle_info(&mut self, _topic: &str, _message: &[u8], s: &mut Socket) {
        self.info_count += 1;
        s.reply(json!({"leak": "info"}));
    }
    fn render(&self) -> String {
        format!(
            "<div id=\"chart\" rush-hook=\"Chart\" data-info=\"{}\"></div>",
            self.info_count
        )
    }
}

/// Boot a real server (ephemeral port) with the live routes and return its
/// address, the config it runs under, and the pub/sub hub (so tests can broadcast
/// from "elsewhere in the app").
async fn serve(environment: Environment) -> (std::net::SocketAddr, Config, PubSub) {
    let (addr, config, pubsub, _state) = serve_with_state(environment).await;
    (addr, config, pubsub)
}

/// [`serve`], also handing back the `AppState` so a test can drive server-side events
/// (like [`AppState::request_shutdown`]).
async fn serve_with_state(
    environment: Environment,
) -> (std::net::SocketAddr, Config, PubSub, AppState) {
    let mut config = Config::for_test();
    config.environment = environment;
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let pubsub = PubSub::new();
    let state = AppState::new(&config, repo, pubsub.clone());
    let registry = LiveRegistry::new()
        .register::<Counter>("counter")
        .register::<Feed>("feed")
        .register::<Panicky>("panicky")
        .register::<Chat>("chat")
        .register::<PanicRender>("panic_render")
        .register::<HookView>("hookview");
    let app = server::routes(registry).with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, pubsub, state)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open a client socket carrying the signed session cookie — the same way a
/// browser does after rendering a page with `live_container`.
async fn connect(addr: std::net::SocketAddr, session: &Session, config: &Config) -> WsStream {
    let mut request = format!("ws://{addr}/live/websocket")
        .into_client_request()
        .unwrap();
    let cookie = format!(
        "{}={}",
        onrush_web::session::COOKIE_NAME,
        session.sign(&config.secret_key_base)
    );
    request
        .headers_mut()
        .insert("Cookie", cookie.parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("ws upgrade");
    ws
}

/// Next JSON frame from the server (bounded wait), skipping transport frames.
async fn recv_json(ws: &mut WsStream) -> Value {
    loop {
        let msg = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("frame within timeout")
            .expect("stream open")
            .expect("frame ok");
        match msg {
            Message::Text(text) => return serde_json::from_str(&text).expect("valid JSON frame"),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

/// Wait for the close frame and return its code.
async fn recv_close_code(ws: &mut WsStream) -> u16 {
    loop {
        let msg = timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("frame within timeout")
            .expect("stream open")
            .expect("frame ok");
        if let Message::Close(frame) = msg {
            return u16::from(frame.expect("close frame carries a code").code);
        }
    }
}

async fn send_json(ws: &mut WsStream, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .expect("send");
}

/// Send a `join` frame for `r#ref`.
async fn join(ws: &mut WsStream, r#ref: &str, view: &str, csrf: &str, params: Option<&str>) {
    let mut frame = json!({"t": "join", "ref": r#ref, "view": view, "csrf": csrf});
    if let Some(p) = params {
        frame["params"] = Value::String(p.to_string());
    }
    send_json(ws, frame).await;
}

/// Receive a frame and assert it's a render for `r#ref`; returns its HTML.
async fn expect_render(ws: &mut WsStream, r#ref: &str) -> String {
    let frame = recv_json(ws).await;
    assert_eq!(frame["t"], "render", "expected a render frame, got {frame}");
    assert_eq!(
        frame["ref"], r#ref,
        "render routed to the wrong ref: {frame}"
    );
    frame["html"]
        .as_str()
        .expect("render carries html")
        .to_string()
}

/// Receive the next `stream` frame for `r#ref`, tolerating a preceding dev `error`
/// frame (the panic path emits one) but failing if a `render` slips in first —
/// callers use this to assert a render was skipped or that a panic still flushed.
async fn expect_stream(ws: &mut WsStream, r#ref: &str) -> Value {
    loop {
        let frame = recv_json(ws).await;
        match frame["t"].as_str() {
            Some("stream") => {
                assert_eq!(
                    frame["ref"], r#ref,
                    "stream routed to the wrong ref: {frame}"
                );
                return frame["ops"].clone();
            }
            Some("error") => continue, // dev error frame from a panicking render
            _ => panic!("expected a stream frame, got {frame}"),
        }
    }
}

/// Round-trip a ping. Because the server handles socket frames in order, the pong
/// doubles as a barrier proving every previously-sent frame was processed — and
/// that no other frame (a stray render, say) was queued ahead of it.
async fn ping_pong(ws: &mut WsStream) {
    send_json(ws, json!({"t": "ping"})).await;
    let frame = recv_json(ws).await;
    assert_eq!(frame["t"], "pong", "expected pong, got {frame}");
}

#[tokio::test]
async fn two_views_share_one_socket_with_events_routed_by_ref() {
    let (addr, config, _) = serve(Environment::Test).await;

    // The page render: one session, two live mounts, each granting its params.
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "counter", &json!({"start": 10}));
    let _ = live_container(&session, "counter", &json!({"start": 100}));

    // ONE socket; both views join over it with their own refs.
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "counter", &csrf, Some(r#"{"start":10}"#)).await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=10"));
    join(&mut ws, "r2", "counter", &csrf, Some(r#"{"start":100}"#)).await;
    assert!(expect_render(&mut ws, "r2").await.contains("count=100"));

    // Events carry the ref and reach only their own instance.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "inc", "payload": {"by": 5}}),
    )
    .await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=15"));
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r2", "event": "inc", "payload": {"by": 1}}),
    )
    .await;
    assert!(expect_render(&mut ws, "r2").await.contains("count=101"));

    // The unchanged-render skip is per ref: an event that doesn't change r1's
    // HTML pushes nothing, so the next frame is the pong for our keepalive.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "inc", "payload": {"by": 0}}),
    )
    .await;
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn tampered_params_kill_only_their_ref_not_the_socket() {
    let (addr, config, _) = serve(Environment::Test).await;

    let session = Session::empty();
    let csrf = session.csrf_token();
    // The server rendered (and granted) start=40 …
    let _ = live_container(&session, "counter", &json!({"start": 40}));

    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "counter", &csrf, Some(r#"{"start":40}"#)).await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=40"));

    // … but the client edited a second mount's attribute to start=9999. v1 closed
    // the whole socket 4403; v2 sends a fatal per-ref error with the same code —
    // and outside dev the reason stays server-side, exactly like v1's prod close.
    join(&mut ws, "r2", "counter", &csrf, Some(r#"{"start":9999}"#)).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    assert_eq!(frame["ref"], "r2");
    assert_eq!(frame["code"], 4403);
    assert_eq!(frame["fatal"], true);
    assert_eq!(frame["reason"], "");

    // The healthy view on the same socket keeps working…
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "inc", "payload": {"by": 2}}),
    )
    .await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=42"));

    // …and events for the dead ref are ignored, not fatal to the connection.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r2", "event": "inc", "payload": {}}),
    )
    .await;
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn unknown_view_in_dev_sends_a_fatal_error_frame_and_spares_the_socket() {
    let (addr, config, _) = serve(Environment::Development).await;

    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    // Dev: a loud, fatal per-ref error frame (browser console + error box), with
    // the 4404 code the client uses to never re-join this ref.
    join(&mut ws, "r1", "countr", &csrf, None).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    assert_eq!(frame["ref"], "r1");
    assert_eq!(frame["code"], 4404);
    assert_eq!(frame["fatal"], true);
    assert!(frame["reason"].as_str().unwrap().contains("countr"));

    // The socket survived the rejection: a correct join still works.
    join(&mut ws, "r2", "counter", &csrf, None).await;
    assert!(expect_render(&mut ws, "r2").await.contains("count=0"));
}

#[tokio::test]
async fn bad_csrf_join_is_refused_without_detail_in_prod_like_envs() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let _ = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "counter", "forged", None).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    assert_eq!(frame["ref"], "r1");
    assert_eq!(frame["code"], 4403);
    assert_eq!(frame["fatal"], true);
    assert_eq!(
        frame["reason"], "",
        "rejection detail must stay server-side"
    );
}

#[tokio::test]
async fn pubsub_broadcast_reaches_only_the_subscribed_ref() {
    let (addr, config, pubsub) = serve(Environment::Test).await;

    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "feed", &json!({"topic": "a"}));
    let _ = live_container(&session, "feed", &json!({"topic": "b"}));

    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "feed", &csrf, Some(r#"{"topic":"a"}"#)).await;
    expect_render(&mut ws, "r1").await;
    join(&mut ws, "r2", "feed", &csrf, Some(r#"{"topic":"b"}"#)).await;
    expect_render(&mut ws, "r2").await;

    // A broadcast on r1's topic re-renders r1 — and only r1: the pong barrier
    // proves no frame for r2 was queued behind it.
    pubsub.broadcast("a", b"apples".to_vec());
    assert!(expect_render(&mut ws, "r1").await.contains("apples"));
    ping_pong(&mut ws).await;

    pubsub.broadcast("b", b"bananas".to_vec());
    assert!(expect_render(&mut ws, "r2").await.contains("bananas"));
}

#[tokio::test]
async fn leave_stops_one_views_delivery_while_others_continue() {
    let (addr, config, pubsub) = serve(Environment::Test).await;

    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "feed", &json!({"topic": "a"}));
    let _ = live_container(&session, "feed", &json!({"topic": "b"}));

    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "feed", &csrf, Some(r#"{"topic":"a"}"#)).await;
    expect_render(&mut ws, "r1").await;
    join(&mut ws, "r2", "feed", &csrf, Some(r#"{"topic":"b"}"#)).await;
    expect_render(&mut ws, "r2").await;

    // r1's element left the DOM: its session (and pub/sub forwarders) are dropped.
    send_json(&mut ws, json!({"t": "leave", "ref": "r1"})).await;
    // The pong barrier guarantees the leave was processed before we broadcast.
    ping_pong(&mut ws).await;

    pubsub.broadcast("a", b"ghost".to_vec()); // r1 is gone: delivered to nobody
    pubsub.broadcast("b", b"fresh".to_vec()); // r2 still live
    assert!(expect_render(&mut ws, "r2").await.contains("fresh"));
    ping_pong(&mut ws).await; // …and nothing for r1 was queued behind it
}

#[tokio::test]
async fn reconnecting_rejoins_with_fresh_state() {
    let (addr, config, _) = serve(Environment::Test).await;

    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "counter", &json!({"start": 40}));

    // First connection: join and mutate.
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "counter", &csrf, Some(r#"{"start":40}"#)).await;
    expect_render(&mut ws, "r1").await;
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "inc", "payload": {"by": 2}}),
    )
    .await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=42"));
    drop(ws); // the network blip / deploy

    // What the client's reconnect does: a fresh socket, then a join for EVERY
    // live element on the page. Server state is fresh (mount re-runs); the
    // renders morph over whatever the DOM still shows.
    let mut ws = connect(addr, &session, &config).await;
    join(&mut ws, "r1", "counter", &csrf, Some(r#"{"start":40}"#)).await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=40"));
    join(&mut ws, "r2", "counter", &csrf, Some(r#"{"start":40}"#)).await;
    assert!(expect_render(&mut ws, "r2").await.contains("count=40"));
}

#[tokio::test]
async fn rejoining_a_live_ref_resyncs_current_state() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "counter", &csrf, None).await;
    expect_render(&mut ws, "r1").await;
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "inc", "payload": {"by": 2}}),
    )
    .await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=2"));

    // A join for an already-live ref is a resync: current state, pushed even
    // though the HTML didn't change since the last render.
    join(&mut ws, "r1", "counter", &csrf, None).await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=2"));
}

#[tokio::test]
async fn events_for_unjoined_refs_are_ignored() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    // Nothing is mounted for "ghost": the event is dropped, not an error.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "ghost", "event": "inc", "payload": {}}),
    )
    .await;
    ping_pong(&mut ws).await;

    // The connection is unharmed and still accepts joins.
    join(&mut ws, "r1", "counter", &csrf, None).await;
    assert!(expect_render(&mut ws, "r1").await.contains("count=0"));
}

#[tokio::test]
async fn malformed_frames_close_the_socket_as_a_protocol_violation() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let _ = session.csrf_token();

    // Unparseable JSON: the whole socket dies with the protocol-error close code.
    let mut ws = connect(addr, &session, &config).await;
    ws.send(Message::Text("not json".into())).await.unwrap();
    assert_eq!(recv_close_code(&mut ws).await, 1002);

    // A v1-style join (no ref) can't be routed — same protocol-violation close.
    let mut ws = connect(addr, &session, &config).await;
    send_json(&mut ws, json!({"t": "join", "view": "counter"})).await;
    assert_eq!(recv_close_code(&mut ws).await, 1002);
}

#[tokio::test]
async fn mount_panic_is_a_retryable_per_ref_error_that_spares_the_socket() {
    let (addr, config, _) = serve(Environment::Development).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    // The panicking mount may be transient (database down), so the error is NOT
    // fatal — the client re-joins this ref with backoff — and it carries the
    // 1011 code that v1 used as its retryable whole-socket close.
    join(&mut ws, "r1", "panicky", &csrf, None).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    assert_eq!(frame["ref"], "r1");
    assert_eq!(frame["code"], 1011);
    assert_eq!(frame["fatal"], false);
    assert!(frame["reason"].as_str().unwrap().contains("mount"));

    // Other views on the socket are untouched.
    join(&mut ws, "r2", "counter", &csrf, None).await;
    assert!(expect_render(&mut ws, "r2").await.contains("count=0"));

    // And the failed ref can retry its join (here it just panics again).
    join(&mut ws, "r1", "panicky", &csrf, None).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    assert_eq!(frame["ref"], "r1");
}

#[tokio::test]
async fn redirect_carries_the_ref_and_ends_the_connection() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "counter", &csrf, None).await;
    expect_render(&mut ws, "r1").await;
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "goto", "payload": {}}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "redirect");
    assert_eq!(frame["ref"], "r1");
    assert_eq!(frame["to"], "/done");

    // Navigation is page-wide, so the server closes the connection behind it.
    let end = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("connection ends within timeout");
    assert!(
        matches!(end, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected the stream to end, got {end:?}"
    );
}

#[tokio::test]
async fn patch_updates_the_url_without_ending_the_connection() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "counter", &csrf, None).await;
    expect_render(&mut ws, "r1").await;
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "patch", "payload": {"to": "/posts/1?page=2"}}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "patch");
    assert_eq!(frame["ref"], "r1");
    assert_eq!(frame["to"], "/posts/1?page=2");
    assert_eq!(frame["replace"], false);

    // Unlike redirect, the connection is still open: the counter still works.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "inc", "payload": {"by": 5}}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "render");
    assert!(frame["html"].as_str().unwrap().contains("count=5"));
}

#[tokio::test]
async fn replace_patch_sets_the_replace_flag() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "counter", &csrf, None).await;
    expect_render(&mut ws, "r1").await;
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "replace", "payload": {"to": "/search?q=abc"}}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "patch");
    assert_eq!(frame["replace"], true);
}

#[tokio::test]
async fn redirect_wins_over_a_patch_queued_in_the_same_callback() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "counter", &csrf, None).await;
    expect_render(&mut ws, "r1").await;
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "patch_then_redirect", "payload": {}}),
    )
    .await;
    // Only the redirect is observed — the queued patch is dropped, matching how
    // queued stream ops are already dropped in this scenario.
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "redirect");
    assert_eq!(frame["to"], "/done");

    let end = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("connection ends within timeout");
    assert!(
        matches!(end, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected the stream to end, got {end:?}"
    );
}

#[tokio::test]
async fn joins_are_capped_per_connection() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;

    // Fill the connection's session budget (64 joined views)…
    for i in 0..64 {
        let r = format!("r{i}");
        join(&mut ws, &r, "counter", &csrf, None).await;
        expect_render(&mut ws, &r).await;
    }
    // …the 65th join is refused — fatally for its ref only.
    join(&mut ws, "r64", "counter", &csrf, None).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    assert_eq!(frame["ref"], "r64");
    assert_eq!(frame["code"], 4400);
    assert_eq!(frame["fatal"], true);

    // A leave frees budget: the same join now succeeds.
    send_json(&mut ws, json!({"t": "leave", "ref": "r0"})).await;
    join(&mut ws, "r64", "counter", &csrf, None).await;
    expect_render(&mut ws, "r64").await;
}

#[tokio::test]
async fn stream_append_over_pubsub_sends_a_stream_frame_and_skips_the_render() {
    let (addr, config, pubsub) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "chat", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "chat", &csrf, None).await;
    let shell = expect_render(&mut ws, "r1").await;
    assert!(
        shell.contains("rush-stream"),
        "join renders the stream shell: {shell}"
    );

    // A message from "elsewhere in the app" arrives via pub/sub. handle_info appends
    // to the DOM list but leaves the shell unchanged, so the wire carries exactly one
    // small Stream frame and NO Render frame (the byte-identical render is skipped).
    pubsub.broadcast("chat", b"<b>hi</b>".to_vec());
    let ops = expect_stream(&mut ws, "r1").await;
    assert_eq!(ops[0]["op"], "insert");
    assert_eq!(ops[0]["container"], "log");
    assert_eq!(ops[0]["id"], "m-1");
    assert_eq!(ops[0]["at"], "end");
    let html = ops[0]["html"].as_str().unwrap();
    assert!(
        html.contains("&lt;b&gt;hi&lt;/b&gt;"),
        "stream body is escaped: {html}"
    );
    // The pong barrier proves no Render frame was queued behind the Stream frame.
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn a_changed_render_ships_before_the_stream_frame() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "chat", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "chat", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // A local "post" both bumps the shell counter (render changes) and appends an item.
    // The Render frame must arrive first (it updates the non-stream DOM), then the Stream.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "post", "payload": {}}),
    )
    .await;
    let render = expect_render(&mut ws, "r1").await;
    assert!(
        render.contains("<span id=\"n\">1</span>"),
        "shell counter bumped: {render}"
    );
    let ops = expect_stream(&mut ws, "r1").await;
    assert_eq!(ops[0]["id"], "m-1");
    assert!(ops[0]["html"].as_str().unwrap().contains("local"));
}

#[tokio::test]
async fn a_panicking_render_still_flushes_queued_stream_ops() {
    let (addr, config, _) = serve(Environment::Development).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "panic_render", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "panic_render", &csrf, None).await;
    expect_render(&mut ws, "r1").await; // armed == false → the shell renders fine

    // "boom" queues a valid append, then render() panics. The panic must be caught and
    // reported WITHOUT swallowing the queued op — the Stream frame still ships.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "boom", "payload": {}}),
    )
    .await;
    let ops = expect_stream(&mut ws, "r1").await; // tolerates the dev error frame first
    assert_eq!(ops[0]["op"], "insert");
    assert_eq!(ops[0]["id"], "x");
    assert!(ops[0]["html"].as_str().unwrap().contains("survived"));
    // The connection survived the panic.
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn a_hook_originated_event_gets_a_reply_frame_addressed_to_its_hook_ref() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // A JS hook's this.pushEvent(...) frame: same shape as a rush-click event,
    // plus hook_ref. render() is constant, so the Reply is the ONLY frame that
    // ships — no Render frame precedes it.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:ping", "payload": {"n": 1}, "hook_ref": "h1"}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "reply");
    assert_eq!(frame["ref"], "r1");
    assert_eq!(frame["hook_ref"], "h1");
    assert_eq!(frame["payload"]["pong"], 2);
}

#[tokio::test]
async fn an_event_without_hook_ref_never_gets_a_reply_even_if_the_handler_calls_reply() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // A plain rush-click-shaped event (no hook_ref) hitting the same handler
    // that calls Socket::reply — there's no callback on the client to address a
    // reply to, so none ships. Ping/pong proves nothing arrived first.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:ping", "payload": {"n": 1}}),
    )
    .await;
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn a_reply_queued_by_a_non_hook_event_never_leaks_into_a_later_hook_events_reply() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // Socket::reply must be drained on EVERY event, not only ones that carry a
    // hook_ref — otherwise a reply queued here (no hook_ref, so nothing ships)
    // would sit in the socket and get misdelivered as the answer to the next
    // hook-tagged event below, even though ITS handler never replies.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:ping", "payload": {"n": 9}}),
    )
    .await;
    ping_pong(&mut ws).await;

    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:silent", "payload": {}, "hook_ref": "h9"}),
    )
    .await;
    ping_pong(&mut ws).await; // must STILL be silent — no leaked reply from the earlier call
}

#[tokio::test]
async fn a_stray_reply_from_mount_never_leaks_into_a_later_hook_events_reply() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    // HookView::mount calls Socket::reply as a misuse — there's no hook_ref at
    // join time for it to answer. The connection loop must discard it rather
    // than leave it queued to misdeliver as the answer to the first
    // hook-tagged event this ref ever handles.
    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:silent", "payload": {}, "hook_ref": "hM"}),
    )
    .await;
    ping_pong(&mut ws).await; // must be silent — no leaked mount-time reply
}

#[tokio::test]
async fn a_stray_reply_from_handle_info_never_leaks_into_a_later_hook_events_reply() {
    let (addr, config, pubsub) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // HookView::handle_info also misuses Socket::reply. The render carries
    // info_count, so this expect_render doubles as a barrier proving the
    // connection loop already ran (and discarded) that stray reply before the
    // next event below is sent.
    pubsub.broadcast("hookview-info", b"tick".to_vec());
    assert!(
        expect_render(&mut ws, "r1")
            .await
            .contains("data-info=\"1\"")
    );

    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:silent", "payload": {}, "hook_ref": "hI"}),
    )
    .await;
    ping_pong(&mut ws).await; // must be silent — no leaked handle_info reply
}

#[tokio::test]
async fn a_hook_ref_event_whose_handler_never_replies_sends_nothing() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // hook:silent is Handled but never calls Socket::reply — take_reply() is
    // None, so no Reply frame ships even though this event carried a hook_ref.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:silent", "payload": {}, "hook_ref": "h2"}),
    )
    .await;
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn push_event_reaches_the_client_as_pushevent_frames_in_call_order() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "hookview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    join(&mut ws, "r1", "hookview", &csrf, None).await;
    expect_render(&mut ws, "r1").await;

    // hook:notify calls Socket::push_event twice — a server -> hook push, not a
    // reply to anything. Both ship as their own PushEvent frame, in call order;
    // render() is constant, so no Render frame precedes them.
    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "hook:notify", "payload": {}}),
    )
    .await;
    let first = recv_json(&mut ws).await;
    assert_eq!(first["t"], "pushevent");
    assert_eq!(first["ref"], "r1");
    assert_eq!(first["event"], "chart:data");
    assert_eq!(first["payload"]["points"], json!([1, 2, 3]));

    let second = recv_json(&mut ws).await;
    assert_eq!(second["t"], "pushevent");
    assert_eq!(second["event"], "chart:label");
    assert_eq!(second["payload"], "done");
}

/// A server that begins shutting down tells every open socket to go away (1001) so the
/// client reconnects to the next process, instead of the drain waiting out its grace
/// period on a connection that never ends on its own.
#[tokio::test]
async fn shutdown_closes_open_sockets_with_going_away() {
    let (addr, config, _pubsub, state) = serve_with_state(Environment::Test).await;
    let mut ws = connect(addr, &Session::empty(), &config).await;
    state.request_shutdown();
    assert_eq!(recv_close_code(&mut ws).await, 1001);
}
