//! Issue #190: what a **revoked** session cookie can still do over the live layer.
//!
//! A live socket is where a stolen cookie pays off best: an HTTP request re-resolves its actor
//! on every hit, while a WebSocket resolves once and then serves reads *and writes* as that
//! identity for as long as it stays open. `Socket::actor()` and `Socket::allows()` are
//! synchronous, so they cannot consult an async `SessionAuthVerifier` themselves — the check
//! runs once, at the upgrade, and a rejected cookie has its identity stripped before any view
//! sees it.
//!
//! These tests drive a **real** upgrade and a **real** multipart POST (the same harness shape as
//! `ws.rs` and `uploads.rs`) with a stand-in verifier that rejects one user id — the shape
//! `onrush_auth::SessionRevocationVerifier` has, without dragging the auth extension into this
//! crate's dev-dependencies. What they pin is the *hook being consulted*, on both live entry
//! points, plus the opt-in contract: no verifier installed, no behaviour change.
//!
//! Deliberately **not** pinned here, because it is still open (see `drop_revoked_identity`): a
//! revocation issued *after* a socket is already open. That socket keeps its identity until it
//! closes.

use std::time::Duration;

use futures_util::StreamExt;
use onrush_core::{AnyId, Config};
use onrush_live::prelude::*;
use onrush_live::server;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::authz::{
    ConnectionRecheckInterval, SessionAuthVerifier, SharedSessionAuthVerifier,
    notify_credential_revoked,
};
use onrush_web::session::USER_ID_KEY;
use onrush_web::{AppState, MemoryStorage, Session, SharedStorage};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// The revoked user in every test below; `OTHER_USER` stands in for everyone else.
const REVOKED_USER: i64 = 7;
const OTHER_USER: i64 = 8;

/// Rejects exactly one user id, accepts all others — the same verdict shape
/// `onrush_auth::SessionRevocationVerifier` produces from an `auth_version` comparison, with
/// none of the machinery (this crate has no `onrush-auth` dependency, by design).
struct RevokedUser(i64);

#[onrush_live::async_trait]
impl SessionAuthVerifier for RevokedUser {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        user_id != self.0
    }
}

/// The same verdict, but **movable while a connection is open** — which is the whole subject of
/// the teardown tests: a session that verified at the upgrade and stops verifying later. Stands
/// in for an `auth_version` bump landing in the database mid-connection, from this process or
/// any other.
#[derive(Clone, Default)]
struct Revocations(std::sync::Arc<std::sync::Mutex<std::collections::HashSet<AnyId>>>);

impl Revocations {
    fn revoke(&self, user_id: impl Into<AnyId>) {
        self.0.lock().unwrap().insert(user_id.into());
    }
}

#[onrush_live::async_trait]
impl SessionAuthVerifier for Revocations {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        !self.0.lock().unwrap().contains(&user_id)
    }
}

/// Renders who the socket thinks it is, from **both** identity surfaces a view has: the
/// resolved `Actor`, and the raw session a view may read directly. Both have to agree.
#[derive(Default)]
struct WhoAmI {
    // The actor's id as text (`AnyId`'s Display), so a uuid user renders as itself rather
    // than vanishing behind the i64-only `user_id()`.
    actor_user: Option<String>,
    session_user: Option<i64>,
}

#[onrush_live::async_trait]
impl LiveView for WhoAmI {
    async fn mount(&mut self, _params: &Value, socket: &mut Socket) {
        self.actor_user = socket.actor().user_any_id().map(|id| id.to_string());
        self.session_user = socket
            .session()
            .get(USER_ID_KEY)
            .and_then(|v| v.parse::<i64>().ok());
    }
    fn render(&self) -> String {
        format!(
            "<div>actor={} session={}</div>",
            self.actor_user
                .clone()
                .unwrap_or_else(|| "anonymous".into()),
            self.session_user
                .map(|id| id.to_string())
                .unwrap_or_else(|| "anonymous".into()),
        )
    }
}

/// Declares a one-entry `avatar` upload slot, so a join mints a **real** slot ticket — the only
/// way to prove the upload route's identity check does anything, since a forged ticket is
/// refused on its own merits either way.
#[derive(Default)]
struct Uploader;

#[onrush_live::async_trait]
impl LiveView for Uploader {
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
    fn render(&self) -> String {
        "<div rush-upload=\"avatar\"></div>".to_string()
    }
}

/// A live server whose verifier can be flipped while connections are open, plus the knob that
/// makes the periodic re-check observable in a test: `recheck` becomes the connection's
/// re-verification cadence instead of the 30-second production default. Note that
/// `ConnectionRecheckInterval::effective` clamps it to `ConnectionRecheckInterval::MIN` (100ms), so a
/// smaller value here means "as fast as the framework allows", not the literal number.
async fn serve_revocable(
    recheck: Duration,
) -> (std::net::SocketAddr, Config, Revocations, AppState) {
    let config = Config::for_test();
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let revocations = Revocations::default();
    let state = AppState::new(&config, repo, PubSub::new())
        .manage(std::sync::Arc::new(revocations.clone()) as SharedSessionAuthVerifier)
        .manage(ConnectionRecheckInterval(recheck));
    let registry = LiveRegistry::new().register::<WhoAmI>("whoami");
    let app = server::routes(registry).with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, revocations, state)
}

/// Read frames until the socket closes, returning the close code the server sent (`None` if the
/// stream ended without one). Bounded, so a *failure* to tear down shows up as a timeout with a
/// clear message rather than a test that hangs.
async fn close_code_within(ws: &mut WsStream, limit: Duration) -> Option<u16> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = timeout(remaining, ws.next())
            .await
            .expect("the connection should have been closed by now, but it is still open");
        match next {
            Some(Ok(Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
            // Renders and other traffic can arrive before the close; keep reading.
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

/// A live server with the stand-in verifier installed (or not, for the opt-in test).
async fn serve(verifier: bool) -> (std::net::SocketAddr, Config, SharedStorage) {
    serve_with_config(verifier, Config::for_test()).await
}

async fn serve_with_config(
    verifier: bool,
    config: Config,
) -> (std::net::SocketAddr, Config, SharedStorage) {
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let storage: SharedStorage = std::sync::Arc::new(MemoryStorage::new());
    let mut state =
        AppState::new(&config, repo, PubSub::new()).manage::<SharedStorage>(storage.clone());
    if verifier {
        state = state
            .manage(std::sync::Arc::new(RevokedUser(REVOKED_USER)) as SharedSessionAuthVerifier);
    }
    let registry = LiveRegistry::new()
        .register::<WhoAmI>("whoami")
        .register::<Uploader>("uploader");
    let app = server::routes(registry).with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, storage)
}

/// A session cookie for `user_id`, exactly as `log_in` would leave it.
fn session_for(user_id: impl Into<AnyId>) -> Session {
    let session = Session::empty();
    session.put_user_id(user_id);
    // Materialize the CSRF token *before* the cookie is signed: it lives in the session data, so
    // a token minted after signing would never reach the server and every join would be refused
    // with `ERR_CSRF` — the same reason `uploads.rs` reads it up front.
    let _ = session.csrf_token();
    session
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

/// Join `whoami` and return the HTML it rendered.
async fn join_and_render(ws: &mut WsStream, session: &Session) -> String {
    let csrf = session.csrf_token();
    futures_util::SinkExt::send(
        ws,
        Message::Text(
            json!({"t": "join", "ref": "r1", "view": "whoami", "csrf": csrf})
                .to_string()
                .into(),
        ),
    )
    .await
    .expect("send join");
    let frame = recv_json(ws).await;
    assert_eq!(frame["t"], "render", "expected a render frame, got {frame}");
    frame["html"].as_str().unwrap_or_default().to_string()
}

/// Join `uploader` and return the slot ticket the server minted for this session.
async fn join_and_get_ticket(ws: &mut WsStream, session: &Session) -> String {
    let csrf = session.csrf_token();
    futures_util::SinkExt::send(
        ws,
        Message::Text(
            json!({"t": "join", "ref": "u1", "view": "uploader", "csrf": csrf})
                .to_string()
                .into(),
        ),
    )
    .await
    .expect("send join");
    let render = recv_json(ws).await;
    assert_eq!(render["t"], "render", "expected the initial render first");
    let slots = recv_json(ws).await;
    assert_eq!(slots["t"], "uploadslots", "expected the slot announcement");
    slots["slots"][0]["ticket"]
        .as_str()
        .expect("the slot carries a ticket")
        .to_string()
}

#[tokio::test]
async fn a_revoked_cookie_opens_the_socket_as_anonymous() {
    let (addr, config, _storage) = serve(true).await;
    let session = session_for(REVOKED_USER);
    let mut ws = connect(addr, &session, &config).await;

    // Both surfaces agree: no identity reaches the view. Before this check existed, `actor`
    // read `Actor::user(7)` here and every owner-scoped read *and write* the view performed
    // ran as the revoked user, for the socket's whole lifetime.
    let html = join_and_render(&mut ws, &session).await;
    assert!(
        html.contains("actor=anonymous"),
        "a revoked cookie must not resolve to a user: {html}"
    );
    assert!(
        html.contains("session=anonymous"),
        "a view reading the session directly must see the revocation too: {html}"
    );
}

#[tokio::test]
async fn an_unrelated_users_cookie_is_untouched() {
    let (addr, config, _storage) = serve(true).await;
    let session = session_for(OTHER_USER);
    let mut ws = connect(addr, &session, &config).await;

    // The verifier is per-user, not a kill switch: everyone else connects exactly as before.
    let html = join_and_render(&mut ws, &session).await;
    assert!(
        html.contains(&format!("actor={OTHER_USER}")),
        "an unrevoked session must keep its identity: {html}"
    );
    assert!(html.contains(&format!("session={OTHER_USER}")), "{html}");
}

#[tokio::test]
async fn with_no_verifier_installed_nothing_changes() {
    let (addr, config, _storage) = serve(false).await;
    let session = session_for(REVOKED_USER);
    let mut ws = connect(addr, &session, &config).await;

    // The opt-in contract (#187): an app that manages no verifier gets the old behaviour,
    // including for the very id the other tests revoke.
    let html = join_and_render(&mut ws, &session).await;
    assert!(
        html.contains(&format!("actor={REVOKED_USER}")),
        "no verifier managed must mean no behaviour change: {html}"
    );
}

/// POST a file to `/live/uploads` with `session`'s cookie and `ticket`, returning the status.
async fn post_upload(
    addr: std::net::SocketAddr,
    session: &Session,
    config: &Config,
    ticket: &str,
) -> reqwest::StatusCode {
    let form = reqwest::multipart::Form::new()
        .text("ticket", ticket.to_string())
        .text("entry_ref", "e1")
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"\x89PNG\r\n\x1a\n".to_vec())
                .file_name("a.png".to_string())
                .mime_str("image/png")
                .unwrap(),
        );
    let cookie = format!(
        "{}={}",
        onrush_web::session::COOKIE_NAME,
        session.sign(&config.secret_key_base)
    );
    reqwest::Client::new()
        .post(format!("http://{addr}/live/uploads"))
        .header("Cookie", cookie)
        .multipart(form)
        .send()
        .await
        .expect("http request")
        .status()
}

/// `POST /live/uploads` resolves no actor of its own, and a slot ticket is bound to
/// `session.csrf_token()` — which a revocation does not move. So a revoked session holding a
/// ticket it minted while still valid could keep storing objects; the route has to ask.
#[tokio::test]
async fn a_revoked_cookie_cannot_store_objects_with_a_ticket_it_minted() {
    let (addr, config, _storage) = serve(true).await;
    let revoked = session_for(REVOKED_USER);
    let mut ws = connect(addr, &revoked, &config).await;
    let ticket = join_and_get_ticket(&mut ws, &revoked).await;

    assert_eq!(
        post_upload(addr, &revoked, &config, &ticket).await,
        reqwest::StatusCode::FORBIDDEN,
        "a revoked session must not be able to store objects"
    );
}

/// The control for the test above: the identical flow, one user id over. Without it, a route
/// that simply refused every upload would pass — and the `403` above would prove nothing.
#[tokio::test]
async fn an_unrelated_users_upload_still_works() {
    let (addr, config, _storage) = serve(true).await;
    let session = session_for(OTHER_USER);
    let mut ws = connect(addr, &session, &config).await;
    let ticket = join_and_get_ticket(&mut ws, &session).await;

    assert_eq!(
        post_upload(addr, &session, &config, &ticket).await,
        reqwest::StatusCode::OK,
        "an unrevoked session's upload must still go through"
    );
}

// ---------------------------------------------------------------------------------------
// Teardown: a revocation that lands *after* the socket is already open.
//
// The upgrade check above only ever covered connections that were already revoked when they
// connected. A socket is precisely where that isn't enough: it resolves identity once and then
// serves reads and writes as that identity for as long as it stays open, so "log out
// everywhere" left the one session that mattered most untouched.
// ---------------------------------------------------------------------------------------

/// The guarantee, driven by the periodic re-check alone — **no broadcast is sent here**. This
/// is the case that has to hold when a revocation happens somewhere this process never sees:
/// another node, a migration, an admin at a psql prompt.
#[tokio::test]
async fn a_socket_already_open_is_torn_down_after_a_revocation() {
    let (addr, config, revocations, _state) = serve_revocable(Duration::from_millis(50)).await;
    let session = session_for(REVOKED_USER);
    let mut ws = connect(addr, &session, &config).await;

    // It joins normally: at this point the session is perfectly valid.
    let html = join_and_render(&mut ws, &session).await;
    assert!(
        html.contains(&format!("actor={REVOKED_USER}")),
        "the connection should start out authenticated: {html}"
    );

    // …and now the account's sessions are revoked, with nothing told to this connection.
    revocations.revoke(REVOKED_USER);

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401),
        "an open socket must be closed once its session stops verifying"
    );
}

/// The same property, reached immediately instead of on the next tick. The cadence here is set
/// far longer than the test's own patience, so a pass can *only* come from the broadcast — if
/// the notification path silently stopped working, this fails while the test above still
/// passes, which is the whole point of testing them apart.
#[tokio::test]
async fn a_revocation_notice_tears_the_socket_down_without_waiting_for_the_tick() {
    let (addr, config, revocations, state) = serve_revocable(Duration::from_secs(3600)).await;
    let session = session_for(REVOKED_USER);
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;

    revocations.revoke(REVOKED_USER);
    notify_credential_revoked(&state, REVOKED_USER);

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401),
        "a `rush:credential_revoked` notice must tear the connection down immediately"
    );
}

/// A notice carries no verdict — it says "ask again", and the verifier answers. So a session
/// that still verifies survives one, which is what keeps the broadcast from being a remote
/// logout button: it is exactly the case of a user changing their own password (re-issued a
/// cookie at the new version in the same request) while their other tabs are being evicted.
#[tokio::test]
async fn a_notice_for_a_session_that_still_verifies_changes_nothing() {
    let (addr, config, _revocations, state) = serve_revocable(Duration::from_secs(3600)).await;
    let session = session_for(OTHER_USER);
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;

    // Notify without revoking: the verifier is consulted and says the session is fine.
    notify_credential_revoked(&state, OTHER_USER);

    // Still serving: a ping/pong round trip proves the connection is alive rather than merely
    // "not yet closed".
    futures_util::SinkExt::send(
        &mut ws,
        Message::Text(json!({"t": "ping"}).to_string().into()),
    )
    .await
    .expect("send ping");
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["t"], "pong",
        "a notice must not disconnect a session the verifier still accepts: {frame}"
    );
}

/// Someone else's revocation is not this connection's business — neither trigger may touch it.
/// Without this, "tear down on any notice" would pass every test above while logging out the
/// entire application.
#[tokio::test]
async fn another_users_revocation_leaves_this_connection_alone() {
    let (addr, config, revocations, state) = serve_revocable(Duration::from_millis(50)).await;
    let session = session_for(OTHER_USER);
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;

    revocations.revoke(REVOKED_USER);
    notify_credential_revoked(&state, REVOKED_USER);

    // Long enough for many re-check ticks to have fired.
    tokio::time::sleep(Duration::from_millis(400)).await;
    futures_util::SinkExt::send(
        &mut ws,
        Message::Text(json!({"t": "ping"}).to_string().into()),
    )
    .await
    .expect("send ping");
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["t"], "pong",
        "unrelated user's revocation closed this connection: {frame}"
    );
}

/// An anonymous socket has no identity to lose: it must never be torn down, and it must not be
/// paying for a re-check either. The visible half is testable — the cost half is why
/// `watched_user` gates both the subscription and the tick.
#[tokio::test]
async fn an_anonymous_connection_is_never_torn_down() {
    let (addr, config, revocations, state) = serve_revocable(Duration::from_millis(50)).await;
    let session = Session::empty();
    let _ = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;

    // Revoke everyone in sight; none of it names this connection, which names nobody.
    revocations.revoke(REVOKED_USER);
    revocations.revoke(OTHER_USER);
    notify_credential_revoked(&state, REVOKED_USER);

    tokio::time::sleep(Duration::from_millis(400)).await;
    futures_util::SinkExt::send(
        &mut ws,
        Message::Text(json!({"t": "ping"}).to_string().into()),
    )
    .await
    .expect("send ping");
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["t"], "pong",
        "an anonymous connection was torn down: {frame}"
    );
}

#[tokio::test]
async fn previous_key_cookies_work_over_real_websocket_and_still_check_revocation() {
    let old_config = Config::for_test();
    let mut rotated = old_config.clone();
    rotated.secret_key_base_previous = Some(old_config.secret_key_base.clone());
    rotated.secret_key_base = "new-current-signing-key-78339a871f7b8b7eff919d14".into();
    let (addr, _, _) = serve_with_config(true, rotated).await;
    for (user, expected) in [
        (OTHER_USER, format!("actor={OTHER_USER}")),
        (REVOKED_USER, "actor=anonymous".into()),
    ] {
        let session = session_for(user);
        let mut ws = connect(addr, &session, &old_config).await;
        let html = join_and_render(&mut ws, &session).await;
        assert!(html.contains(&expected), "{html}");
        let _ = ws.close(None).await;
    }
}

// --- K7: a uuid user is revocable exactly like an integer one ---------------------------------
//
// A uuid session must resolve everywhere or nowhere: if the revocation watch still saw only
// integers, the cookie would resolve to a user while no teardown ever reached its socket.

fn uuid_user(last: u8) -> onrush_core::uuid::Uuid {
    format!("0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f{last:02x}")
        .parse()
        .unwrap()
}

#[tokio::test]
async fn a_uuid_users_socket_closes_on_notify_credential_revoked() {
    let (addr, config, revocations, state) = serve_revocable(Duration::from_secs(3600)).await;
    let user = uuid_user(1);
    let session = session_for(user);
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;

    revocations.revoke(user);
    notify_credential_revoked(&state, user);

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401),
        "a uuid user's socket must be torn down by the notice, not wait for the tick"
    );
}

#[tokio::test]
async fn a_uuid_users_socket_closes_on_the_periodic_recheck() {
    let (addr, config, revocations, _state) = serve_revocable(Duration::from_millis(50)).await;
    let user = uuid_user(2);
    let session = session_for(user);
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;
    revocations.revoke(user);
    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

#[tokio::test]
async fn another_uuid_users_revocation_leaves_this_socket_alone() {
    let (addr, config, revocations, state) = serve_revocable(Duration::from_millis(50)).await;
    let (me, other) = (uuid_user(3), uuid_user(4));
    let session = session_for(me);
    let mut ws = connect(addr, &session, &config).await;
    join_and_render(&mut ws, &session).await;

    revocations.revoke(other);
    notify_credential_revoked(&state, other);
    // An integer user with the same digits as nothing in particular is not this uuid either.
    revocations.revoke(1);
    notify_credential_revoked(&state, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;

    futures_util::SinkExt::send(
        &mut ws,
        Message::Text(json!({"t": "ping"}).to_string().into()),
    )
    .await
    .expect("send ping");
    let frame = recv_json(&mut ws).await;
    assert_eq!(frame["t"], "pong", "{frame}");
}

#[tokio::test]
async fn a_non_canonical_uuid_cookie_opens_anonymous_but_the_canonical_one_is_the_user() {
    let (addr, config, _revocations, _state) = serve_revocable(Duration::from_millis(50)).await;
    // Control: the canonical spelling IS a user, so the view can see a uuid actor at all.
    let canonical = Session::empty();
    canonical.put(USER_ID_KEY, "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60");
    let _ = canonical.csrf_token();
    let mut ws = connect(addr, &canonical, &config).await;
    let html = join_and_render(&mut ws, &canonical).await;
    assert!(
        html.contains("actor=0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60"),
        "{html}"
    );
    // The uppercase spelling of the same uuid is not an identity: anonymous.
    let session = Session::empty();
    session.put(USER_ID_KEY, "0190F3B0-7C41-7A52-8F4E-3B1C2D4E5F60");
    let _ = session.csrf_token();
    let mut ws = connect(addr, &session, &config).await;
    let html = join_and_render(&mut ws, &session).await;
    assert!(html.contains("actor=anonymous"), "{html}");
}
