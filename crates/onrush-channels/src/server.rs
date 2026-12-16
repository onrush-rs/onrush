//! The WebSocket endpoint and the per-connection event loop.
//!
//! [`routes`] mounts a single `GET` upgrade endpoint. Unlike `onrush-live`
//! (which multiplexes many mounted views' HTML-diff traffic over one
//! socket), a channels connection is a flat set of topic subscriptions:
//! [`Incoming::Join`]/[`Incoming::Leave`] add/remove a topic,
//! [`Incoming::Publish`] broadcasts to one, and every message any
//! subscribed topic receives (from this connection, another connection, or
//! plain server-side app code calling [`onrush_pubsub::PubSub::broadcast`]
//! directly) comes back as an [`Outgoing::Event`].
//!
//! ## Authenticating the upgrade
//!
//! The upgrade resolves the connection's [`Actor`] via
//! [`onrush_web::authz::actor_from_request`] — a bearer token first, a
//! session cookie otherwise — the same resolution `onrush-json`'s generated
//! CRUD already uses, so a non-browser/mobile client authenticates with
//! `Authorization: Bearer <token>` (a browser's native `WebSocket` API can't
//! set that header, but a WS client library outside a browser sandbox can).
//!
//! A **session-cookie-authenticated** connection additionally requires a
//! CSRF token on every [`Incoming::Join`]/[`Incoming::Publish`] frame,
//! verified against the session — the same defense `onrush-live` applies to
//! its own join frames, adapted here to also cover `Publish` (which isn't
//! itself a join, so a join-only check wouldn't protect it). A
//! **bearer-token-authenticated** connection skips this: a script setting
//! its own `Authorization` header isn't a cross-site browser attack the
//! CSRF token defends against. An [`Origin`](http::header::ORIGIN) check at
//! upgrade time (mirroring `onrush-live`'s) is defense in depth on top,
//! not a replacement for the CSRF check.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use onrush_core::{Actor, AnyId, Claims};
use onrush_pubsub::{PubSub, RecvError, Subscription};
use onrush_web::authz::{
    BearerToken, ConnectionRecheckInterval, actor_from_request, bearer_revoked, bearer_token,
    credential_revoked_topic, session_revoked,
};
use onrush_web::middleware::session_from_state;
use onrush_web::{AppState, Session};

use crate::policy::{ChannelAction, SharedChannelPolicy, enforce};
use crate::protocol::{self, Incoming, Outgoing};

/// Cap on a single inbound WebSocket message (256 KiB) — channels frames are
/// small JSON control/event messages; without a cap a client could send a
/// huge frame that's buffered and handed to `serde_json` whole, a cheap
/// memory-DoS. Mirrors `onrush-live`'s own cap exactly.
const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;

/// Cap on topics concurrently joined per connection. Each joined topic owns
/// a forwarder task and a broadcast receiver; an unbounded join count would
/// let one socket amass unbounded tasks. Mirrors `onrush-live`'s
/// `MAX_SUBSCRIPTIONS` cap exactly (same reasoning, same number).
const MAX_JOINS_PER_CONNECTION: usize = 64;

/// Cap on a single topic's length, in bytes. The topic arrives straight off
/// the wire and is then *retained* — in the process-global [`PubSub`]
/// registry, in this connection's join map, and on every queued delivery —
/// for as long as the join lives, so an unbounded topic is a client-chosen
/// allocation multiplier on top of every other per-connection bound. 256
/// bytes is far more than any `"room:<id>"`/`"user:<uuid>"`-style naming
/// scheme needs while keeping a connection's worst case negligible.
const MAX_TOPIC_BYTES: usize = 256;

/// How many pub/sub deliveries a connection buffers before shedding. A
/// per-connection queue (not per-topic — one flat set of joins shares it),
/// generous enough that an ordinary burst doesn't drop messages, bounded so
/// a client that never drains its socket can't grow memory without limit.
const INFO_CHANNEL_CAPACITY: usize = 256;

/// A pub/sub delivery on its way to the connection loop: the topic it arrived
/// on, plus the payload bytes. The topic is an `Arc<str>` — exactly as
/// `onrush-live`'s own `Info` is — so queueing a delivery clones a pointer
/// rather than the topic string, and a full queue holds one topic allocation
/// per *join*, not one per buffered message.
type Info = (Arc<str>, Vec<u8>);

/// Add the channels WebSocket endpoint to a router at `path` (e.g.
/// `"/channels/websocket"`). Install a [`ChannelPolicy`](crate::policy::ChannelPolicy)
/// with `.layer(Extension(shared(MyPolicy)))` — the same shape
/// `onrush-json`'s [`Policy`](onrush_web::authz::Policy) installs with.
/// **No policy installed denies every subscribe and publish** — see
/// [`crate::policy`] for why this differs from `onrush-live`'s allow-by-default.
///
/// ```
/// use onrush_channels::routes;
/// use onrush_channels::policy::{shared, AllowAll};
/// use axum::Extension;
/// # use onrush_web::AppState;
/// # fn demo() -> axum::Router<AppState> {
/// axum::Router::new()
///     .merge(routes("/channels/websocket"))
///     .layer(Extension(shared(AllowAll)))
/// # }
/// ```
pub fn routes(path: &str) -> Router<AppState> {
    Router::new().route(path, get(upgrade))
}

async fn upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    policy: Option<Extension<SharedChannelPolicy>>,
    headers: HeaderMap,
) -> Response {
    // CSWSH defense in depth: see the module docs' "Authenticating the
    // upgrade" section. A missing Origin is a non-browser client (no
    // ambient cookie to hijack) — allowed; the per-frame CSRF check below
    // still gates a session-authenticated connection's joins/publishes.
    if !onrush_web::origin::websocket_origin_allowed(&headers, &state, "channels") {
        return (
            StatusCode::FORBIDDEN,
            "cross-origin WebSocket upgrade rejected",
        )
            .into_response();
    }

    let session = session_from_state(&headers, &state);
    let actor = actor_from_request(&headers, &session, &state).await;
    // CSRF only matters for a connection a browser's ambient cookie could
    // have authenticated behind the user's back — a bearer token is never
    // ambient (a cross-site page can't make the browser attach one), so a
    // bearer-authenticated connection (even one that resolved to Anonymous
    // because the token didn't verify) doesn't need the check.
    let require_csrf = bearer_token(&headers).is_none() && actor.is_authenticated();
    // Held only when a token is what actually authenticated this connection — a token that
    // failed to verify resolved anonymous, and there is no identity to keep re-checking. See
    // `BearerToken` for what holding it costs and what is done about it.
    let bearer = match (&actor, bearer_token(&headers)) {
        (a, Some(token)) if a.is_authenticated() => Some(BearerToken::new(token)),
        _ => None,
    };
    let auth = ConnectionAuth {
        actor,
        require_csrf,
        bearer,
    };
    let policy = policy.map(|Extension(p)| p);

    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| run_connection(socket, session, auth, state, policy))
}

/// Whether the credential this connection was established with has stopped being valid —
/// whichever kind it is.
///
/// A bearer-authenticated connection asks the [`BearerVerifier`](onrush_web::authz::BearerVerifier)
/// about its token; every other authenticated connection asks the
/// [`SessionAuthVerifier`](onrush_web::authz::SessionAuthVerifier) about its cookie. They are
/// deliberately not both consulted: a connection has exactly one credential, and checking the
/// session of a token-authenticated connection would ask about a cookie that never authenticated
/// anything (frequently absent, and anonymous when it is — which would read as "revoked" and
/// disconnect every API client on the first tick).
async fn credential_revoked(
    session: &Session,
    bearer: &Option<BearerToken>,
    state: &AppState,
    established_as: Option<AnyId>,
) -> bool {
    match (bearer, established_as) {
        (Some(token), Some(user_id)) => bearer_revoked(token, state, user_id).await,
        _ => session_revoked(session, state).await,
    }
}

/// Send Close 1001 ("going away") because the server is shutting down. Bounded: a
/// peer that stopped reading must not hold the drain for the whole grace period.
async fn close_going_away(ws: &mut WebSocket) {
    let close = ws.send(Message::Close(Some(CloseFrame {
        code: protocol::CLOSE_GOING_AWAY,
        reason: "server shutting down".into(),
    })));
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), close).await;
}

/// Close a connection whose session stopped verifying. Best-effort, like every other close on
/// this path: the peer may already be gone, and dropping the connection is what actually ends
/// its access to the topics it had joined.
async fn close_revoked(ws: &mut WebSocket, user: Option<AnyId>) {
    // Log rule: an i64 user keeps its numeric `user_id` field (and nothing else, so an i64 app's
    // log lines are unchanged); a uuid user logs `user_uuid` instead.
    match user {
        Some(AnyId::Uuid(uuid)) => tracing::info!(
            user_uuid = %uuid,
            "channels connection closed: its session is no longer valid"
        ),
        other => tracing::info!(
            user_id = ?other.and_then(AnyId::as_i64),
            "channels connection closed: its session is no longer valid"
        ),
    }
    let _ = ws
        .send(Message::Close(Some(CloseFrame {
            code: crate::protocol::CLOSE_SESSION_REVOKED,
            reason: "session revoked".into(),
        })))
        .await;
}

/// One forwarder task per joined topic, keyed by topic. Aborts every task
/// on drop — the whole-connection cleanup that closes every subscription
/// when the socket goes away, whichever of the loop's exit paths triggers
/// it (mirrors `onrush-live`'s `Socket`'s own `Drop`).
#[derive(Default)]
struct Joins(HashMap<String, JoinHandle<()>>);

impl Joins {
    fn contains(&self, topic: &str) -> bool {
        self.0.contains_key(topic)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn insert(&mut self, topic: String, handle: JoinHandle<()>) {
        self.0.insert(topic, handle);
    }

    /// Remove and abort `topic`'s forwarder. Returns whether it was joined.
    fn remove(&mut self, topic: &str) -> bool {
        match self.0.remove(topic) {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }
}

impl Drop for Joins {
    fn drop(&mut self) {
        for handle in self.0.values() {
            handle.abort();
        }
    }
}

/// Everything a frame handler needs about the connection itself — grouped so
/// `handle_frame`/`handle_join`/`handle_publish` take one borrow instead of
/// a fistful of positional parameters. Immutable for the connection's whole
/// lifetime (unlike [`Joins`], which each join/leave mutates).
struct Ctx<'a> {
    pubsub: &'a PubSub,
    policy: &'a Option<SharedChannelPolicy>,
    actor: &'a Actor,
    session: &'a Session,
    require_csrf: bool,
    info_tx: &'a mpsc::Sender<Info>,
}

/// How long a connection keeps the roles that it read. A role change reaches the next join or
/// publish of an open connection within this time.
const CLAIMS_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// What the upgrade resolved about *who* is on a connection — passed to [`run_connection`] as
/// one value because the three parts are inseparable: which actor, whether that actor's
/// authentication was ambient (so CSRF applies), and, for a token-authenticated connection, the
/// token itself so the connection can keep re-verifying it.
#[derive(Debug)]
pub struct ConnectionAuth {
    /// Who the connection is, as resolved once by `actor_from_request` at the upgrade. The
    /// connection reads the roles of a user again before a frame, at most every five seconds.
    pub actor: Actor,
    /// Whether join/publish frames must carry the session's CSRF token — true only for a
    /// connection a browser's ambient cookie authenticated.
    pub require_csrf: bool,
    /// The bearer token that authenticated this connection, when one did. `None` for a
    /// session-authenticated or anonymous connection, and also for a token that failed to
    /// verify (which authenticated nothing).
    pub bearer: Option<BearerToken>,
}

/// Drive one channels connection until the socket closes. Every joined
/// topic's forwarder is aborted when this returns, on any exit path
/// (`Joins`'s `Drop`) — a closed connection leaks nothing.
///
/// **A session-authenticated connection keeps re-checking its identity**, on the
/// same cadence and through the same hook as `onrush-live` (see
/// [`ConnectionRecheckInterval`](onrush_web::authz::ConnectionRecheckInterval)): `actor`
/// is resolved once at the upgrade and would otherwise stay authoritative for the
/// connection's whole life, so a revocation issued a minute later would never
/// reach a socket that is still subscribed to the user's topics. A rejection closes
/// the socket with
/// [`CLOSE_SESSION_REVOKED`](crate::protocol::CLOSE_SESSION_REVOKED).
///
/// **Bearer-authenticated connections are re-checked too**, against the
/// `BearerVerifier` rather than the session one — see `ConnectionAuth::bearer`
/// and [`BearerToken`] for the trade that makes possible (the token is held for
/// the connection's lifetime, because a verifier takes the token itself).
///
/// Made `pub` (and parameterized on `state`/`policy` rather than pulled
/// from a registry) so it's directly exercisable in tests, the same reason
/// `onrush-live::server::run_connection` is public.
pub async fn run_connection(
    mut ws: WebSocket,
    session: Session,
    auth: ConnectionAuth,
    state: AppState,
    policy: Option<SharedChannelPolicy>,
) {
    let ConnectionAuth {
        mut actor,
        require_csrf,
        bearer,
    } = auth;
    // The roles of the actor were read at the upgrade. A long-lived connection reads them again
    // before a frame when they are older than `CLAIMS_TTL`, so a demotion reaches a join or a
    // publish within that time (ADR 0009).
    let mut claims_read_at = std::time::Instant::now();
    let pubsub = state.pubsub().clone();
    let shutdown = state.shutdown();
    // Every *authenticated* connection is watched, whichever credential got it here: the
    // question "is this still valid" is the same one, and only the way to ask it differs
    // (`session_revoked` vs `bearer_revoked`). An anonymous connection has nothing to lose and
    // pays for neither the subscription nor the periodic call.
    //
    // The watched id comes from the resolved actor rather than from the session, because a
    // bearer connection's identity was never in the session to begin with.
    let watched_user = actor.user_any_id();
    let mut revoke_rx = watched_user.map(|id| pubsub.subscribe(credential_revoked_topic(id)));
    let mut recheck = tokio::time::interval(ConnectionRecheckInterval::effective(&state));
    // No catch-up burst of verifier calls after a stall — one re-check is worth as much as five.
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await; // the upgrade just checked; skip the immediate first tick

    let mut joins = Joins::default();
    let (info_tx, mut info_rx) = mpsc::channel::<Info>(INFO_CHANNEL_CAPACITY);

    loop {
        tokio::select! {
            biased;

            // The server is draining: say so (Close 1001) instead of leaving the socket for
            // the grace period to sever. First, so a chatty peer cannot starve it.
            () = shutdown.requested() => {
                close_going_away(&mut ws).await;
                return;
            }

            // **Above the inbound arm on purpose** — see `onrush-live`'s copy of this note and
            // the test that pins it: `biased` polls in source order, so a peer that keeps
            // frames coming would otherwise starve its own eviction check indefinitely.
            //
            // Identity, re-asked on a cadence and immediately on a `rush:credential_revoked`
            // notice; both funnel into the same verifier call, so the notice can only ever
            // *prompt* a decision, never make one.
            _ = recheck.tick(), if watched_user.is_some() => {
                if credential_revoked(&session, &bearer, &state, watched_user).await {
                    close_revoked(&mut ws, watched_user).await;
                    return;
                }
            }

            notice = async { match revoke_rx.as_mut() {
                Some(rx) => rx.recv().await.map(|_| ()),
                None => std::future::pending().await,
            } }, if revoke_rx.is_some() => {
                if matches!(notice, Err(onrush_pubsub::RecvError::Closed)) {
                    // A closed subscription returns forever; disarm rather than spin a
                    // database query per iteration. The periodic check still holds.
                    revoke_rx = None;
                } else if credential_revoked(&session, &bearer, &state, watched_user).await {
                    close_revoked(&mut ws, watched_user).await;
                    return;
                }
            }

            ws_msg = ws.recv() => {
                match ws_msg {
                    Some(Ok(Message::Text(text))) => {
                        let frame = match serde_json::from_str::<Incoming>(&text) {
                            Ok(frame) => frame,
                            Err(e) => {
                                // The only legitimate client is one speaking this exact
                                // protocol, so an unparseable frame means a confused or
                                // malicious peer — close the whole socket (mirrors
                                // onrush-live's v2 stance: a protocol violation, not a
                                // per-request failure).
                                //
                                // `?` (Debug), never `%` (Display): `Incoming` is
                                // internally tagged, so serde quotes the peer's own bytes
                                // in the message, and Display would write their CR/LF
                                // straight into the log as a forged second record
                                // (CWE-117). Same reason onrush-live uses `?` here, pinned
                                // by `frame_parse_error_debug_escapes_peer_supplied_control_characters`.
                                tracing::warn!(error = ?e, "malformed channels frame; closing connection");
                                let _ = ws
                                    .send(Message::Close(Some(CloseFrame {
                                        code: protocol::CLOSE_PROTOCOL_ERROR,
                                        reason: "unparseable channels frame".into(),
                                    })))
                                    .await;
                                return;
                            }
                        };
                        if actor.user_any_id().is_some()
                            && state.repo().has_claims_source()
                            && claims_read_at.elapsed() >= CLAIMS_TTL
                        {
                            actor = state
                                .repo()
                                .resolve_actor_or_closed(actor.with_claims(Claims::unresolved()))
                                .await;
                            claims_read_at = std::time::Instant::now();
                        }
                        let ctx = Ctx {
                            pubsub: &pubsub,
                            policy: &policy,
                            actor: &actor,
                            session: &session,
                            require_csrf,
                            info_tx: &info_tx,
                        };
                        if handle_frame(&mut ws, &mut joins, &ctx, frame).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Ok(_)) => { /* ws-level ping/pong/binary ignored, same as onrush-live */ }
                    Some(Err(e)) => {
                        tracing::debug!(error = ?e, "channels socket error");
                        return;
                    }
                }
            }

            Some((topic, bytes)) = info_rx.recv() => {
                let Some(msg) = protocol::decode(&bytes) else {
                    // A foreign publisher's payload on a topic we're also subscribed
                    // to (or corrupted bytes) — skip it, don't kill the connection
                    // over data another system put on the wire.
                    tracing::debug!(topic = ?topic, "channels: undecodable message on subscribed topic; skipping");
                    continue;
                };
                if send_msg(&mut ws, &Outgoing::Event { topic: topic.to_string(), event: msg.event, payload: msg.payload }).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Dispatch one parsed frame. Returns `Err` only when the socket itself is
/// gone (send failed), telling the caller to stop the connection —
/// everything else (a denied join, an unknown leave) is a normal per-frame
/// outcome reported over the still-open socket.
async fn handle_frame(
    ws: &mut WebSocket,
    joins: &mut Joins,
    ctx: &Ctx<'_>,
    frame: Incoming,
) -> Result<(), axum::Error> {
    match frame {
        Incoming::Join { r#ref, topic, csrf } => {
            handle_join(ws, joins, ctx, r#ref, topic, csrf.as_deref()).await
        }
        Incoming::Leave { r#ref, topic } => {
            joins.remove(&topic);
            send_msg(ws, &Outgoing::Left { r#ref, topic }).await
        }
        Incoming::Publish {
            r#ref,
            topic,
            event,
            payload,
            csrf,
        } => handle_publish(ws, ctx, r#ref, topic, event, payload, csrf.as_deref()).await,
        Incoming::Ping => send_msg(ws, &Outgoing::Pong).await,
    }
}

/// Whether `csrf` satisfies the connection's CSRF requirement — always true
/// when `require_csrf` is false (bearer-authenticated or anonymous), else a
/// present token that verifies against `session`.
fn csrf_ok(require_csrf: bool, session: &Session, csrf: Option<&str>) -> bool {
    !require_csrf || csrf.is_some_and(|c| session.verify_csrf(c))
}

async fn handle_join(
    ws: &mut WebSocket,
    joins: &mut Joins,
    ctx: &Ctx<'_>,
    r#ref: String,
    topic: String,
    csrf: Option<&str>,
) -> Result<(), axum::Error> {
    // Length first, before the topic reaches policy evaluation, a log line, or
    // an error message: a join is what makes the wire-supplied topic *stick
    // around* (pub/sub registry entry, join map, every queued delivery), so an
    // oversized one is refused outright the same way an over-cap join count is.
    if topic.len() > MAX_TOPIC_BYTES {
        tracing::warn!(
            len = topic.len(),
            limit = MAX_TOPIC_BYTES,
            "channels join refused: topic too long"
        );
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: format!("topic too long (limit {MAX_TOPIC_BYTES} bytes)"),
            },
        )
        .await;
    }
    if !csrf_ok(ctx.require_csrf, ctx.session, csrf) {
        tracing::warn!(topic = ?topic, "channels join rejected: missing or invalid CSRF token");
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: "invalid or missing CSRF token".to_string(),
            },
        )
        .await;
    }
    if !enforce(
        ctx.policy.as_ref(),
        ctx.actor,
        &topic,
        ChannelAction::Subscribe,
    ) {
        tracing::warn!(topic = ?topic, "channels join denied by policy");
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: format!("not authorized to subscribe to {topic:?}"),
            },
        )
        .await;
    }
    // Re-joining an already-joined topic just re-acks (no duplicate
    // forwarder), but only after the same CSRF/policy checks any other join
    // frame gets — every `Join` frame is gated, not just the first one for a
    // given topic.
    if joins.contains(&topic) {
        return send_msg(ws, &Outgoing::Joined { r#ref, topic }).await;
    }
    if joins.len() >= MAX_JOINS_PER_CONNECTION {
        tracing::warn!(topic = ?topic, limit = MAX_JOINS_PER_CONNECTION, "channels join refused: too many topics on one connection");
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: "too many joined topics on this connection".to_string(),
            },
        )
        .await;
    }

    let sub = ctx.pubsub.subscribe(&topic);
    let tx = ctx.info_tx.clone();
    let topic_tag: Arc<str> = Arc::from(topic.as_str());
    let handle = tokio::spawn(forward_topic_messages(sub, topic_tag, tx));
    joins.insert(topic.clone(), handle);
    send_msg(ws, &Outgoing::Joined { r#ref, topic }).await
}

/// Drain `sub` for as long as it lives, forwarding each message to `tx`
/// tagged with `topic`. Pulled out of [`handle_join`] as a free function so
/// its two failure-tolerant paths — a lagging subscription and a full
/// connection queue — are directly unit-testable without a real WebSocket.
async fn forward_topic_messages(mut sub: Subscription, topic: Arc<str>, tx: mpsc::Sender<Info>) {
    loop {
        match sub.recv().await {
            // The inbound queue is bounded; if the connection loop has fallen
            // behind and it's full, shed this message rather than blocking the
            // forwarder or growing memory without bound. Tagging a delivery
            // clones the `Arc`, never the topic string itself.
            Ok(msg) => match tx.try_send((Arc::clone(&topic), msg)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::debug!(topic = ?topic, "channels info queue full; dropping message");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break, // connection gone
            },
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => break,
        }
    }
}

async fn handle_publish(
    ws: &mut WebSocket,
    ctx: &Ctx<'_>,
    r#ref: String,
    topic: String,
    event: String,
    payload: Value,
    csrf: Option<&str>,
) -> Result<(), axum::Error> {
    if topic.len() > MAX_TOPIC_BYTES {
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: format!("topic too long (limit {MAX_TOPIC_BYTES} bytes)"),
            },
        )
        .await;
    }
    if !csrf_ok(ctx.require_csrf, ctx.session, csrf) {
        tracing::warn!(topic = ?topic, "channels publish rejected: missing or invalid CSRF token");
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: "invalid or missing CSRF token".to_string(),
            },
        )
        .await;
    }
    if !enforce(
        ctx.policy.as_ref(),
        ctx.actor,
        &topic,
        ChannelAction::Publish,
    ) {
        tracing::warn!(topic = ?topic, "channels publish denied by policy");
        return send_msg(
            ws,
            &Outgoing::Error {
                r#ref: Some(r#ref),
                reason: format!("not authorized to publish to {topic:?}"),
            },
        )
        .await;
    }
    ctx.pubsub
        .broadcast(&topic, protocol::encode(event, &payload));
    send_msg(ws, &Outgoing::Published { r#ref, topic }).await
}

/// Serialize and send one protocol message.
async fn send_msg(ws: &mut WebSocket, msg: &Outgoing) -> Result<(), axum::Error> {
    ws.send(Message::Text(msg.to_json().into())).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;
    // ---- log-injection safety ----------------------------------------------

    /// `Incoming` is internally tagged, so an unrecognized `type` lands in
    /// serde's message *verbatim* — the peer's bytes end up in the error the
    /// malformed-frame arm logs. Pin the property that arm relies on: `Debug`
    /// escapes the CR/LF a peer would use to forge a second log line (CWE-117),
    /// while `Display` does not. If a serde_json upgrade ever changed this, the
    /// `?` sigil there would silently stop protecting the log stream. Mirrors
    /// onrush-live's identical test.
    #[test]
    fn frame_parse_error_debug_escapes_peer_supplied_control_characters() {
        let err = serde_json::from_str::<Incoming>(r#"{"type":"x\nINFO forged log line"}"#)
            .expect_err("an unknown tag is a parse error");
        assert!(
            err.to_string().contains('\n'),
            "Display echoes the peer's bytes unescaped"
        );
        let debug = format!("{err:?}");
        assert!(!debug.contains('\n') && !debug.contains('\r'), "{debug}");
        assert!(debug.contains("\\n"), "{debug}");
    }

    /// Every `topic` this module logs came verbatim from a peer's `Join`,
    /// `Leave` or `Publish` frame, so those sites record it with `?` (Debug)
    /// too. Pin the same property for a bare topic string: Debug escapes the
    /// newline a peer would use to forge a log record, Display passes it
    /// through.
    #[test]
    fn peer_topic_debug_escapes_control_characters() {
        // Display would write these bytes straight through, so the newline
        // would open a second, wholly attacker-authored log record.
        let topic = "x\n2026-01-01T00:00:00Z WARN onrush_web: forged".to_string();
        let debug = format!("{topic:?}");
        assert!(!debug.contains('\n') && !debug.contains('\r'), "{debug}");
        assert!(debug.contains("\\n"), "{debug}");
    }

    #[test]
    fn csrf_ok_when_not_required_regardless_of_token() {
        let session = Session::empty();
        assert!(csrf_ok(false, &session, None));
        assert!(csrf_ok(false, &session, Some("garbage")));
    }

    #[test]
    fn csrf_ok_requires_a_verifying_token_when_required() {
        let session = Session::empty();
        let token = session.csrf_token();
        assert!(!csrf_ok(true, &session, None));
        assert!(!csrf_ok(true, &session, Some("garbage")));
        assert!(csrf_ok(true, &session, Some(&token)));
    }

    #[tokio::test]
    async fn forwarder_sheds_messages_once_the_connection_queue_is_full() {
        let pubsub = PubSub::new();
        let sub = pubsub.subscribe("t");
        // Capacity 1: the first delivery fills it, so anything sent before the
        // test starts draining must be dropped rather than blocking the
        // forwarder task.
        let (tx, mut rx) = mpsc::channel::<Info>(1);
        let handle = tokio::spawn(forward_topic_messages(sub, Arc::from("t"), tx));

        // No `.await` between these calls: the forwarder task cannot run until
        // this task yields, so all three are queued before it gets scheduled.
        pubsub.broadcast("t", b"a".to_vec());
        pubsub.broadcast("t", b"b".to_vec());
        pubsub.broadcast("t", b"c".to_vec());

        // Give the forwarder a chance to run ahead and hit `Full` on the 2nd
        // and 3rd messages while the mpsc queue is still occupied by the 1st.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let (topic, first) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("forwarder delivered something")
            .expect("channel open");
        assert_eq!(&*topic, "t");
        assert_eq!(first, b"a".to_vec());
        // The 2nd and 3rd were shed while the queue was full: nothing else to
        // drain, and the forwarder task is still alive (not panicked).
        assert!(
            timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err()
        );
        assert!(!handle.is_finished());
        handle.abort();
    }

    #[tokio::test]
    async fn forwarder_skips_lagged_messages_without_stopping() {
        let pubsub = PubSub::with_capacity(2);
        let sub = pubsub.subscribe("t");
        let (tx, mut rx) = mpsc::channel::<Info>(16);
        let handle = tokio::spawn(forward_topic_messages(sub, Arc::from("t"), tx));

        for i in 0..10 {
            pubsub.broadcast("t", i.to_string().into_bytes());
        }

        // With capacity 2, only the last 2 broadcasts survive; the forwarder's
        // `Err(RecvError::Lagged(_)) => continue` must skip past the rest
        // instead of stopping or erroring.
        let (_, msg) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("forwarder delivered something")
            .expect("channel open");
        assert_eq!(msg, b"8".to_vec());
        let (_, msg) = timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("forwarder delivered something")
            .expect("channel open");
        assert_eq!(msg, b"9".to_vec());
        assert!(!handle.is_finished());
        handle.abort();
    }
}
