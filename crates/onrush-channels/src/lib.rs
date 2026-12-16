//! # onrush-channels
//!
//! A thin JSON-over-WebSocket layer on top of [`onrush_pubsub`], for SPA,
//! mobile, and other non-browser clients that want to subscribe to topics
//! and exchange JSON messages **without** `onrush-live`'s server-rendered
//! HTML diffing — a raw pub/sub socket, not a reactive view.
//!
//! ## Choosing channels vs. live views
//!
//! | | `onrush-live` | `onrush-channels` |
//! |---|---|---|
//! | Client renders | Server (HTML diffs pushed over the wire) | Client (raw JSON) |
//! | Best for | Server-rendered pages, `htmx`-adjacent apps | SPA/mobile apps, any non-browser client |
//! | Wire unit | A mounted *view* (`Join{view, ...}`) | A pub/sub *topic* (`Join{topic, ...}`) |
//! | Auth | Session cookie + per-join CSRF | Bearer token *or* session cookie + CSRF |
//!
//! Both sit on the same [`onrush_pubsub::PubSub`] hub — a topic a live view
//! subscribes to and a topic a channels client joins are the same kind of
//! topic, interchangeably. An app can run both: e.g. a browser dashboard
//! built with live views, and a mobile app talking to the same rooms over
//! channels, each seeing the other's activity through shared topics.
//!
//! ## Quick start
//!
//! ```no_run
//! use onrush_channels::policy::{shared, ChannelAction, ChannelPolicy};
//! use onrush_channels::routes;
//! use onrush_core::Actor;
//! use axum::Extension;
//! # use onrush_web::AppState;
//!
//! struct PublicRoomsOnly;
//! impl ChannelPolicy for PublicRoomsOnly {
//!     fn authorize(&self, _actor: &Actor, topic: &str, _action: ChannelAction) -> bool {
//!         topic.starts_with("room:")
//!     }
//! }
//!
//! # fn demo() -> axum::Router<AppState> {
//! axum::Router::new()
//!     .merge(routes("/channels/websocket"))
//!     .layer(Extension(shared(PublicRoomsOnly)))
//! # }
//! ```
//!
//! A client connects, joins a topic, and either side can publish:
//!
//! ```text
//! → {"type":"join","ref":"1","topic":"room:lobby"}
//! ← {"type":"joined","ref":"1","topic":"room:lobby"}
//! → {"type":"publish","ref":"2","topic":"room:lobby","event":"shout","payload":{"text":"hi"}}
//! ← {"type":"published","ref":"2","topic":"room:lobby"}
//! ← {"type":"event","topic":"room:lobby","event":"shout","payload":{"text":"hi"}}
//! ```
//!
//! That last `event` frame is delivered to **every** connection joined to
//! `room:lobby` — including the publisher, since [`PubSub::broadcast`](onrush_pubsub::PubSub::broadcast)
//! doesn't distinguish sender from subscriber. Ordinary server-side app code
//! can publish to the same topic with [`encode`] and
//! [`PubSub::broadcast`](onrush_pubsub::PubSub::broadcast) directly — no
//! WebSocket frame or client connection required on that side at all.
//!
//! See [`policy`] for topic authorization (**secure by default** — unlike
//! `onrush-live`'s allow-by-default `TopicPolicy`, a channels connection
//! with no policy installed is denied every subscribe and publish) and
//! `server`'s module docs for how the WebSocket upgrade authenticates.

pub mod policy;
pub mod protocol;
mod server;

pub use protocol::{ChannelMessage, decode, encode};
pub use server::{routes, run_connection};
