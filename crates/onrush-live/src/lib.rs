//! # onrush-live
//!
//! Reactivity without writing JavaScript. A [`LiveView`] is a stateful component
//! that lives on the **server**: it renders HTML, the browser shows it, and user
//! events travel back over a WebSocket to mutate state and re-render. It's rush's
//! take on Phoenix LiveView — the "invented" reactivity layer the framework leans
//! on, with htmx available for the simpler, request-shaped cases.
//!
//! ## Putting one on a page
//!
//! 1. Implement [`LiveView`] for your component (see the trait docs for a counter).
//! 2. Register it: `LiveRegistry::new().register::<Counter>("counter")`.
//! 3. Mount [`server::routes`] onto your router.
//! 4. Drop [`live_container`]`(&session, "counter", &params)` into any template — or use
//!    [`live_render`] to also run the view's `mount` server-side so the HTTP
//!    response already carries the initial HTML (the socket then morphs over it).
//!
//! The browser only ever receives HTML; there is no client-side state to manage and
//! nothing to keep in sync by hand. The client (inlined in the default layout)
//! multiplexes every live view on a page over **one** WebSocket (each element joins
//! with its own instance ref), reconnects with backoff after any drop — re-joining
//! all views — morphs renders into the DOM instead of replacing it (so focus and
//! cursor survive), and keeps the connection alive through idle proxies.

pub mod params;
pub mod policy;
pub mod protocol;
pub mod registry;
pub mod server;
pub mod socket;
mod upload_budget;
mod upload_grant;
pub mod view;

pub use async_trait::async_trait;
pub use onrush_web::Actor;
pub use policy::{SharedTopicPolicy, TopicAction, TopicPolicy, shared};
pub use protocol::{StreamAt, StreamOp};
pub use registry::LiveRegistry;
pub use socket::{Socket, UploadConfig, UploadEntry};
pub use view::{EventResult, LiveSession, LiveView};

use onrush_pubsub::PubSub;
use onrush_view::SafeHtml;
use onrush_web::Session;
use serde_json::Value;

/// Render the live container for a view registered under `view_name`, with per-instance
/// `params` (pass [`Value::Null`] for none): an empty `<div data-rush-live="…">` that
/// the client script finds, fills and keeps morphing once its socket joins (the
/// socket carries the `data-rush-csrf` token, and the `data-rush-params` JSON when
/// present, in its `join` frame). This does *not* run the view's
/// [`mount`](LiveView::mount) (and takes no registry): the server-side `mount`
/// happens at join time, or in [`live_render`].
///
/// The `session` is the page's session (the same one you pass to `page`); embedding its
/// CSRF token here is what lets a live view authenticate its socket. Reading the token
/// generates and persists one if the session doesn't have it yet (just like a form does).
/// Params are protected the same way: rendering them stores a grant in the signed
/// session, and a join presenting params without a matching grant is refused — so
/// `json!({"post_id": 42})` can't be client-edited into `{"post_id": 7}` (see
/// [`params`]).
///
/// The view receives the params in [`LiveView::mount`]. For server-rendered initial
/// content (instant first paint), prefer [`live_render`].
///
/// ```
/// let session = onrush_web::Session::empty();
/// let markup = onrush_live::live_container(&session, "reactions", &serde_json::json!({"post_id": 42}));
/// assert!(markup.contains("data-rush-live=\"reactions\""));
/// assert!(markup.contains("data-rush-csrf="));
/// assert!(markup.contains("data-rush-params="));
/// ```
pub fn live_container(session: &Session, view_name: &str, params: &Value) -> SafeHtml {
    live_container_with(session, view_name, params, SafeHtml::default())
}

/// Like [`live_container`], but with server-rendered `initial` content inside the
/// container for instant first paint (and graceful degradation if JS is disabled).
/// The live socket **morphs** the real render over it on connect.
///
/// If your initial content should come from the view's own `mount`/`render` (so it
/// can't drift), use [`live_render`] instead — it calls this with the view's actual
/// first render. `initial` is already-escaped markup (a [`SafeHtml`]); a view's own `render`
/// output reaches it through [`SafeHtml::from_trusted`], the one spelling for raw markup.
pub fn live_container_with(
    session: &Session,
    view_name: &str,
    params: &Value,
    initial: SafeHtml,
) -> SafeHtml {
    container(session, view_name, params, None, initial)
}

/// The live container with an optional locale tag. The tag is the locale of the request that
/// renders the container (`conn.live`). It goes in `data-rush-locale` and under the same
/// signature (or grant) as the params, so the client cannot change it.
fn container(
    session: &Session,
    view_name: &str,
    params: &Value,
    locale: Option<&str>,
    initial: SafeHtml,
) -> SafeHtml {
    use onrush_view::escape_html as esc;
    let json = match params {
        Value::Null => String::new(),
        other => serde_json::to_string(other).expect("JSON value serializes"),
    };
    let locale = locale.filter(|l| params::valid_locale_tag(l));
    let mut attrs = String::new();
    if !json.is_empty() {
        attrs.push_str(&format!(r#" data-rush-params="{}""#, esc(&json)));
    }
    if let Some(tag) = locale {
        attrs.push_str(&format!(r#" data-rush-locale="{}""#, esc(tag)));
    }
    if !attrs.is_empty() {
        // Preferred: a stateless signature (valid on any socket of this session,
        // even for mounts rendered after the socket opened). Without a signing
        // secret, fall back to a session-stored grant.
        let covered = params::covered(&json, locale);
        match params::sign(session, view_name, &covered) {
            Some(sig) => attrs.push_str(&format!(r#" data-rush-params-sig="{}""#, esc(&sig))),
            None => params::grant(session, view_name, &covered),
        }
    }
    SafeHtml::from_trusted(format!(
        r#"<div data-rush-live="{}" data-rush-csrf="{}"{attrs}>{}</div>"#,
        esc(view_name),
        esc(&session.csrf_token()),
        initial
    ))
}

/// The disconnected-render path: build the named view from `registry`, run its
/// (async) [`mount`](LiveView::mount) with `params`, and emit the live container
/// **with the initial HTML already inside** — so the HTTP response carries real
/// content instead of a blank box, from the *same* render code path the socket uses.
/// When the socket joins, the server re-runs mount and morphs over it.
///
/// Anything the disconnected mount subscribes to is discarded with this throwaway
/// instance (there is no socket yet); subscriptions take effect on the real mount
/// at join time.
///
/// Errors with [`Error::not_found`](onrush_core::Error) when `view_name` isn't
/// registered — a typo'd name fails where you're looking, at render time, instead
/// of as a silently-empty widget.
///
/// ```
/// # use onrush_live::{LiveRegistry, LiveView, live_render};
/// # #[derive(Default)]
/// # struct Counter;
/// # #[onrush_live::async_trait]
/// # impl LiveView for Counter {
/// #     fn render(&self) -> String { "0".to_string() }
/// # }
/// # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
/// let registry = LiveRegistry::new().register::<Counter>("counter");
/// let session = onrush_web::Session::empty();
/// let markup = live_render(&registry, &session, "counter", &serde_json::Value::Null)
///     .await
///     .unwrap();
/// assert!(markup.contains("0"));
/// assert!(live_render(&registry, &session, "countr", &serde_json::Value::Null).await.is_err());
/// # });
/// ```
pub async fn live_render(
    registry: &LiveRegistry,
    session: &Session,
    view_name: &str,
    params: &Value,
) -> onrush_core::Result<SafeHtml> {
    live_render_impl(registry, session, None, None, None, None, view_name, params).await
}

/// Like [`live_render`], but the view's disconnected mount can reach the app's
/// [`Repo`](onrush_orm::Repo) through [`Socket::repo`], so the server-rendered first paint
/// loads the same data the connected mount does (re-reading through
/// [`Socket::actor_repo`], the page's actor). Pass `state.repo()`.
pub async fn live_render_with_repo(
    registry: &LiveRegistry,
    session: &Session,
    repo: &onrush_orm::Repo,
    view_name: &str,
    params: &Value,
) -> onrush_core::Result<SafeHtml> {
    live_render_impl(
        registry,
        session,
        None,
        None,
        Some(repo.clone()),
        None,
        view_name,
        params,
    )
    .await
}

/// Like [`live_render`], but the view's disconnected mount shares `cache` — the same
/// [`MemoCache`](onrush_web::MemoCache) the controller rendering this page already
/// extracted — instead of getting its own fresh, private one. A `#[memoize]` lookup
/// the controller (or an earlier `live_render_with_cache` call on the same page)
/// already ran is a cache hit here rather than a repeat database query.
///
/// ```
/// # use onrush_live::{LiveRegistry, LiveView, live_render_with_cache};
/// # use onrush_web::MemoCache;
/// # #[derive(Default)]
/// # struct Counter;
/// # #[onrush_live::async_trait]
/// # impl LiveView for Counter {
/// #     fn render(&self) -> String { "0".to_string() }
/// # }
/// # tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
/// let registry = LiveRegistry::new().register::<Counter>("counter");
/// let session = onrush_web::Session::empty();
/// let cache = MemoCache::new(); // in a real handler: the extracted `MemoCache`
/// let markup = live_render_with_cache(&registry, &session, &cache, "counter", &serde_json::Value::Null)
///     .await
///     .unwrap();
/// assert!(markup.contains("0"));
/// # });
/// ```
pub async fn live_render_with_cache(
    registry: &LiveRegistry,
    session: &Session,
    cache: &onrush_web::MemoCache,
    view_name: &str,
    params: &Value,
) -> onrush_core::Result<SafeHtml> {
    live_render_impl(
        registry,
        session,
        None,
        Some(cache.clone()),
        None,
        None,
        view_name,
        params,
    )
    .await
}

/// `mount_session` is the session the disconnected mount reads (identity and data), when it
/// differs from the page `session` that carries the CSRF token and the params grant: `conn.live`
/// passes an anonymous one for a revoked session, as the socket upgrade would.
#[allow(clippy::too_many_arguments)]
async fn live_render_impl(
    registry: &LiveRegistry,
    session: &Session,
    mount_session: Option<Session>,
    cache: Option<onrush_web::MemoCache>,
    repo: Option<onrush_orm::Repo>,
    locale: Option<std::sync::Arc<onrush_web::error::ErrorLocale>>,
    view_name: &str,
    params: &Value,
) -> onrush_core::Result<SafeHtml> {
    let Some(view) = registry.build(view_name) else {
        return Err(onrush_core::Error::not_found(format!(
            "unknown live view {view_name:?} (is it registered?)"
        )));
    };
    // A throwaway session drives the disconnected mount. Its pub/sub hub is private —
    // mount-time subscriptions are dropped with it — but the *page* session is shared,
    // so identity reads and the params grant behave exactly as on the socket path.
    // The socket reports `connected() == false`, so a mount can keep this pass cheap
    // (skip subscriptions and expensive live-only work — the Phoenix pattern).
    let mount_session = mount_session.unwrap_or_else(|| session.clone());
    let mut disconnected = LiveSession::new(view, PubSub::new(), mount_session);
    if let Some(cache) = cache {
        disconnected = disconnected.with_memo_cache(cache);
    }
    if let Some(repo) = repo {
        disconnected = disconnected.with_repo(repo);
    }
    let locale_tag = locale.as_ref().map(|l| l.tag().to_string());
    if let Some(locale) = locale {
        disconnected = disconnected.with_locale(locale);
    }
    disconnected.mark_disconnected();
    // `render` yields a finished, already-escaped HTML `String`, embedded verbatim in
    // the mount container.
    let initial = disconnected.mount(params).await;
    // Stream ops queued during this disconnected pass have no frame to ride (there's
    // no socket yet), so they'd vanish silently and leave an empty container on first
    // paint. Warn instead: emit the initial items inline in `render()`, or gate the
    // `stream_*` calls on `socket.connected()` (see the docs "First paint & SSR").
    if !disconnected.take_stream_ops().is_empty() {
        tracing::warn!(
            view = view_name,
            "stream ops queued during the disconnected SSR mount are ignored — render the initial items inline, or gate stream_* on socket.connected()"
        );
    }
    Ok(container(
        session,
        view_name,
        params,
        locale_tag.as_deref(),
        SafeHtml::from_trusted(initial),
    ))
}

/// Server-rendered live views from a handler: [`LiveConn::live`] on a [`Conn`](onrush_web::Conn).
///
/// The registry that serves the sockets must be a managed value of the app
/// (`Onrush::manage(Arc<LiveRegistry>)`). The scaffold of `rush new` does this.
#[async_trait]
pub trait LiveConn {
    /// Render the live view `view_name` for this request, **with its first paint inside** the
    /// container. It builds the view from the managed `Arc<LiveRegistry>`, runs its `mount`
    /// with `params` (not connected, with the repo of the app), and signs the params.
    /// Print the result in a template with plain `{{ x }}`.
    ///
    /// This is [`live_render_with_repo`] with the registry and the repo read from the app
    /// state. `mount` runs twice: once here and once when the socket joins. Gate subscriptions
    /// on `socket.connected()`. The mount sees the actor that the socket will see: a session
    /// that the installed `SessionAuthVerifier` rejects mounts as anonymous. An unregistered
    /// name is a 404 and an unmanaged registry is a 500 that names the fix.
    ///
    /// The view also sees the **locale of this request** ([`Socket::locale`]). The container
    /// carries its tag in `data-rush-locale`, under the signature of the params. The socket
    /// resolves it again with the resolver of the app, so the first paint and every later
    /// render use the same language.
    async fn live(&self, view_name: &str, params: &Value) -> onrush_core::Result<SafeHtml>;
}

#[async_trait]
impl LiveConn for onrush_web::Conn {
    async fn live(&self, view_name: &str, params: &Value) -> onrush_core::Result<SafeHtml> {
        let registry = self
            .state()
            .get::<std::sync::Arc<LiveRegistry>>()
            .ok_or_else(|| {
                onrush_core::Error::internal(
                    "conn.live needs the live registry as a managed value: build it as \
                     `Arc<LiveRegistry>`, pass it to `Onrush::manage(..)` and to \
                     `onrush::live::server::routes(..)`",
                )
            })?;
        // The socket upgrade strips the identity of a session that the installed verifier
        // rejects (`server::drop_revoked_identity`). The first paint must not show more than
        // the socket will: a revoked session mounts as an anonymous, empty session. The page
        // session still carries the CSRF token and the params grant.
        let mount_session = onrush_web::authz::session_revoked(self.session(), self.state())
            .await
            .then(Session::empty);
        live_render_impl(
            registry,
            self.session(),
            mount_session,
            None,
            Some(self.repo().clone()),
            Some(self.locale_shared()),
            view_name,
            params,
        )
        .await
    }
}

/// The items you reach for when writing live views.
pub mod prelude {
    pub use crate::policy::{TopicAction, TopicPolicy};
    pub use crate::protocol::{StreamAt, StreamOp};
    pub use crate::registry::LiveRegistry;
    pub use crate::socket::{Socket, UploadConfig, UploadEntry};
    pub use crate::view::{EventResult, LiveSession, LiveView};
    pub use crate::{
        LiveConn, async_trait, live_container, live_container_with, live_render,
        live_render_with_cache, live_render_with_repo,
    };
    pub use onrush_orm::{BulkOp, ChangeKind, Changed};
    pub use onrush_view::escape_html;
    /// The context builder for [`LiveView::render_template`] — so a
    /// template-backed view needs no direct `minijinja` dependency.
    pub use onrush_view::minijinja::context;
    pub use onrush_web::MemoCache;
    pub use onrush_web::{Actor, Session};
    pub use serde_json::Value;
}

#[cfg(test)]
mod tests {
    use super::prelude::*;
    use onrush_pubsub::PubSub;
    use onrush_web::Session;

    /// A chat-room view: subscribes to a room topic on mount, appends broadcast
    /// messages to its log (tagged with the topic they arrived on), and broadcasts
    /// when the user sends one. It can also switch rooms — exercising unsubscribe.
    #[derive(Default)]
    struct Room {
        current: String,
        messages: Vec<String>,
    }

    #[async_trait]
    impl LiveView for Room {
        async fn mount(&mut self, params: &Value, socket: &mut Socket) {
            // Per-instance params choose the room; default to the lobby.
            self.current = params
                .get("room")
                .and_then(Value::as_str)
                .unwrap_or("room:lobby")
                .to_string();
            socket.subscribe(&self.current);
        }

        async fn handle_event(
            &mut self,
            event: &str,
            payload: &Value,
            socket: &mut Socket,
        ) -> EventResult {
            match event {
                "send" => {
                    if let Some(text) = payload.get("text").and_then(Value::as_str) {
                        socket.broadcast(&self.current, text.as_bytes().to_vec());
                    }
                    EventResult::Handled
                }
                "switch" => {
                    if let Some(room) = payload.get("room").and_then(Value::as_str) {
                        socket.unsubscribe(&self.current);
                        socket.subscribe(room);
                        self.current = room.to_string();
                    }
                    EventResult::Handled
                }
                _ => EventResult::Unhandled,
            }
        }

        async fn handle_info(&mut self, topic: &str, message: &[u8], _socket: &mut Socket) {
            // Multi-topic views can dispatch on the topic — it's no longer discarded.
            self.messages
                .push(format!("[{topic}] {}", String::from_utf8_lossy(message)));
        }

        fn render(&self) -> String {
            let items: String = self
                .messages
                .iter()
                .map(|msg| format!("<li>{}</li>", onrush_view::escape_html(msg)))
                .collect();
            format!("<ul>{items}</ul>")
        }
    }

    /// `live_container` returns a `SafeHtml`: a template prints it with plain `{{ x }}`, no
    /// `| safe` and no wrapper (a `String` would be entity-escaped).
    #[test]
    fn live_container_prints_in_a_template_without_the_safe_filter() {
        let session = Session::empty();
        let mount = live_container(&session, "counter", &serde_json::Value::Null);
        let mut env = onrush_view::minijinja::Environment::new();
        env.add_template("t.html", "{{ m }}").unwrap();
        let out = env
            .get_template("t.html")
            .unwrap()
            .render(onrush_view::minijinja::context! { m => mount })
            .unwrap();
        assert!(out.starts_with(r#"<div data-rush-live="counter""#), "{out}");
    }

    #[test]
    fn live_container_is_an_empty_container() {
        // Takes no registry, so it cannot run `mount`: the container is empty.
        let session = Session::empty();
        let params = serde_json::json!({"post_id": 42});
        let new = live_container(&session, "reactions", &params);
        assert!(new.ends_with("></div>"), "{new}");
        assert!(new.contains("data-rush-live=\"reactions\""));
        let initial = || onrush_view::SafeHtml::from_trusted("<b>0</b>");
        assert!(
            live_container_with(&session, "c", &Value::Null, initial()).contains("<b>0</b></div>")
        );
    }

    #[test]
    fn live_container_emits_marker_csrf_and_params() {
        let session = Session::empty();
        let markup = live_container(&session, "reactions", &serde_json::json!({"post_id": 42}));
        assert!(markup.contains("data-rush-live=\"reactions\""));
        // The CSRF token is embedded so the client can bind its join to the session.
        assert!(markup.contains("data-rush-csrf="));
        // Params are embedded for the join frame (attribute-escaped via escape_html)…
        assert!(markup.contains("data-rush-params="));
        assert!(markup.contains("post_id"));
        // …and granted in the session so the join can verify them.
        assert!(crate::params::verify(
            &session,
            "reactions",
            &serde_json::to_string(&serde_json::json!({"post_id": 42})).unwrap()
        ));
    }

    #[test]
    fn live_container_without_params_omits_the_attribute() {
        let markup = live_container(&Session::empty(), "counter", &Value::Null);
        assert!(markup.contains("data-rush-live=\"counter\""));
        assert!(!markup.contains("data-rush-params"));
    }

    #[tokio::test]
    async fn live_render_runs_mount_and_embeds_the_initial_html() {
        let registry = LiveRegistry::new().register::<Room>("room");
        let session = Session::empty();

        // The *container + initial render* must be present in the HTTP response,
        // not an empty div: the view's mount ran and its render is inside.
        let markup = live_render(&registry, &session, "room", &Value::Null)
            .await
            .unwrap();
        assert!(markup.contains("data-rush-live=\"room\""));
        assert!(markup.contains("<ul>")); // the view's own render, inside the container

        // A typo'd view name fails at render time, where the developer is looking.
        assert!(
            live_render(&registry, &session, "rom", &Value::Null)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn broadcast_reaches_subscribed_view_with_topic() {
        let pubsub = PubSub::new();
        let mut a = LiveSession::new(Box::new(Room::default()), pubsub.clone(), Session::empty());
        let mut b = LiveSession::new(Box::new(Room::default()), pubsub.clone(), Session::empty());
        a.mount(&Value::Null).await;
        b.mount(&Value::Null).await;

        // `a` sends; both `a` and `b` are subscribed to room:lobby and should see
        // it — awaited deterministically, no guessed forwarder delay.
        a.handle_event("send", &serde_json::json!({"text": "hello"}))
            .await;

        let within = std::time::Duration::from_secs(2);
        let render_a = a
            .next_info_within(within)
            .await
            .expect("a receives its own message");
        let render_b = b
            .next_info_within(within)
            .await
            .expect("b receives the message");
        // handle_info saw the topic, not just anonymous bytes.
        assert!(render_a.contains("[room:lobby] hello"));
        assert!(render_b.contains("[room:lobby] hello"));
    }

    #[tokio::test]
    async fn mount_params_choose_the_topic() {
        let pubsub = PubSub::new();
        let mut a = LiveSession::new(Box::new(Room::default()), pubsub.clone(), Session::empty());
        a.mount(&serde_json::json!({"room": "post:7:reactions"}))
            .await;
        assert!(a.socket().is_subscribed("post:7:reactions"));
        assert!(!a.socket().is_subscribed("room:lobby"));
    }

    #[tokio::test]
    async fn switching_rooms_unsubscribes_the_old_topic() {
        let pubsub = PubSub::new();
        let mut a = LiveSession::new(Box::new(Room::default()), pubsub.clone(), Session::empty());
        a.mount(&Value::Null).await;
        assert!(a.socket().is_subscribed("room:lobby"));

        a.handle_event("switch", &serde_json::json!({"room": "room:rust"}))
            .await;
        assert!(a.socket().is_subscribed("room:rust"));
        assert!(!a.socket().is_subscribed("room:lobby"));
        assert_eq!(a.socket().subscription_count(), 1);

        // Old-room broadcasts no longer arrive; new-room ones do. The fresh
        // message is awaited (deterministic); the stale one is then provably
        // absent — the channel is FIFO, so anything the lobby forwarder had
        // delivered would already be sitting in front of the fresh message.
        pubsub.broadcast("room:lobby", b"stale".to_vec());
        pubsub.broadcast("room:rust", b"fresh".to_vec());
        let render = a
            .next_info_within(std::time::Duration::from_secs(2))
            .await
            .expect("new room delivers");
        assert!(render.contains("[room:rust] fresh"));
        assert!(a.try_next_info().await.is_none(), "old room must be silent");
    }

    #[tokio::test]
    async fn view_without_subscription_gets_no_info() {
        let pubsub = PubSub::new();
        let mut a = LiveSession::new(Box::new(Room::default()), pubsub.clone(), Session::empty());
        a.mount(&Value::Null).await;
        // Broadcast to a topic nobody here subscribed to: the bounded wait comes
        // back empty (a short deadline is fine for a must-NOT-arrive assertion —
        // longer only makes the suite slower, not more correct).
        pubsub.broadcast("room:other", b"nope".to_vec());
        assert!(
            a.next_info_within(std::time::Duration::from_millis(100))
                .await
                .is_none()
        );
    }
}
