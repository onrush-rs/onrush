//! The wire protocol: JSON frames between a channels client and this
//! connection, and the JSON envelope carried *inside* a [`onrush_pubsub`]
//! topic's opaque bytes.
//!
//! Two distinct encodings meet here, and it's worth keeping them separate in
//! your head:
//!
//! - [`Incoming`]/[`Outgoing`] are the **WebSocket frames** — what this
//!   crate's connection loop reads from and writes to the socket.
//! - [`ChannelMessage`] is what actually rides *inside* a pub/sub topic's
//!   `Vec<u8>` payload (via [`encode`]/[`decode`]) — the same bytes whether
//!   they got there via a client's [`Incoming::Publish`] frame or from
//!   ordinary server-side app code calling `pubsub.broadcast(topic,
//!   channels::encode("event", &payload))` directly, with no WebSocket
//!   frame ever involved on the publishing side. A subscribed connection
//!   decodes whatever arrives on the topic the same way regardless of which
//!   path produced it, and forwards it to its client as an [`Outgoing::Event`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The WebSocket close code sent for an unparseable frame — RFC 6455's
/// "Protocol Error" (1002). Mirrors `onrush-live`'s identical constant.
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;
/// Close code sent to every open socket when the server begins shutting down
/// (RFC 6455 "going away"). Not an error: the client reconnects with its ordinary
/// backoff, to the next process.
pub const CLOSE_GOING_AWAY: u16 = 1001;
/// Close code for a connection whose session stopped being valid after it was
/// established — the same number and meaning as `onrush-live`'s
/// `CLOSE_SESSION_REVOKED`, because a channels client reconnecting has the same
/// decision to make and no reason to learn a second vocabulary.
///
/// Channels ships no browser client of its own (apps write theirs), so this is a
/// documented wire contract rather than something the framework acts on: treat it
/// as "re-authenticate before reconnecting", not as a transient drop to retry
/// blindly.
pub const CLOSE_SESSION_REVOKED: u16 = 4401;

/// A client → server frame.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Incoming {
    /// Subscribe to `topic`. `r#ref` is a client-chosen id echoed back on the
    /// matching [`Outgoing::Joined`]/[`Outgoing::Error`] so the client can
    /// correlate the reply with the request that caused it (a client may have
    /// several joins in flight at once). `csrf` is required — and checked
    /// against the connection's session — only when the connection
    /// authenticated via a session cookie rather than a bearer token; see
    /// `crate::server`'s upgrade docs for why.
    Join {
        r#ref: String,
        topic: String,
        #[serde(default)]
        csrf: Option<String>,
    },
    /// Unsubscribe from `topic`. Leaving a topic never joined is a no-op —
    /// the server replies [`Outgoing::Left`] either way. No CSRF check:
    /// leaving is never harmful to force on someone.
    Leave { r#ref: String, topic: String },
    /// Publish `payload` under `event` to `topic` — encoded with [`encode`]
    /// and handed to [`onrush_pubsub::PubSub::broadcast`], the same as any
    /// other publisher. Every connection subscribed to `topic` (including
    /// this one, if it's also joined) receives it as an
    /// [`Outgoing::Event`] — publishing is not itself a join, so it needs
    /// its own `csrf` (the same rule as `Join`): a join-only CSRF check
    /// wouldn't protect a `Publish` sent without ever joining.
    Publish {
        r#ref: String,
        topic: String,
        event: String,
        #[serde(default)]
        payload: Value,
        #[serde(default)]
        csrf: Option<String>,
    },
    /// Application-level keepalive. Browsers' native `WebSocket` API can't
    /// send WS-protocol pings from JS, so — like `onrush-live` — the
    /// protocol carries its own, answered with [`Outgoing::Pong`].
    Ping,
}

/// A server → client frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outgoing {
    /// A [`Incoming::Join`] succeeded: the connection is now subscribed.
    Joined { r#ref: String, topic: String },
    /// A [`Incoming::Leave`] completed (or the topic wasn't joined).
    Left { r#ref: String, topic: String },
    /// A [`Incoming::Publish`] was authorized and broadcast — the topic now
    /// carries it, so every subscriber (this connection included, if
    /// joined) gets it as a separate [`Outgoing::Event`]. This ack only
    /// confirms the *server* accepted and forwarded it, not that any
    /// particular subscriber received it (pub/sub delivery is
    /// best-effort — see [`onrush_pubsub`]'s own docs on lag/backpressure).
    Published { r#ref: String, topic: String },
    /// A message arrived on a subscribed topic — decoded from the topic's
    /// raw pub/sub bytes via [`decode`].
    Event {
        topic: String,
        event: String,
        payload: Value,
    },
    /// A request failed: an unauthorized join/publish (see
    /// [`crate::policy`]), a missing/invalid CSRF token, or a malformed
    /// frame's own field-level rejection. `r#ref` is `None` only for a
    /// connection-level problem with no single request to blame (there
    /// currently isn't one — reserved for future use, mirroring
    /// `onrush-live`'s non-fatal `Error { ref: None, .. }` shape).
    Error {
        r#ref: Option<String>,
        reason: String,
    },
    /// Reply to [`Incoming::Ping`].
    Pong,
}

impl Outgoing {
    /// Serialize to the JSON text sent over the wire. Infallible: every
    /// variant here is built from data this crate already controls (no
    /// user-supplied non-JSON-safe type can reach it — `payload` is already
    /// a `Value`, never re-serialized from an arbitrary Rust type that could
    /// fail).
    pub(crate) fn to_json(&self) -> String {
        serde_json::to_string(self).expect("Outgoing always serializes")
    }
}

/// The envelope actually stored in a pub/sub topic's bytes: an event name
/// plus its JSON payload. [`encode`]/[`decode`] are the pair — call `encode`
/// before `PubSub::broadcast`, `decode` on whatever `Subscription::recv`
/// hands back (this crate does the latter for you on every joined topic;
/// reach for it directly only if you're consuming a channels topic from
/// plain app code instead of a WebSocket client).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelMessage {
    pub event: String,
    pub payload: Value,
}

/// Encode `event`/`payload` as the bytes a channels topic carries — what you
/// hand to [`onrush_pubsub::PubSub::broadcast`] to reach every subscribed
/// channels connection (client- or server-originated, symmetrically) as an
/// [`Outgoing::Event`].
pub fn encode(event: impl Into<String>, payload: &Value) -> Vec<u8> {
    serde_json::to_vec(&ChannelMessage {
        event: event.into(),
        payload: payload.clone(),
    })
    .expect("ChannelMessage always serializes")
}

/// Decode a pub/sub topic's raw bytes back into an event/payload pair.
/// `None` for anything that isn't a [`ChannelMessage`] this crate itself
/// produced (a foreign publisher on the same topic, malformed bytes) — a
/// channels connection silently skips a message it can't decode rather than
/// treating a foreign payload as a protocol violation and disconnecting.
pub fn decode(message: &[u8]) -> Option<ChannelMessage> {
    serde_json::from_slice(message).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encode_decode_round_trip() {
        let payload = json!({"text": "hi", "n": 3});
        let bytes = encode("shout", &payload);
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.event, "shout");
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn decode_rejects_foreign_bytes() {
        assert!(decode(b"not json at all").is_none());
        assert!(decode(b"\"just a string\"").is_none());
        assert!(decode(b"{}").is_none(), "missing required fields");
    }

    #[test]
    fn incoming_join_parses() {
        let raw = r#"{"type":"join","ref":"1","topic":"room:lobby"}"#;
        let frame: Incoming = serde_json::from_str(raw).unwrap();
        assert!(
            matches!(frame, Incoming::Join { r#ref, topic, csrf } if r#ref == "1" && topic == "room:lobby" && csrf.is_none())
        );
    }

    #[test]
    fn incoming_join_carries_an_explicit_csrf_token_when_present() {
        let raw = r#"{"type":"join","ref":"1","topic":"room:lobby","csrf":"tok"}"#;
        let frame: Incoming = serde_json::from_str(raw).unwrap();
        assert!(matches!(frame, Incoming::Join { csrf: Some(c), .. } if c == "tok"));
    }

    #[test]
    fn incoming_publish_defaults_payload_and_csrf_when_absent() {
        let raw = r#"{"type":"publish","ref":"1","topic":"room:lobby","event":"shout"}"#;
        let frame: Incoming = serde_json::from_str(raw).unwrap();
        assert!(
            matches!(frame, Incoming::Publish { payload, csrf, .. } if payload == Value::Null && csrf.is_none())
        );
    }

    #[test]
    fn outgoing_event_serializes_with_a_type_tag() {
        let frame = Outgoing::Event {
            topic: "room:lobby".to_string(),
            event: "shout".to_string(),
            payload: json!({"text": "hi"}),
        };
        let json = frame.to_json();
        assert!(json.contains(r#""type":"event""#));
        assert!(json.contains(r#""topic":"room:lobby""#));
    }

    #[test]
    fn malformed_incoming_frame_fails_to_parse() {
        assert!(serde_json::from_str::<Incoming>("not json").is_err());
        assert!(serde_json::from_str::<Incoming>(r#"{"type":"unknown_thing"}"#).is_err());
        // A join frame missing its required `topic`.
        assert!(serde_json::from_str::<Incoming>(r#"{"type":"join","ref":"1"}"#).is_err());
    }
}
