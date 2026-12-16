//! End-to-end tests for live file uploads: the two-hop signed-ticket round
//! trip (`Outgoing::UploadSlots` → `POST /live/uploads` → `Incoming::UploadComplete`)
//! over a **real** WebSocket and a **real** HTTP client, exercising both the
//! happy path and the security properties the ticket signatures exist for —
//! a forged/mismatched ticket must never let a client claim an entry it
//! didn't earn.

use std::time::Duration;

use futures_util::StreamExt;
use onrush_core::{Config, Environment};
use onrush_live::prelude::*;
use onrush_live::server;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::{AppState, MemoryStorage, SharedStorage};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Declares one `avatar` upload slot (max 2 entries, 1 KiB each, images
/// only), and copies `Socket::uploaded_entries` into its own state on the
/// synthetic `rush:upload_complete` event so `render()` — which has no
/// `Socket` access — can reflect them.
#[derive(Default)]
struct UploadView {
    entries: Vec<String>,
    error: Option<String>,
}

#[onrush_live::async_trait]
impl LiveView for UploadView {
    async fn mount(&mut self, _params: &Value, s: &mut Socket) {
        s.allow_upload(
            "avatar",
            UploadConfig {
                max_entries: 2,
                max_size: 1024,
                accept: vec!["image/*".to_string()],
            },
        );
    }
    async fn handle_event(&mut self, event: &str, payload: &Value, s: &mut Socket) -> EventResult {
        if event == "rush:upload_complete" {
            self.entries = s
                .uploaded_entries("avatar")
                .iter()
                .map(|e| format!("{}:{}:{}", e.entry_ref, e.filename, e.key))
                .collect();
            let _ = payload; // the entry is also on the payload; socket state is the source of truth here
            EventResult::Handled
        } else if event == "rush:upload_error" {
            self.error = Some(format!("{}:{}", payload["name"], payload["reason"]));
            EventResult::Handled
        } else {
            EventResult::Unhandled
        }
    }
    fn render(&self) -> String {
        format!(
            "<div rush-upload=\"avatar\">entries=[{}]{}</div>",
            self.entries.join(","),
            self.error
                .as_deref()
                .map(|e| format!(" error={e}"))
                .unwrap_or_default()
        )
    }
}

/// Declares a one-entry `avatar` slot and *consumes* the entry the moment
/// it's recorded (`clear_uploads`) — the documented second half of the upload
/// lifecycle, which has to keep working now that a slot ticket is only worth
/// the `max_entries` files it granted.
#[derive(Default)]
struct ConsumingUploadView {
    consumed: usize,
}

#[onrush_live::async_trait]
impl LiveView for ConsumingUploadView {
    async fn mount(&mut self, _params: &Value, s: &mut Socket) {
        s.allow_upload(
            "avatar",
            UploadConfig {
                max_entries: 1,
                max_size: 1024,
                accept: vec!["image/*".to_string()],
            },
        );
    }
    async fn handle_event(&mut self, event: &str, _payload: &Value, s: &mut Socket) -> EventResult {
        if event == "rush:upload_complete" {
            self.consumed += s.uploaded_entries("avatar").len();
            s.clear_uploads("avatar");
            EventResult::Handled
        } else {
            EventResult::Unhandled
        }
    }
    fn render(&self) -> String {
        format!(
            "<div rush-upload=\"avatar\">consumed={}</div>",
            self.consumed
        )
    }
}

async fn serve(environment: Environment) -> (std::net::SocketAddr, Config, SharedStorage) {
    let mut config = Config::for_test();
    config.environment = environment;
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let pubsub = PubSub::new();
    let storage: SharedStorage = std::sync::Arc::new(MemoryStorage::new());
    let state = AppState::new(&config, repo, pubsub).manage::<SharedStorage>(storage.clone());
    let registry = LiveRegistry::new()
        .register::<UploadView>("uploadview")
        .register::<ConsumingUploadView>("consumingview");
    let app = server::routes(registry).with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, storage)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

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

async fn send_json(ws: &mut WsStream, value: Value) {
    futures_util::SinkExt::send(ws, Message::Text(value.to_string().into()))
        .await
        .expect("send");
}

async fn join(ws: &mut WsStream, r#ref: &str, view: &str, csrf: &str) {
    send_json(
        ws,
        json!({"t": "join", "ref": r#ref, "view": view, "csrf": csrf}),
    )
    .await;
}

/// Join, then collect the initial `render` and `uploadslots` frames (order:
/// render first — `force: true` always sends one on join — then the slot
/// announcement `push_render` appends once mount's `allow_upload` needs a
/// token minted). Returns the announced slots' JSON array.
async fn join_and_get_slots(ws: &mut WsStream, r#ref: &str, view: &str, csrf: &str) -> Value {
    join(ws, r#ref, view, csrf).await;
    let render = recv_json(ws).await;
    assert_eq!(render["t"], "render", "expected the initial render first");
    let slots = recv_json(ws).await;
    assert_eq!(
        slots["t"], "uploadslots",
        "expected the slot announcement next"
    );
    assert_eq!(slots["ref"], r#ref);
    slots["slots"].clone()
}

async fn ping_pong(ws: &mut WsStream) {
    send_json(ws, json!({"t": "ping"})).await;
    let frame = recv_json(ws).await;
    assert_eq!(frame["t"], "pong", "expected pong, got {frame}");
}

/// POST a file to `/live/uploads` via a real multipart request, carrying the
/// same session cookie the WebSocket connection used — the route now binds
/// the slot ticket to the minting session (see `upload_grant`'s session
/// check), so a request presenting no cookie at all would be refused
/// regardless of how valid the ticket otherwise is. Returns the response
/// status and body (parsed as JSON on success).
#[allow(clippy::too_many_arguments)]
async fn post_upload(
    addr: std::net::SocketAddr,
    session: &Session,
    config: &Config,
    ticket: &str,
    entry_ref: &str,
    filename: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> (reqwest::StatusCode, Value) {
    let form = reqwest::multipart::Form::new()
        .text("ticket", ticket.to_string())
        .text("entry_ref", entry_ref.to_string())
        .part(
            "file",
            reqwest::multipart::Part::bytes(bytes)
                .file_name(filename.to_string())
                .mime_str(content_type)
                .unwrap(),
        );
    let cookie = format!(
        "{}={}",
        onrush_web::session::COOKIE_NAME,
        session.sign(&config.secret_key_base)
    );
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/live/uploads"))
        .header("Cookie", cookie)
        .multipart(form)
        .send()
        .await
        .expect("http request");
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn a_full_upload_round_trips_from_slot_ticket_to_recorded_entry() {
    let (addr, config, storage) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    assert_eq!(slots.as_array().unwrap().len(), 1);
    let slot = &slots[0];
    assert_eq!(slot["name"], "avatar");
    assert_eq!(slot["max_entries"], 2);
    assert_eq!(slot["max_size"], 1024);
    assert_eq!(slot["accept"], json!(["image/*"]));
    let ticket = slot["ticket"].as_str().unwrap().to_string();

    let (status, body) = post_upload(
        addr,
        &session,
        &config,
        &ticket,
        "e1",
        "cat.png",
        "image/png",
        b"fake-png-bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "upload rejected: {body}");
    let completion = body["ticket"]
        .as_str()
        .expect("completion ticket")
        .to_string();

    send_json(
        &mut ws,
        json!({"t": "uploadcomplete", "ref": "r1", "name": "avatar", "ticket": completion}),
    )
    .await;
    let render = recv_json(&mut ws).await;
    assert_eq!(render["t"], "render");
    let html = render["html"].as_str().unwrap();
    assert!(
        html.contains("e1:cat.png:"),
        "entry missing from render: {html}"
    );

    // The bytes actually landed in storage, not just the wire-level ticket dance.
    let key_start = html.find("e1:cat.png:").unwrap() + "e1:cat.png:".len();
    let key = html[key_start..html.find(']').unwrap()].to_string();
    let stored = storage.load(&key).await.unwrap().expect("stored bytes");
    assert_eq!(&stored[..], b"fake-png-bytes");
}

/// Run one whole upload round trip on a **fresh session** — join with the
/// default `r1` ref, upload `cat.png` as entry `e1` — and return the storage
/// key the view saw for it. Every value the client picks is identical between
/// calls, so any difference in the returned key comes from the server alone.
async fn upload_on_a_fresh_session(
    addr: std::net::SocketAddr,
    config: &Config,
    bytes: &'static [u8],
) -> String {
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    let (status, body) = post_upload(
        addr,
        &session,
        config,
        &ticket,
        "e1",
        "cat.png",
        "image/png",
        bytes.to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "upload rejected: {body}");
    let completion = body["ticket"]
        .as_str()
        .expect("completion ticket")
        .to_string();

    send_json(
        &mut ws,
        json!({"t": "uploadcomplete", "ref": "r1", "name": "avatar", "ticket": completion}),
    )
    .await;
    let render = recv_json(&mut ws).await;
    assert_eq!(render["t"], "render");
    let html = render["html"].as_str().unwrap();
    let key_start = html.find("e1:cat.png:").unwrap() + "e1:cat.png:".len();
    html[key_start..html.find(']').unwrap()].to_string()
}

/// Two sessions uploading the same filename, through the same slot, with the
/// same (default, deterministic) `ref`/`entry_ref` must land on two *different*
/// storage keys. The key carries a server-generated random segment, so nothing
/// a client sends can aim its bytes at an object another session stored — the
/// overwrite the old, purely client-derived key made trivial.
#[tokio::test]
async fn two_sessions_uploading_the_same_filename_do_not_share_a_storage_key() {
    let (addr, config, storage) = serve(Environment::Test).await;

    let victim_key = upload_on_a_fresh_session(addr, &config, b"victim-bytes").await;
    let attacker_key = upload_on_a_fresh_session(addr, &config, b"attacker-bytes").await;

    assert_ne!(
        victim_key, attacker_key,
        "identical client-chosen values must not produce the same storage key"
    );
    // Neither object was clobbered by the other: both still hold their own bytes.
    let victim = storage
        .load(&victim_key)
        .await
        .unwrap()
        .expect("victim object");
    assert_eq!(&victim[..], b"victim-bytes");
    let attacker = storage
        .load(&attacker_key)
        .await
        .unwrap()
        .expect("attacker object");
    assert_eq!(&attacker[..], b"attacker-bytes");
}

#[tokio::test]
async fn oversized_file_is_rejected_by_the_route_itself() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    // The slot's max_size is 1024 bytes.
    let (status, _) = post_upload(
        addr,
        &session,
        &config,
        &ticket,
        "e1",
        "huge.png",
        "image/png",
        vec![0u8; 2048],
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn disallowed_content_type_is_rejected_by_the_route_itself() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    // The slot only accepts image/*.
    let (status, _) = post_upload(
        addr,
        &session,
        &config,
        &ticket,
        "resume.pdf",
        "resume.pdf",
        "application/pdf",
        b"%PDF-1.4".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

/// The slot says `image/*`; the client says `image/png` and sends an HTML
/// document named `evil.html`. Both client assertions satisfy the slot — the
/// bytes are what refuse it, so the object never reaches the storage root as
/// markup on the app's own origin.
#[tokio::test]
async fn html_bytes_are_refused_by_an_image_slot_however_the_client_labels_them() {
    let (addr, config, storage) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    let (status, _) = post_upload(
        addr,
        &session,
        &config,
        &ticket,
        "e1",
        "evil.html",
        "image/png",
        b"<!DOCTYPE html><script>alert(document.domain)</script>".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(
        storage
            .load("live-uploads/r1/avatar/e1-evil.html")
            .await
            .unwrap()
            .is_none(),
        "nothing may have been stored"
    );
}

/// Content the slot does accept still can't choose its own extension: the stored
/// key's extension comes from the sniffed format, so a hostile filename can't
/// make the object an HTML document under a publicly served storage root.
#[tokio::test]
async fn the_stored_key_takes_its_extension_from_the_bytes() {
    let (addr, config, storage) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(b"pixels");
    let (status, body) = post_upload(
        addr,
        &session,
        &config,
        &ticket,
        "e1",
        "evil.html",
        "image/png",
        png.clone(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "a real PNG is accepted");
    let completion = body["ticket"].as_str().unwrap().to_string();

    send_json(
        &mut ws,
        json!({"t": "uploadcomplete", "ref": "r1", "name": "avatar", "ticket": completion}),
    )
    .await;
    let render = recv_json(&mut ws).await;
    let html = render["html"].as_str().unwrap();
    // The entry still reports the client's filename verbatim (display only); the
    // *key* is the server's.
    // The key's middle segment is server-generated randomness, so match on the
    // shape rather than the literal: what matters is that the extension came
    // from the sniffed bytes (`.png`) and not from the client's `evil.html`.
    let key = html
        .split("e1:evil.html:")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .expect("rendered entry carries the stored key: {html}")
        .to_string();
    assert!(
        key.starts_with("live-uploads/r1/avatar/") && key.ends_with("-evil.png"),
        "stored key should end in the sniffed extension: {html}"
    );
    assert!(
        !key.contains(".html"),
        "the client's extension must not survive into the key: {html}"
    );
    let stored = storage.load(&key).await.unwrap().expect("stored bytes");
    assert_eq!(&stored[..], &png[..]);
}

#[tokio::test]
async fn a_forged_slot_ticket_is_rejected() {
    let (addr, config, _) = serve(Environment::Test).await;
    let (status, _) = post_upload(
        addr,
        &Session::empty(),
        &config,
        "not-a-real-ticket.forged",
        "e1",
        "cat.png",
        "image/png",
        b"x".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_stolen_slot_ticket_is_useless_without_the_matching_session_cookie() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    // The ticket is genuine and unexpired — but presented with a DIFFERENT
    // session's cookie (as if it had leaked to another browser/session
    // entirely). Ticket possession alone must not be a sufficient bearer
    // credential.
    let attacker_session = Session::empty();
    let (status, _) = post_upload(
        addr,
        &attacker_session,
        &config,
        &ticket,
        "e1",
        "cat.png",
        "image/png",
        b"bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    // The SAME ticket still works for the session it was actually minted for.
    let (status, _) = post_upload(
        addr,
        &session,
        &config,
        &ticket,
        "e1",
        "cat.png",
        "image/png",
        b"bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK);
}

#[tokio::test]
async fn a_forged_completion_ticket_records_nothing() {
    let (addr, config, _) = serve(Environment::Development).await; // dev: error frame carries a reason
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;

    send_json(
        &mut ws,
        json!({"t": "uploadcomplete", "ref": "r1", "name": "avatar", "ticket": "forged.garbage"}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["t"], "error",
        "a forged ticket must not silently record an entry"
    );
    assert!(!frame["reason"].as_str().unwrap_or("").is_empty());
    ping_pong(&mut ws).await; // nothing further ships
}

#[tokio::test]
async fn a_completion_ticket_cannot_be_relayed_to_a_different_ref() {
    let (addr, config, _) = serve(Environment::Development).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;

    // Two independent views on the same connection, each with its own slot ticket.
    let slots_r1 = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let slots_r2 = join_and_get_slots(&mut ws, "r2", "uploadview", &csrf).await;
    let ticket_r1 = slots_r1[0]["ticket"].as_str().unwrap().to_string();
    let _ = &slots_r2;

    let (status, body) = post_upload(
        addr,
        &session,
        &config,
        &ticket_r1,
        "e1",
        "cat.png",
        "image/png",
        b"bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let completion = body["ticket"].as_str().unwrap().to_string();

    // The completion ticket is bound to r1's upload — relaying it as if it were
    // r2's must be refused, not silently recorded against the wrong view.
    send_json(
        &mut ws,
        json!({"t": "uploadcomplete", "ref": "r2", "name": "avatar", "ticket": completion}),
    )
    .await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "error");
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn consuming_the_entries_earns_a_fresh_ticket_and_a_fresh_budget() {
    let (addr, config, _) = serve(Environment::Development).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "consumingview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "consumingview", &csrf).await;
    let first_ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    // The slot grants one file; upload it and relay the completion, which the
    // view answers by consuming (clearing) the entry.
    let (status, body) = post_upload(
        addr,
        &session,
        &config,
        &first_ticket,
        "e1",
        "cat.png",
        "image/png",
        b"bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "first upload: {body}");
    send_json(
        &mut ws,
        json!({"t": "uploadcomplete", "ref": "r1", "name": "avatar", "ticket": body["ticket"]}),
    )
    .await;
    let render = recv_json(&mut ws).await;
    assert_eq!(render["t"], "render");
    assert!(render["html"].as_str().unwrap().contains("consumed=1"));

    // Consuming retires the spent ticket, so the server announces a fresh one.
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["t"], "uploadslots",
        "consuming the entries must re-announce the slot: {frame}"
    );
    let second_ticket = frame["slots"][0]["ticket"].as_str().unwrap().to_string();
    assert_ne!(second_ticket, first_ticket, "a re-mint must be a new grant");

    // The new ticket carries its own budget: the next round works.
    let (status, body) = post_upload(
        addr,
        &session,
        &config,
        &second_ticket,
        "e2",
        "cat.png",
        "image/png",
        b"bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "second round: {body}");

    // The retired one doesn't: a client can't keep the old grants around and
    // spend them all later.
    let (status, _) = post_upload(
        addr,
        &session,
        &config,
        &first_ticket,
        "e3",
        "cat.png",
        "image/png",
        b"bytes".to_vec(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn uploads_past_max_entries_are_refused_before_anything_is_stored() {
    let (addr, config, _) = serve(Environment::Development).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    let slots = join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;
    let ticket = slots[0]["ticket"].as_str().unwrap().to_string();

    // max_entries is 2 — fill the slot.
    for i in 0..2 {
        let entry_ref = format!("e{i}");
        let (status, body) = post_upload(
            addr,
            &session,
            &config,
            &ticket,
            &entry_ref,
            "cat.png",
            "image/png",
            b"bytes".to_vec(),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::OK);
        let completion = body["ticket"].as_str().unwrap().to_string();
        send_json(
            &mut ws,
            json!({"t": "uploadcomplete", "ref": "r1", "name": "avatar", "ticket": completion}),
        )
        .await;
        let render = recv_json(&mut ws).await;
        assert_eq!(render["t"], "render");
    }

    // A third upload on the same ticket: the route has no live Socket to ask
    // how many entries the slot holds, but it does know what the ticket
    // granted, and it has already stored that many files for it. The bytes
    // must never reach storage — the client controls `entry_ref`, so a route
    // that stored them and left the cap to the (never-relayed) completion
    // would let one ticket persist unbounded objects.
    for entry_ref in ["e2", "e3"] {
        let (status, body) = post_upload(
            addr,
            &session,
            &config,
            &ticket,
            entry_ref,
            "cat.png",
            "image/png",
            b"bytes".to_vec(),
        )
        .await;
        assert_eq!(
            status,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "upload past the granted max_entries must be refused"
        );
        assert!(
            body["ticket"].is_null(),
            "a refused upload must not mint a completion ticket: {body}"
        );
    }
    // Nothing arrived over the socket for those attempts, and the connection is
    // untouched.
    ping_pong(&mut ws).await;
}

#[tokio::test]
async fn a_client_reported_upload_error_reaches_the_view() {
    let (addr, config, _) = serve(Environment::Test).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "uploadview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    join_and_get_slots(&mut ws, "r1", "uploadview", &csrf).await;

    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "rush:upload_error",
               "payload": {"name": "avatar", "filename": "big.png", "reason": "too_large", "status": 413}}),
    )
    .await;
    let render = recv_json(&mut ws).await;
    assert_eq!(render["t"], "render");
    let html = render["html"].as_str().unwrap();
    assert!(
        html.contains("error=\"avatar\":\"too_large\""),
        "the view never saw the upload error: {html}"
    );
}

#[tokio::test]
async fn an_unhandled_upload_error_is_not_a_typo_warning() {
    // ConsumingUploadView returns Unhandled for everything but upload_complete;
    // like that event, rush:upload_error is reserved, so dev mode sends no error frame.
    let (addr, config, _) = serve(Environment::Development).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let _ = live_container(&session, "consumingview", &Value::Null);
    let mut ws = connect(addr, &session, &config).await;
    join_and_get_slots(&mut ws, "r1", "consumingview", &csrf).await;

    send_json(
        &mut ws,
        json!({"t": "event", "ref": "r1", "event": "rush:upload_error",
               "payload": {"name": "avatar", "reason": "server"}}),
    )
    .await;
    // Nothing changed, so no render ships either: the next frame is the pong.
    ping_pong(&mut ws).await;
}
