//! End-to-end tests over a **real** WebSocket: upgrade + auth (session cookie
//! and bearer token), join/leave/publish, pub/sub delivery (both from a
//! client's own `Publish` frame and from plain server-side app code calling
//! `PubSub::broadcast` directly), policy enforcement, CSRF, cross-origin
//! rejection, malformed-frame protocol closes, and disconnect cleanup.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Extension;
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use onrush_channels::policy::{AllowAll, ChannelAction, ChannelPolicy, shared};
use onrush_channels::routes;
use onrush_core::{Actor, AnyId, Config};
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::authz::SharedBearerVerifier;
use onrush_web::{AppState, Session};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// A `BearerVerifier` mapping one fixed token to one fixed user id, standing
/// in for `onrush-auth::api_token::ApiTokenVerifier`'s real DB-digest lookup
/// — the point under test is `onrush-channels` calling *some* verifier, not
/// that crate's own crypto (mirrors the same pattern `onrush-json`'s and
/// `onrush-web::authz`'s own tests use).
struct FixedVerifier;
#[async_trait::async_trait]
impl onrush_web::authz::BearerVerifier for FixedVerifier {
    async fn verify(&self, _repo: &Repo, token: &str) -> Option<AnyId> {
        (token == "valid-token").then_some(7.into())
    }
}

/// Boot a real server (ephemeral port) with the channels route and `policy`
/// installed, `bearer` optionally wired up. Returns the address, the config
/// it runs under, and the pub/sub hub (so tests can broadcast from
/// "elsewhere in the app," proving delivery is symmetric regardless of
/// publisher).
async fn serve(
    policy: impl ChannelPolicy,
    bearer: Option<SharedBearerVerifier>,
) -> (SocketAddr, Config, PubSub) {
    let config = Config::for_test();
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let pubsub = PubSub::new();
    let mut state = AppState::new(&config, repo, pubsub.clone());
    if let Some(v) = bearer {
        state = state.manage(v);
    }
    let app = routes("/channels/websocket")
        .layer(Extension(shared(policy)))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, pubsub)
}

/// A router with no policy at all — proves the secure-by-default stance
/// (every join/publish denied) without needing a `serve()` policy param.
async fn serve_with_no_policy() -> (SocketAddr, Config, PubSub) {
    let config = Config::for_test();
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let pubsub = PubSub::new();
    let state = AppState::new(&config, repo, pubsub.clone());
    let app = routes("/channels/websocket").with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, pubsub)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open a client socket carrying the signed session cookie — the same way a
/// browser does after loading a page from the app.
async fn connect_with_cookie(addr: SocketAddr, session: &Session, config: &Config) -> WsStream {
    let mut request = format!("ws://{addr}/channels/websocket")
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

/// Open a client socket carrying a bearer token — what a non-browser/mobile
/// client does (its WS library, unlike a browser's native API, can set
/// arbitrary headers).
async fn connect_with_bearer(addr: SocketAddr, token: &str) -> WsStream {
    let mut request = format!("ws://{addr}/channels/websocket")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("ws upgrade");
    ws
}

/// Open a client socket with no auth at all — anonymous.
async fn connect_anonymous(addr: SocketAddr) -> WsStream {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/channels/websocket"))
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

async fn join(ws: &mut WsStream, r#ref: &str, topic: &str, csrf: Option<&str>) {
    let mut frame = json!({"type": "join", "ref": r#ref, "topic": topic});
    if let Some(c) = csrf {
        frame["csrf"] = Value::String(c.to_string());
    }
    send_json(ws, frame).await;
}

async fn publish(
    ws: &mut WsStream,
    r#ref: &str,
    topic: &str,
    event: &str,
    payload: Value,
    csrf: Option<&str>,
) {
    let mut frame = json!({"type": "publish", "ref": r#ref, "topic": topic, "event": event, "payload": payload});
    if let Some(c) = csrf {
        frame["csrf"] = Value::String(c.to_string());
    }
    send_json(ws, frame).await;
}

async fn leave(ws: &mut WsStream, r#ref: &str, topic: &str) {
    send_json(ws, json!({"type": "leave", "ref": r#ref, "topic": topic})).await;
}

/// A session with a logged-in user — CSRF is only required for an
/// *authenticated* session (see `require_csrf` in `server.rs`): an
/// anonymous session's cookie carries no privileged identity a cross-site
/// page could ride along with, so the CSRF tests below need this, not
/// `Session::empty()`.
fn logged_in_session() -> Session {
    let session = Session::empty();
    session.put(onrush_web::session::USER_ID_KEY, "1");
    session
}

// --- happy path -----------------------------------------------------------

#[tokio::test]
async fn join_publish_and_receive_the_broadcast_including_the_publisher() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "room:lobby", Some(&csrf)).await;
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "joined", "ref": "1", "topic": "room:lobby"})
    );

    publish(
        &mut ws,
        "2",
        "room:lobby",
        "shout",
        json!({"text": "hi"}),
        Some(&csrf),
    )
    .await;
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "published", "ref": "2", "topic": "room:lobby"})
    );

    // Delivered back to the publisher too — pub/sub doesn't distinguish sender
    // from subscriber, which is the "thin layer" contract this crate promises.
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "event", "topic": "room:lobby", "event": "shout", "payload": {"text": "hi"}})
    );
}

#[tokio::test]
async fn a_plain_pubsub_broadcast_from_app_code_reaches_a_joined_client() {
    // No `Publish` frame involved at all on the sending side — proves
    // channels and ordinary app code share the same topics symmetrically.
    let (addr, config, pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "announcements", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    pubsub.broadcast(
        "announcements",
        onrush_channels::encode("system", &json!({"msg": "deploying"})),
    );

    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "event", "topic": "announcements", "event": "system", "payload": {"msg": "deploying"}})
    );
}

#[tokio::test]
async fn rejoin_is_idempotent_no_duplicate_delivery() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "room", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
    join(&mut ws, "1", "room", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined"); // re-ack, not an error

    publish(&mut ws, "2", "room", "x", json!(null), Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "published");
    assert_eq!(recv_json(&mut ws).await["type"], "event");
    // Exactly one delivery: a second recv within a short bound must time out.
    assert!(
        timeout(Duration::from_millis(200), ws.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rejoining_an_already_joined_topic_still_requires_csrf() {
    // A rejoin re-acks without a new forwarder, but it's still a `Join`
    // frame — it must not skip the CSRF gate that every other join gets.
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = logged_in_session();
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    join(&mut ws, "1", "room", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    join(&mut ws, "2", "room", None).await; // rejoin, no csrf this time
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert!(resp["reason"].as_str().unwrap().contains("CSRF"));
}

#[tokio::test]
async fn leave_stops_further_delivery() {
    let (addr, config, pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "room", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    leave(&mut ws, "2", "room").await;
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "left", "ref": "2", "topic": "room"})
    );

    // Give the aborted forwarder a moment to wind down.
    tokio::time::sleep(Duration::from_millis(50)).await;
    pubsub.broadcast("room", onrush_channels::encode("x", &json!(null)));
    assert!(
        timeout(Duration::from_millis(200), ws.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn leaving_an_unjoined_topic_is_a_clean_ack_not_an_error() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    leave(&mut ws, "1", "never-joined").await;
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "left", "ref": "1", "topic": "never-joined"})
    );
}

#[tokio::test]
async fn ping_gets_a_pong() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    send_json(&mut ws, json!({"type": "ping"})).await;
    assert_eq!(recv_json(&mut ws).await, json!({"type": "pong"}));
}

// --- authorization ----------------------------------------------------------

#[tokio::test]
async fn no_policy_installed_denies_every_join_and_publish() {
    let (addr, config, _pubsub) = serve_with_no_policy().await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "anything", Some(&csrf)).await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert_eq!(resp["ref"], "1");
}

struct OwnTopicsOnly;
impl ChannelPolicy for OwnTopicsOnly {
    fn authorize(&self, actor: &Actor, topic: &str, _action: ChannelAction) -> bool {
        match topic.strip_prefix("user:") {
            Some(id) => matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid)),
            None => true,
        }
    }
}

#[tokio::test]
async fn a_denied_join_gets_an_error_and_installs_no_forwarder() {
    let (addr, config, pubsub) = serve(OwnTopicsOnly, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "user:999", Some(&csrf)).await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert_eq!(resp["ref"], "1");

    // No forwarder was installed: a broadcast has zero local subscribers.
    assert_eq!(pubsub.broadcast_local("user:999", b"x".to_vec()), 0);
}

#[tokio::test]
async fn a_denied_publish_is_not_broadcast() {
    let (addr, config, pubsub) = serve(OwnTopicsOnly, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    // A listener on the topic this connection isn't allowed to publish to.
    let mut listener = pubsub.subscribe("user:999");

    publish(&mut ws, "1", "user:999", "x", json!(null), Some(&csrf)).await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");

    assert!(
        timeout(Duration::from_millis(200), listener.recv())
            .await
            .is_err()
    );
}

// --- reserved prefix -------------------------------------------------------

#[tokio::test]
async fn the_change_notice_prefix_is_refused_even_under_allow_all() {
    // `AllowAll` is the most permissive policy there is: it must still not expose the
    // `rush:changed:` namespace, whose notices name the ids of rows this client may not read.
    let (addr, config, pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    for topic in [
        "rush:changed:posts",
        "rush:changed:posts:5",
        "rush:changed:posts:bulk",
    ] {
        join(&mut ws, "1", topic, Some(&csrf)).await;
        let resp = recv_json(&mut ws).await;
        assert_eq!(resp["type"], "error", "join on {topic}: {resp}");
        assert_eq!(resp["ref"], "1");
        assert_eq!(
            pubsub.subscriber_count(topic),
            0,
            "no forwarder was installed"
        );
    }

    // A forged notice cannot be published either: a real listener hears nothing.
    let mut listener = pubsub.subscribe("rush:changed:posts");
    publish(
        &mut ws,
        "2",
        "rush:changed:posts",
        "forged",
        json!({}),
        Some(&csrf),
    )
    .await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error", "{resp}");
    assert!(
        timeout(Duration::from_millis(200), listener.recv())
            .await
            .is_err(),
        "the forged notice must not be broadcast"
    );

    // The connection survives, and an unreserved topic still works under the same policy.
    join(&mut ws, "3", "room:lobby", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
}

// --- CSRF ---------------------------------------------------------------

#[tokio::test]
async fn a_session_authenticated_join_without_csrf_is_rejected() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = logged_in_session();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    join(&mut ws, "1", "room", None).await; // no csrf field at all
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert!(resp["reason"].as_str().unwrap().contains("CSRF"));
}

#[tokio::test]
async fn a_session_authenticated_join_with_a_wrong_csrf_is_rejected() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = logged_in_session();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let _ = session.csrf_token();

    join(&mut ws, "1", "room", Some("totally-wrong")).await;
    assert_eq!(recv_json(&mut ws).await["type"], "error");
}

#[tokio::test]
async fn a_publish_also_requires_its_own_csrf_not_just_the_prior_join() {
    // Publish never requires a prior Join, so a join-only CSRF check would be
    // bypassable — this proves Publish is independently gated.
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = logged_in_session();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    publish(&mut ws, "1", "room", "x", json!(null), None).await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert!(resp["reason"].as_str().unwrap().contains("CSRF"));
}

#[tokio::test]
async fn an_anonymous_sessions_join_needs_no_csrf() {
    // The flip side of the three tests above: CSRF only guards an
    // *authenticated* session — an anonymous cookie carries no privileged
    // identity worth forging, so `Session::empty()` (never logged in) must
    // join without a token, same as no session at all.
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    join(&mut ws, "1", "room", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
}

// --- bearer-token auth: no CSRF needed -----------------------------------

#[tokio::test]
async fn a_bearer_authenticated_connection_needs_no_csrf() {
    let verifier: SharedBearerVerifier = std::sync::Arc::new(FixedVerifier);
    let (addr, _config, _pubsub) = serve(AllowAll, Some(verifier)).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;

    join(&mut ws, "1", "room", None).await; // no csrf — must still succeed
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "joined", "ref": "1", "topic": "room"})
    );
}

#[tokio::test]
async fn bearer_scoped_policy_sees_the_tokens_own_actor() {
    let verifier: SharedBearerVerifier = std::sync::Arc::new(FixedVerifier);
    let (addr, _config, _pubsub) = serve(OwnTopicsOnly, Some(verifier)).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await; // resolves to user 7

    join(&mut ws, "1", "user:7", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    join(&mut ws, "2", "user:8", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "error");
}

#[tokio::test]
async fn an_invalid_bearer_token_is_anonymous_and_still_needs_no_csrf() {
    let verifier: SharedBearerVerifier = std::sync::Arc::new(FixedVerifier);
    let (addr, _config, _pubsub) = serve(AllowAll, Some(verifier)).await;
    let mut ws = connect_with_bearer(addr, "not-a-real-token").await;

    // Anonymous (the invalid token doesn't fall back to a session — there is
    // none here anyway) but still no CSRF requirement: no ambient cookie for
    // a cross-site page to have smuggled in the first place.
    join(&mut ws, "1", "public", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
}

#[tokio::test]
async fn a_fully_anonymous_connection_needs_no_csrf_either() {
    let (addr, _config, _pubsub) = serve(AllowAll, None).await;
    let mut ws = connect_anonymous(addr).await;
    join(&mut ws, "1", "public", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
}

#[tokio::test]
async fn an_authenticated_session_with_a_valid_csrf_token_joins_and_publishes() {
    // The positive counterpart to the CSRF-rejection tests above: proves a
    // *correct* token on an authenticated session actually succeeds, not
    // just that a missing/wrong one is rejected.
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = logged_in_session();
    // The CSRF token must be minted (and so baked into the signed cookie)
    // *before* connecting — the server only ever sees the session as it was
    // at cookie-signing time.
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    join(&mut ws, "1", "room", Some(&csrf)).await;
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "joined", "ref": "1", "topic": "room"})
    );

    publish(&mut ws, "2", "room", "x", json!(null), Some(&csrf)).await;
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "published", "ref": "2", "topic": "room"})
    );
    assert_eq!(recv_json(&mut ws).await["type"], "event");
}

#[tokio::test]
async fn joining_past_the_per_connection_cap_is_refused() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    // MAX_JOINS_PER_CONNECTION is 64 — fill it, then the 65th distinct topic
    // must be refused rather than silently accepted.
    for i in 0..64 {
        join(&mut ws, &i.to_string(), &format!("topic-{i}"), None).await;
        assert_eq!(recv_json(&mut ws).await["type"], "joined");
    }

    join(&mut ws, "64", "topic-64", None).await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert_eq!(resp["ref"], "64");
    assert!(
        resp["reason"]
            .as_str()
            .unwrap()
            .contains("too many joined topics")
    );

    // Rejoining an already-joined topic still just re-acks, unaffected by the cap.
    join(&mut ws, "65", "topic-0", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
}

#[tokio::test]
async fn joining_an_oversized_topic_is_refused() {
    // A joined topic is retained (pub/sub registry, join map, every queued
    // delivery) for as long as the connection holds it, so an unbounded
    // client-chosen topic would be an allocation multiplier: refuse it.
    let (addr, config, pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    // MAX_TOPIC_BYTES is 256 — one byte over must be refused, and must leave
    // no subscription behind.
    let too_long = format!("room:{}", "a".repeat(252));
    assert_eq!(too_long.len(), 257);
    join(&mut ws, "1", &too_long, None).await;
    let resp = recv_json(&mut ws).await;
    assert_eq!(resp["type"], "error");
    assert_eq!(resp["ref"], "1");
    assert!(resp["reason"].as_str().unwrap().contains("topic too long"));
    assert_eq!(pubsub.broadcast_local(&too_long, b"x".to_vec()), 0);

    // Exactly at the cap still joins — the limit is generous, not a trap.
    let at_cap = format!("room:{}", "a".repeat(251));
    assert_eq!(at_cap.len(), 256);
    join(&mut ws, "2", &at_cap, None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
}

#[tokio::test]
async fn publishing_oversized_or_reserved_topics_is_refused() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    for topic in [
        "a".repeat(257),
        "rush:credential_revoked:1".into(),
        "onrush:cache".into(),
    ] {
        publish(&mut ws, "1", &topic, "noise", json!({}), None).await;
        let response = recv_json(&mut ws).await;
        assert_eq!(response["type"], "error");
        assert!(response["reason"].as_str().unwrap().len() < 100);
    }
    publish(&mut ws, "2", "room:1", "noise", json!({}), None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "published");
}

#[tokio::test]
async fn an_undecodable_message_on_a_subscribed_topic_is_skipped_not_fatal() {
    // A topic can carry bytes from *any* publisher, not just this crate's own
    // `encode` — a foreign or corrupted payload must be silently skipped, not
    // kill the connection, and delivery must keep working afterward.
    let (addr, config, pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "room", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    pubsub.broadcast("room", b"not a channels frame at all".to_vec());
    // No `event` frame should arrive for the undecodable payload; prove the
    // connection is still alive and processing by publishing something valid
    // right after and confirming *that* arrives cleanly.
    pubsub.broadcast("room", onrush_channels::encode("ok", &json!({"n": 1})));
    assert_eq!(
        recv_json(&mut ws).await,
        json!({"type": "event", "topic": "room", "event": "ok", "payload": {"n": 1}})
    );
}

// --- protocol/transport hygiene ------------------------------------------

#[tokio::test]
async fn a_malformed_frame_closes_the_connection_as_a_protocol_error() {
    let (addr, config, _pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    ws.send(Message::Text("not json at all".into()))
        .await
        .unwrap();
    assert_eq!(recv_close_code(&mut ws).await, 1002);
}

#[tokio::test]
async fn cross_origin_upgrade_is_rejected_before_ever_touching_the_socket() {
    let (addr, _config, _pubsub) = serve(AllowAll, None).await;
    let mut request = format!("ws://{addr}/channels/websocket")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Origin", "https://evil.example.com".parse().unwrap());
    let err = tokio_tungstenite::connect_async(request)
        .await
        .expect_err("a cross-origin upgrade must fail the handshake, not succeed");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected an HTTP-level rejection, got {other:?}"),
    }
}

// --- disconnect cleanup ---------------------------------------------------

#[tokio::test]
async fn closing_the_connection_frees_every_subscription() {
    let (addr, config, pubsub) = serve(AllowAll, None).await;
    let session = Session::empty();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    let csrf = session.csrf_token();

    join(&mut ws, "1", "a", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");
    join(&mut ws, "2", "b", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    ws.close(None).await.ok();
    drop(ws);
    // Aborting the forwarder tasks is async — poll briefly rather than a
    // fixed sleep that could flake under load.
    for _ in 0..50 {
        if pubsub.broadcast_local("a", b"x".to_vec()) == 0
            && pubsub.broadcast_local("b", b"x".to_vec()) == 0
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("subscriptions were not freed after the connection closed");
}

// --- session revocation: identity is not frozen at the upgrade ------------
//
// `actor_from_request` runs once, at the upgrade, and the resolved `Actor` was then
// authoritative for the connection's whole life — so a connection opened *before* a
// revocation stayed authorized as that user indefinitely, subscribed to their topics.
// (`onrush-live` had the identical shape; both are #190.)

/// A verifier whose verdict can move while a connection is open — an `auth_version` bump
/// landing mid-connection, from this process or any other.
#[derive(Clone, Default)]
struct Revocations(std::sync::Arc<std::sync::Mutex<std::collections::HashSet<AnyId>>>);

#[onrush_web::async_trait]
impl onrush_web::authz::SessionAuthVerifier for Revocations {
    async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
        !self.0.lock().unwrap().contains(&user_id)
    }
}

/// A channels server with a movable verifier and a re-check cadence short enough to observe.
async fn serve_revocable(recheck: Duration) -> (SocketAddr, Config, Revocations, AppState, PubSub) {
    let config = Config::for_test();
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let pubsub = PubSub::new();
    let revocations = Revocations::default();
    let state = AppState::new(&config, repo, pubsub.clone())
        .manage(std::sync::Arc::new(revocations.clone())
            as onrush_web::authz::SharedSessionAuthVerifier)
        .manage(onrush_web::authz::ConnectionRecheckInterval(recheck));
    let app = routes("/channels/websocket")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, revocations, state, pubsub)
}

/// Read until the socket closes; the close code, or `None` if it ended without one.
async fn close_code_within(ws: &mut WsStream, limit: Duration) -> Option<u16> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = timeout(remaining, ws.next())
            .await
            .expect("the connection should have been closed by now, but it is still open");
        match next {
            Some(Ok(Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

#[tokio::test]
async fn a_connection_open_before_a_revocation_is_torn_down() {
    let (addr, config, revocations, _state, _pubsub) =
        serve_revocable(Duration::from_millis(50)).await;
    let session = logged_in_session();
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;

    // Joins fine: at this point the session verifies.
    join(&mut ws, "r1", "room:1", Some(&csrf)).await;
    let reply = recv_json(&mut ws).await;
    assert_eq!(
        reply["type"], "joined",
        "expected a successful join: {reply}"
    );

    // Revoked with nothing told to this connection — only the periodic re-check can catch it.
    revocations.0.lock().unwrap().insert(1.into());

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401),
        "a channels connection must not outlive the session that authenticated it"
    );
}

#[tokio::test]
async fn a_revocation_notice_closes_a_channels_connection_immediately() {
    // Cadence far beyond the test's patience: only the notice can produce a pass here.
    let (addr, config, revocations, state, _pubsub) =
        serve_revocable(Duration::from_secs(3600)).await;
    let session = logged_in_session();
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    join(&mut ws, "r1", "room:1", Some(&csrf)).await;
    recv_json(&mut ws).await;

    revocations.0.lock().unwrap().insert(1.into());
    onrush_web::authz::notify_credential_revoked(&state, 1);

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

#[tokio::test]
async fn an_anonymous_channels_connection_is_left_alone() {
    let (addr, config, revocations, state, _pubsub) =
        serve_revocable(Duration::from_millis(50)).await;
    let session = Session::empty();
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    join(&mut ws, "r1", "room:1", Some(&csrf)).await;
    recv_json(&mut ws).await;

    revocations.0.lock().unwrap().insert(1.into());
    onrush_web::authz::notify_credential_revoked(&state, 1);
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Still usable: publish, and receive our own broadcast back on the joined topic.
    publish(
        &mut ws,
        "p1",
        "room:1",
        "ping",
        json!({"n": 1}),
        Some(&csrf),
    )
    .await;
    // The `published` ack comes back first, the broadcast itself after it; either is the
    // server still talking to this connection, which is the whole assertion.
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["type"], "published",
        "an anonymous connection was disturbed by someone else's revocation: {frame}"
    );
}

/// The channels twin of `onrush-live`'s flooding test: a `biased` select polls in source order,
/// so the revocation arms sit above the inbound-frame arm. Without that, a revoked peer keeps
/// its socket — and its topic subscriptions — simply by never stopping.
///
/// This one asserts that the connection *ends promptly*, rather than that it ends with a clean
/// 4401: a client still writing when the server closes usually gets the TCP reset before the
/// close frame, so demanding the code here would be asserting a race. The code itself is pinned
/// by `a_connection_open_before_a_revocation_is_torn_down` above, which doesn't flood; what is
/// under test here is only whether the teardown happens at all while the peer keeps the inbound
/// arm permanently ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flooding_channels_client_cannot_outrun_its_revocation() {
    let (addr, config, revocations, _state, _pubsub) =
        serve_revocable(Duration::from_millis(50)).await;
    let session = logged_in_session();
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    join(&mut ws, "r1", "room:1", Some(&csrf)).await;
    recv_json(&mut ws).await;

    revocations.0.lock().unwrap().insert(1.into());
    let started = tokio::time::Instant::now();

    let (mut sink, mut stream) = futures_util::StreamExt::split(ws);
    // `leave` for a topic this connection never joined: a valid frame the server answers
    // cheaply, so the flood exercises the select loop rather than the broadcast fan-out (a
    // `publish` storm would echo two frames back per send and drown the reader instead).
    let flood = tokio::spawn(async move {
        loop {
            let frame = json!({"type": "leave", "ref": "x", "topic": "room:absent"});
            if SinkExt::send(&mut sink, Message::Text(frame.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let ended = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match timeout(remaining, stream.next()).await {
            Err(_) => break false,                         // still up after 10s
            Ok(Some(Ok(Message::Close(_)))) => break true, // clean close
            Ok(Some(Ok(_))) => continue,                   // acks, as fast as they come
            Ok(Some(Err(_))) | Ok(None) => break true,     // reset: server hung up
        }
    };
    flood.abort();

    assert!(
        ended,
        "a flooding channels client was never disconnected after its session was revoked"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the disconnect took {:?} — far beyond the re-check cadence, which means the \
         flood was delaying it rather than the check running on schedule",
        started.elapsed()
    );
}

// --- bearer credentials are re-checked too --------------------------------
//
// The session half of this landed first and explicitly left bearer alone: a token-authenticated
// connection kept the identity it upgraded with, so revoking an API token evicted it from every
// HTTP route while leaving its socket — and its topic subscriptions — running.

/// A `BearerVerifier` whose answers can move while a connection is open: tokens can be revoked,
/// and a token can be pointed at a different user (which should never happen with a
/// digest-keyed store, and is treated as fatal rather than as a silent identity swap).
#[derive(Clone)]
struct MovableTokens(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, AnyId>>>);

impl MovableTokens {
    fn with(token: &str, user_id: impl Into<AnyId>) -> Self {
        let mut map = std::collections::HashMap::new();
        map.insert(token.to_string(), user_id.into());
        MovableTokens(std::sync::Arc::new(std::sync::Mutex::new(map)))
    }
    fn revoke(&self, token: &str) {
        self.0.lock().unwrap().remove(token);
    }
    fn reassign(&self, token: &str, user_id: impl Into<AnyId>) {
        self.0
            .lock()
            .unwrap()
            .insert(token.to_string(), user_id.into());
    }
}

#[async_trait::async_trait]
impl onrush_web::authz::BearerVerifier for MovableTokens {
    async fn verify(&self, _repo: &Repo, token: &str) -> Option<AnyId> {
        self.0.lock().unwrap().get(token).copied()
    }
}

/// A channels server whose *token* verdicts can move, with an observable re-check cadence.
async fn serve_bearer(recheck: Duration) -> (SocketAddr, Config, MovableTokens, AppState) {
    serve_bearer_as(recheck, 7).await
}

/// [`serve_bearer`], with `valid-token` authenticating as `user` (an integer or a uuid).
async fn serve_bearer_as(
    recheck: Duration,
    user: impl Into<AnyId>,
) -> (SocketAddr, Config, MovableTokens, AppState) {
    let config = Config::for_test();
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let tokens = MovableTokens::with("valid-token", user);
    let state = AppState::new(&config, repo, PubSub::new())
        .manage(std::sync::Arc::new(tokens.clone()) as SharedBearerVerifier)
        .manage(onrush_web::authz::ConnectionRecheckInterval(recheck));
    let app = routes("/channels/websocket")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, config, tokens, state)
}

#[tokio::test]
async fn a_revoked_bearer_token_tears_down_the_connection_it_authenticated() {
    let (addr, _config, tokens, _state) = serve_bearer(Duration::from_millis(50)).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    let reply = recv_json(&mut ws).await;
    assert_eq!(
        reply["type"], "joined",
        "expected a successful join: {reply}"
    );

    tokens.revoke("valid-token");

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401),
        "a connection must not outlive the token that authenticated it"
    );
}

/// The control: a token that is *still valid* must keep its connection, so the tests above are
/// pinning a check rather than an unconditional disconnect. It catches a `bearer_revoked` whose
/// verdict is inverted, or a re-check that treats "verifier said yes" as a reason to close.
///
/// It does **not** catch routing a bearer connection through `session_revoked` — verified by
/// making that mistake on purpose, where this test still passed. `session_revoked` returns
/// false for a session that names no user, and an API client sends no cookie, so the bug hides
/// here and shows up in the revocation tests above instead.
#[tokio::test]
async fn a_still_valid_bearer_connection_is_left_running() {
    let (addr, _config, _tokens, _state) = serve_bearer(Duration::from_millis(50)).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    recv_json(&mut ws).await;

    // Several re-check ticks pass with the token untouched.
    tokio::time::sleep(Duration::from_millis(500)).await;

    publish(&mut ws, "p1", "room:1", "ping", json!({"n": 1}), None).await;
    let frame = recv_json(&mut ws).await;
    assert_eq!(
        frame["type"], "published",
        "a valid bearer connection was disconnected by its own re-check: {frame}"
    );
}

/// A token that starts resolving to a *different* user is not an identity swap to be served
/// quietly — the connection joined topics, and passed policy checks, as the user it upgraded as.
#[tokio::test]
async fn a_bearer_token_that_changes_owner_ends_the_connection() {
    let (addr, _config, tokens, _state) = serve_bearer(Duration::from_millis(50)).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    recv_json(&mut ws).await;

    tokens.reassign("valid-token", 99);

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401),
        "a token resolving to a different user must not keep serving the old one"
    );
}

/// The notice path reaches bearer connections too: it is keyed on the *user id* the connection
/// was established as, which a bearer connection has just as much as a cookie one.
#[tokio::test]
async fn a_credential_notice_reaches_a_bearer_connection_immediately() {
    // Cadence far beyond the test's patience: only the notice can produce a pass.
    let (addr, _config, tokens, state) = serve_bearer(Duration::from_secs(3600)).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    recv_json(&mut ws).await;

    tokens.revoke("valid-token");
    onrush_web::authz::notify_credential_revoked(&state, 7);

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

// --- K7: uuid users -------------------------------------------------------------------------
//
// A uuid session must resolve the same way in every reader: the actor, the revocation watch
// (cookie and bearer) and the `user:{id}` policy idiom all see the same canonical text.

const UUID_A: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
const UUID_B: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f61";

fn uuid_a() -> onrush_core::uuid::Uuid {
    UUID_A.parse().unwrap()
}

fn uuid_session(text: &str) -> Session {
    let session = Session::empty();
    session.put(onrush_web::session::USER_ID_KEY, text);
    session
}

#[tokio::test]
async fn a_uuid_users_channels_connection_closes_on_notify_credential_revoked() {
    // Cadence far beyond the test's patience: only the notice can produce a pass here.
    let (addr, config, revocations, state, _pubsub) =
        serve_revocable(Duration::from_secs(3600)).await;
    let session = uuid_session(UUID_A);
    let csrf = session.csrf_token();
    let mut ws = connect_with_cookie(addr, &session, &config).await;
    join(&mut ws, "r1", "room:1", Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    revocations.0.lock().unwrap().insert(uuid_a().into());
    onrush_web::authz::notify_credential_revoked(&state, uuid_a());

    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

#[tokio::test]
async fn a_user_uuid_channel_admits_its_owner_and_refuses_another_user() {
    let (addr, config, _pubsub) = serve(OwnTopicsOnly, None).await;
    let topic = format!("user:{UUID_A}");

    let owner = uuid_session(UUID_A);
    let csrf = owner.csrf_token();
    let mut ws = connect_with_cookie(addr, &owner, &config).await;
    join(&mut ws, "r1", &topic, Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    let other = uuid_session(UUID_B);
    let csrf = other.csrf_token();
    let mut ws = connect_with_cookie(addr, &other, &config).await;
    join(&mut ws, "r1", &topic, Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "error");

    // An integer user does not own a uuid topic either.
    let int = logged_in_session();
    let csrf = int.csrf_token();
    let mut ws = connect_with_cookie(addr, &int, &config).await;
    join(&mut ws, "r1", &topic, Some(&csrf)).await;
    assert_eq!(recv_json(&mut ws).await["type"], "error");
}

#[tokio::test]
async fn a_non_canonical_uuid_cookie_is_anonymous_on_a_user_channel() {
    let (addr, config, _pubsub) = serve(OwnTopicsOnly, None).await;
    let topic = format!("user:{UUID_A}");
    for bad in [
        UUID_A.to_uppercase(),
        UUID_A.replace('-', ""),
        format!("{{{UUID_A}}}"),
    ] {
        let session = uuid_session(&bad);
        let csrf = session.csrf_token();
        let mut ws = connect_with_cookie(addr, &session, &config).await;
        join(&mut ws, "r1", &topic, Some(&csrf)).await;
        assert_eq!(recv_json(&mut ws).await["type"], "error", "{bad}");
    }
}

#[tokio::test]
async fn a_channel_established_with_a_uuid_bearer_token_rechecks_its_user() {
    let (addr, _config, tokens, _state) =
        serve_bearer_as(Duration::from_millis(50), uuid_a()).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    // Still the same uuid user: several ticks pass and the connection is left running.
    tokio::time::sleep(Duration::from_millis(400)).await;
    publish(&mut ws, "p1", "room:1", "ping", json!({"n": 1}), None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "published");

    // The same token now names another uuid user: an identity swap ends the connection.
    tokens.reassign(
        "valid-token",
        UUID_B.parse::<onrush_core::uuid::Uuid>().unwrap(),
    );
    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

#[tokio::test]
async fn a_bearer_token_whose_user_changes_kind_ends_the_connection() {
    let (addr, _config, tokens, _state) =
        serve_bearer_as(Duration::from_millis(50), uuid_a()).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    recv_json(&mut ws).await;

    tokens.reassign("valid-token", 1);
    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

#[tokio::test]
async fn a_uuid_bearer_connection_is_closed_by_its_revocation_notice() {
    let (addr, _config, tokens, state) = serve_bearer_as(Duration::from_secs(3600), uuid_a()).await;
    let mut ws = connect_with_bearer(addr, "valid-token").await;
    join(&mut ws, "r1", "room:1", None).await;
    recv_json(&mut ws).await;

    tokens.revoke("valid-token");
    onrush_web::authz::notify_credential_revoked(&state, uuid_a());
    assert_eq!(
        close_code_within(&mut ws, Duration::from_secs(5)).await,
        Some(4401)
    );
}

/// A server that begins shutting down tells every open socket to go away (1001) so the
/// client reconnects to the next process, instead of the drain waiting out its grace
/// period on a connection that never ends on its own.
#[tokio::test]
async fn shutdown_closes_open_sockets_with_going_away() {
    let config = Config::for_test();
    let repo = Repo::builder()
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let state = AppState::new(&config, repo, PubSub::new());
    let app = routes("/channels/websocket").with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut ws = connect_anonymous(addr).await;
    state.request_shutdown();
    assert_eq!(recv_close_code(&mut ws).await, 1001);
}

// --- roles (ADR 0009) -----------------------------------------------------

/// Whether user 7 is a manager. The claims source of the test repo reads it.
static SEVEN_IS_MANAGER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Only a manager joins `managers`.
struct ManagersOnly;
impl ChannelPolicy for ManagersOnly {
    fn authorize(&self, actor: &Actor, topic: &str, _action: ChannelAction) -> bool {
        !topic.starts_with("managers") || actor.has_role("manager")
    }
}

/// A demotion reaches an open connection: the connection reads the roles again before a frame,
/// at most every five seconds. It does not keep the roles of the upgrade for its whole life.
#[tokio::test]
async fn a_demotion_reaches_an_open_connection() {
    use std::sync::atomic::Ordering;
    let config = Config::for_test();
    let repo = Repo::builder()
        .claims_with(|_repo, id| async move {
            let manager = id == AnyId::from(7) && SEVEN_IS_MANAGER.load(Ordering::SeqCst);
            Ok(onrush_core::Claims::roles(manager.then_some("manager")))
        })
        .connect("sqlite::memory:")
        .await
        .expect("in-memory repo");
    let verifier: SharedBearerVerifier = std::sync::Arc::new(FixedVerifier);
    let state = AppState::new(&config, repo, PubSub::new()).manage(verifier);
    let app = routes("/channels/websocket")
        .layer(Extension(shared(ManagersOnly)))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    SEVEN_IS_MANAGER.store(true, Ordering::SeqCst);
    let mut ws = connect_with_bearer(addr, "valid-token").await; // user 7, a manager
    join(&mut ws, "1", "managers", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "joined");

    SEVEN_IS_MANAGER.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    join(&mut ws, "2", "managers:night", None).await;
    assert_eq!(recv_json(&mut ws).await["type"], "error");
}
