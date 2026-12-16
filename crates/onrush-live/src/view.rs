//! The [`LiveView`] trait and the [`LiveSession`] that drives one instance.
//!
//! A live view is a small server-side state machine: it [`mount`](LiveView::mount)s
//! (with its instance params), reacts to browser [`handle_event`](LiveView::handle_event)s
//! and pub/sub [`handle_info`](LiveView::handle_info) messages, and
//! [`render`](LiveView::render)s itself to HTML after each. The framework pushes that
//! HTML to the browser, which morphs it into the DOM — no client state, no JSON API,
//! no JavaScript to write.
//!
//! ```
//! use onrush_live::prelude::*;
//!
//! #[derive(Default)]
//! struct Counter { count: i64 }
//!
//! #[onrush_live::async_trait]
//! impl LiveView for Counter {
//!     async fn mount(&mut self, params: &serde_json::Value, _s: &mut Socket) {
//!         // Per-instance params from `live_container(&session, "counter", &json!({"start": 10}))`.
//!         self.count = params.get("start").and_then(|v| v.as_i64()).unwrap_or(0);
//!     }
//!     async fn handle_event(&mut self, event: &str, _p: &serde_json::Value, _s: &mut Socket) -> EventResult {
//!         match event {
//!             "inc" => self.count += 1,
//!             "dec" => self.count -= 1,
//!             _ => return EventResult::Unhandled,
//!         }
//!         EventResult::Handled
//!     }
//!     // `render` returns a `String` of HTML. Interpolate values with `escape_html`
//!     // (a plain `i64` needs no escaping); the framework pushes the result to the
//!     // browser, which morphs it into the DOM.
//!     fn render(&self) -> String {
//!         format!(
//!             "<button rush-click=\"dec\">-</button><span>{}</span><button rush-click=\"inc\">+</button>",
//!             self.count,
//!         )
//!     }
//! }
//! ```

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

use onrush_pubsub::PubSub;
use onrush_web::Session;

use crate::socket::{Info, Socket};

/// What became of a browser event: did the view recognize it?
///
/// Returned from [`LiveView::handle_event`] so the framework can make typos *loud*
/// instead of silent: an event that falls through to the default implementation (or
/// to your `_ =>` arm returning [`Unhandled`](EventResult::Unhandled)) is logged
/// server-side, and in dev an error frame is pushed to the browser console and a
/// badge appears on the element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventResult {
    /// The view recognized and processed the event.
    Handled,
    /// No handler matched — usually a typo between the `rush-click` attribute and the
    /// `match` arm. Surfaced in dev, logged in prod.
    Unhandled,
}

/// A stateful, server-rendered, reactive view.
///
/// Implement [`render`](LiveView::render) (required) and whichever callbacks you
/// need. The view owns its state in its own fields; callbacks mutate it.
#[async_trait]
pub trait LiveView: Send + 'static {
    /// Called once when the view connects (and again for the disconnected HTTP render
    /// via [`live_render`](crate::live_render)). `params` are this instance's mount
    /// params from [`live_container`](crate::live_container) — `Value::Null` when none were
    /// given. Being async, this is the sanctioned place to load initial state from the
    /// database, then [`Socket::subscribe`] to any topics you want live updates from.
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        let _ = (params, socket);
    }

    /// Handle a DOM event from the browser (a click, input, or form submit). The
    /// payload carries form fields, the input `value`, and any `rush-value-*`
    /// attributes from the triggering element (`rush-value-id="42"` → `payload["id"]`).
    ///
    /// Return [`EventResult::Handled`] from arms you matched and
    /// [`EventResult::Unhandled`] from the fall-through so typos surface (see
    /// [`EventResult`]).
    async fn handle_event(
        &mut self,
        event: &str,
        payload: &Value,
        socket: &mut Socket,
    ) -> EventResult {
        let _ = (event, payload, socket);
        EventResult::Unhandled
    }

    /// Handle a message delivered from a subscribed pub/sub topic. `topic` names the
    /// topic the message arrived on, so a view subscribed to several can dispatch.
    async fn handle_info(&mut self, topic: &str, message: &[u8], socket: &mut Socket) {
        let _ = (topic, message, socket);
    }

    /// Render the view's current state to an HTML `String`. Called after mount and each
    /// callback; the result is pushed to the browser and morphed into the live DOM.
    ///
    /// **Escaping is the renderer's job now that this returns a raw `String`.** A live
    /// view's HTML is broadcast to every subscriber, so a single unescaped value is XSS
    /// multiplexed across all connected clients. The safe default is
    /// [`render_template`](Self::render_template) — an HTML file, auto-escaped by the
    /// engine. When you build the string with `format!` instead, pass every
    /// user-controlled value through [`escape_html`](onrush_view::escape_html);
    /// interpolating untrusted data **unescaped** is the XSS footgun this broadcast
    /// loop most punishes.
    fn render(&self) -> String;

    /// Render an app template file (under the configured `templates/` dir) to the
    /// `String` that [`render`](Self::render) returns — the **template-first** live
    /// view, auto-escaped like every other onrush template:
    ///
    /// ```ignore
    /// fn render(&self) -> String {
    ///     self.render_template("counter.html", context! { count => self.count })
    /// }
    /// ```
    ///
    /// A map context gets `locale`, the tag of [`Socket::locale`], unless it has its own. This
    /// holds in `render` and in `mount`, `handle_event` and `handle_info` (a stream item), so
    /// template `t()` follows the viewer. Outside a live session there is no tag to add.
    ///
    /// A render failure can't bubble (`render` is infallible by design — it runs in
    /// a socket loop with no request to fail): the error is logged server-side and
    /// the browser gets a small error fragment — with the actual message in
    /// development, a generic one in production. Boot's `templating::check()` makes
    /// a *broken* template a startup failure anyway; this path is for the residue
    /// (a missing context key under SemiStrict, a template deleted at runtime).
    fn render_template<S: serde::Serialize>(&self, name: &str, ctx: S) -> String
    where
        Self: Sized,
    {
        match onrush_view::templating::render_global(name, with_locale(ctx)) {
            Ok(html) => html,
            Err(e) => {
                tracing::error!(template = name, error = %e, "live view template render failed");
                if onrush_core::error::dev_mode() {
                    format!(
                        r#"<div class="rush-live-error">template error in {}: {}</div>"#,
                        onrush_view::escape_html(name),
                        onrush_view::escape_html(&e.to_string()),
                    )
                } else {
                    r#"<div class="rush-live-error">something went wrong rendering this view</div>"#
                        .to_string()
                }
            }
        }
    }
}

tokio::task_local! {
    /// The locale tag of the live view whose callback or `render` runs in this task, if any.
    /// `LiveSession` and the socket loop set it around `mount`, `handle_event`, `handle_info`
    /// and `render`, so a `render_template` call in any of them (a stream item, say) sees it.
    /// A task-local value follows the task across an `.await` and never leaks to another task.
    static RENDER_LOCALE: RenderScope;
}

/// What a live render shares with its template: the locale tag and the name of the app time
/// zone (`rush_time_zone`, which the `local_time` and `local_date` filters read).
#[derive(Clone)]
pub(crate) struct RenderScope {
    language: onrush_view::minijinja::Value,
    zone: String,
}

impl RenderScope {
    /// The scope of `socket`: its locale and the app zone.
    pub(crate) fn of(socket: &Socket) -> Self {
        Self {
            language: socket.locale().language_context(),
            zone: socket.time_zone().name().to_string(),
        }
    }
}

/// Run `fut` (a callback of a live view) with `tag` as the locale of
/// [`LiveView::render_template`].
pub(crate) async fn locale_scope<F: std::future::Future>(tag: RenderScope, fut: F) -> F::Output {
    RENDER_LOCALE.scope(tag, fut).await
}

/// `ctx` with `locale` set to the tag of the rendering view, unless `ctx` has a `locale` of its
/// own (the view may pick another one). A context that is not a map passes through.
fn with_locale<S: serde::Serialize>(ctx: S) -> onrush_view::minijinja::Value {
    let value = onrush_view::minijinja::Value::from_serialize(&ctx);
    let Ok(scope) = RENDER_LOCALE.try_with(Clone::clone) else {
        return value;
    };
    if value.kind() != onrush_view::minijinja::value::ValueKind::Map {
        return value;
    }
    // The view may pick its own locale or zone: a key of the context wins.
    onrush_view::minijinja::context! {
        ..value,
        ..scope.language,
        ..onrush_view::minijinja::context! { rush_time_zone => scope.zone }
    }
}

/// Bound on the per-connection inbound pub/sub queue. A fast publisher feeding a view
/// that renders slowly would grow an unbounded queue without limit (OOM); with a bound,
/// the forwarder sheds messages once it's full (see [`Socket::subscribe`]) instead.
pub(crate) const INFO_CHANNEL_BOUND: usize = 256;

/// `first` and all messages that already wait behind it in `rx`. The change notices are merged for
/// each resource ([`onrush_web::change_coalesce::coalesce`]). A view gets this batch when it was
/// busy while notices queued.
///
/// - The function drains the queue without waiting. There is no timer and no added delay.
/// - A view that keeps up gets each notice alone.
/// - A view that is behind gets one callback for each resource, not one for each write.
/// - At most [`INFO_CHANNEL_BOUND`] messages merge at one time.
pub(crate) fn coalesce_queued(first: Info, rx: &mut mpsc::Receiver<Info>) -> Vec<Info> {
    let mut batch = vec![first];
    while batch.len() < INFO_CHANNEL_BOUND {
        match rx.try_recv() {
            Ok(next) => batch.push(next),
            Err(_) => break,
        }
    }
    onrush_web::change_coalesce::coalesce(batch)
}

/// Owns one live-view instance plus its socket and inbound pub/sub channel, and
/// exposes a small step-at-a-time API. The WebSocket handler and the test harness
/// both drive a view through this type, which keeps the reactive logic testable
/// without a real socket.
pub struct LiveSession {
    view: Box<dyn LiveView>,
    socket: Socket,
    info_rx: mpsc::Receiver<Info>,
}

impl LiveSession {
    /// Wrap `view`, wiring its socket to `pubsub` and carrying the connection's
    /// authenticated `session` (loaded from the cookie on upgrade) so callbacks can read
    /// identity via [`Socket::session`].
    pub fn new(view: Box<dyn LiveView>, pubsub: PubSub, session: Session) -> Self {
        let (tx, info_rx) = mpsc::channel(INFO_CHANNEL_BOUND);
        let socket = Socket::new(pubsub, tx, session);
        LiveSession {
            view,
            socket,
            info_rx,
        }
    }

    /// Install the connection's topic [`policy`](crate::policy) (from the registry) on the
    /// socket. Builder-style; call before [`mount`](Self::mount) so a view's mount-time
    /// subscriptions are gated. `None` is allow-all.
    pub fn with_topic_policy(mut self, policy: Option<crate::policy::SharedTopicPolicy>) -> Self {
        self.socket.set_policy(policy);
        self
    }

    /// Give the socket the app's [`Repo`](onrush_orm::Repo), so the view can re-read through
    /// [`Socket::repo`] / [`Socket::actor_repo`] (the WebSocket server sets it on every
    /// connection). Builder-style; call before [`mount`](Self::mount).
    pub fn with_repo(mut self, repo: onrush_orm::Repo) -> Self {
        self.socket.set_repo(repo);
        self
    }

    /// Give the socket the locale of the request that mounted the view ([`Socket::locale`]).
    /// Builder-style; call before [`mount`](Self::mount).
    pub fn with_locale(mut self, locale: std::sync::Arc<onrush_web::error::ErrorLocale>) -> Self {
        self.socket.set_locale(locale);
        self
    }

    /// Run the view's `render` with the locale of the socket set for
    /// [`LiveView::render_template`].
    fn render_view(&self) -> String {
        let tag = RenderScope::of(&self.socket);
        RENDER_LOCALE.sync_scope(tag, || self.view.render())
    }

    /// Share `cache` as this instance's [`Socket::memo_cache`] instead of the fresh,
    /// private one [`new`](Self::new) starts with. Builder-style; call before
    /// [`mount`](Self::mount) so the view's mount-time `#[memoize]` calls see it.
    /// [`live_render_with_cache`](crate::live_render_with_cache) is the usual caller —
    /// it's how a live view's disconnected SSR mount shares the controller's cache
    /// instead of re-running a lookup the page already did.
    pub fn with_memo_cache(mut self, cache: onrush_web::MemoCache) -> Self {
        self.socket.set_memo_cache(cache);
        self
    }

    /// Run the view's `mount` with this instance's `params` (use `&Value::Null` for
    /// none) and return its first render.
    pub async fn mount(&mut self, params: &Value) -> String {
        self.socket.refresh_claims().await;
        let tag = RenderScope::of(&self.socket);
        locale_scope(tag, self.view.mount(params, &mut self.socket)).await;
        self.render_view()
    }

    /// Apply a browser event and return whether the view recognized it plus the
    /// re-render.
    pub async fn handle_event(&mut self, event: &str, payload: &Value) -> (EventResult, String) {
        self.socket.refresh_claims().await;
        let tag = RenderScope::of(&self.socket);
        let result = locale_scope(
            tag,
            self.view.handle_event(event, payload, &mut self.socket),
        )
        .await;
        (result, self.render_view())
    }

    /// Await the next pub/sub message for this view, apply it (with its topic), and
    /// return the re-render. Resolves to `None` if the channel closes.
    pub async fn next_info(&mut self) -> Option<String> {
        let first = self.info_rx.recv().await?;
        Some(self.deliver(first).await)
    }

    /// Non-blocking variant of [`next_info`](Self::next_info), for tests that don't
    /// want to await.
    pub async fn try_next_info(&mut self) -> Option<String> {
        let first = self.info_rx.try_recv().ok()?;
        Some(self.deliver(first).await)
    }

    /// [`next_info`](Self::next_info) with a deadline — **the pub/sub test
    /// synchronizer**. Awaits the next delivery for up to `within`, applies it,
    /// and returns the re-render; `None` when nothing arrived in time (or the
    /// channel closed). This replaces the `sleep(…)` + [`try_next_info`] dance:
    /// no guessed delay to flake under load, no hang when a broadcast never
    /// comes — a missed message fails in `within`, with the assertion naming
    /// what was expected.
    ///
    /// ```ignore
    /// a.handle_event("react", &Value::Null).await;
    /// let render_b = b
    ///     .next_info_within(Duration::from_secs(1))
    ///     .await
    ///     .expect("b receives the broadcast");
    /// ```
    ///
    /// [`try_next_info`]: Self::try_next_info
    pub async fn next_info_within(&mut self, within: std::time::Duration) -> Option<String> {
        let first = tokio::time::timeout(within, self.info_rx.recv())
            .await
            .ok()??;
        Some(self.deliver(first).await)
    }

    /// Deliver `first` and the messages behind it, **coalesced** (see [`coalesce_queued`]). The
    /// view gets one `handle_info` for each merged message, and then one render.
    async fn deliver(&mut self, first: Info) -> String {
        self.socket.refresh_claims().await;
        let tag = RenderScope::of(&self.socket);
        for (topic, message) in coalesce_queued(first, &mut self.info_rx) {
            locale_scope(
                tag.clone(),
                self.view.handle_info(&topic, &message, &mut self.socket),
            )
            .await;
        }
        self.render_view()
    }

    /// Take a redirect the view requested during a callback, if any.
    pub fn take_redirect(&mut self) -> Option<String> {
        self.socket.take_redirect()
    }

    /// Take the stream ops the view queued during a callback (the WS handler
    /// sends them as one [`Outgoing::Stream`](crate::protocol::Outgoing::Stream)
    /// frame; test harnesses assert on them).
    pub fn take_stream_ops(&mut self) -> Vec<crate::protocol::StreamOp> {
        self.socket.take_stream_ops()
    }

    /// Mark this session's socket as the disconnected (SSR) pass, so the view's
    /// `mount` sees [`Socket::connected`] `== false`. Used by
    /// [`live_render`](crate::live_render).
    pub(crate) fn mark_disconnected(&mut self) {
        self.socket.set_disconnected();
    }

    /// Render without stepping (current state).
    pub fn render(&self) -> String {
        self.render_view()
    }

    /// Borrow the view's socket — handy in tests for asserting subscriptions
    /// ([`Socket::is_subscribed`], [`Socket::subscription_count`]).
    pub fn socket(&self) -> &Socket {
        &self.socket
    }

    pub(crate) fn parts_mut(
        &mut self,
    ) -> (
        &mut Box<dyn LiveView>,
        &mut Socket,
        &mut mpsc::Receiver<Info>,
    ) {
        (&mut self.view, &mut self.socket, &mut self.info_rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Counter {
        count: i64,
    }

    #[async_trait]
    impl LiveView for Counter {
        async fn mount(&mut self, params: &Value, _s: &mut Socket) {
            // Async mount receives per-instance params (H22/H24).
            self.count = params.get("start").and_then(Value::as_i64).unwrap_or(0);
        }
        async fn handle_event(
            &mut self,
            event: &str,
            payload: &Value,
            s: &mut Socket,
        ) -> EventResult {
            match event {
                "inc" => self.count += payload.get("by").and_then(Value::as_i64).unwrap_or(1),
                "dec" => self.count -= 1,
                "goto" => s.redirect("/done"),
                _ => return EventResult::Unhandled,
            }
            EventResult::Handled
        }
        fn render(&self) -> String {
            format!(r#"<span id="count">{}</span>"#, self.count)
        }
    }

    #[tokio::test]
    async fn mount_then_events_update_render() {
        let mut session = LiveSession::new(
            Box::new(Counter::default()),
            PubSub::new(),
            Session::empty(),
        );
        assert!(session.mount(&Value::Null).await.contains(">0<"));
        let (res, r) = session.handle_event("inc", &Value::Null).await;
        assert_eq!(res, EventResult::Handled);
        assert!(r.contains(">1<"));
        let (_, r) = session
            .handle_event("inc", &serde_json::json!({"by": 5}))
            .await;
        assert!(r.contains(">6<"));
        let (_, r) = session.handle_event("dec", &Value::Null).await;
        assert!(r.contains(">5<"));
    }

    #[tokio::test]
    async fn async_mount_receives_params() {
        let mut session = LiveSession::new(
            Box::new(Counter::default()),
            PubSub::new(),
            Session::empty(),
        );
        let r = session.mount(&serde_json::json!({"start": 41})).await;
        assert!(r.contains(">41<"));
    }

    #[tokio::test]
    async fn rush_value_payload_reaches_the_handler() {
        // The client collects `rush-value-*` attributes into the payload; the view
        // reads them like any other payload field.
        let mut session = LiveSession::new(
            Box::new(Counter::default()),
            PubSub::new(),
            Session::empty(),
        );
        session.mount(&Value::Null).await;
        // What the client sends for `<button rush-click="inc" rush-value-by="7">`.
        let (res, r) = session
            .handle_event("inc", &serde_json::json!({"by": 7}))
            .await;
        assert_eq!(res, EventResult::Handled);
        assert!(r.contains(">7<"));
    }

    #[tokio::test]
    async fn unknown_event_is_flagged_unhandled() {
        let mut session = LiveSession::new(
            Box::new(Counter::default()),
            PubSub::new(),
            Session::empty(),
        );
        session.mount(&Value::Null).await;
        let (res, r) = session.handle_event("nonsense", &Value::Null).await;
        // No longer swallowed in silence: the fall-through is observable, so the
        // connection loop can warn (prod) or push a dev error frame.
        assert_eq!(res, EventResult::Unhandled);
        assert!(r.contains(">0<"));
    }

    // A chat-style view: it renders only the (stream) container shell and pushes new
    // lines as stream ops, holding no message list itself — the O(1)-per-message path.
    #[derive(Default)]
    struct Chat {
        seq: i64,
    }

    #[async_trait]
    impl LiveView for Chat {
        async fn handle_event(&mut self, event: &str, p: &Value, s: &mut Socket) -> EventResult {
            if event == "say" {
                self.seq += 1;
                let body =
                    onrush_view::escape_html(p.get("body").and_then(Value::as_str).unwrap_or(""));
                s.stream_append(
                    "log",
                    &format!("m-{}", self.seq),
                    format!("<li id=\"m-{}\">{}</li>", self.seq, body),
                );
                return EventResult::Handled;
            }
            EventResult::Unhandled
        }
        fn render(&self) -> String {
            // The container never changes — only stream ops mutate its children.
            r#"<ul id="log" rush-stream></ul>"#.to_string()
        }
    }

    #[tokio::test]
    async fn stream_view_queues_ops_and_keeps_render_stable() {
        let mut session =
            LiveSession::new(Box::new(Chat::default()), PubSub::new(), Session::empty());
        let shell = session.mount(&Value::Null).await;
        assert!(shell.contains("rush-stream"));

        let (res, render) = session
            .handle_event("say", &serde_json::json!({"body": "hi"}))
            .await;
        assert_eq!(res, EventResult::Handled);
        // The render is unchanged (so the server skips the Render frame)…
        assert_eq!(render, shell);
        // …and the new line rode a stream op instead.
        let ops = session.take_stream_ops();
        assert_eq!(ops.len(), 1);
        match &ops[0] {
            crate::protocol::StreamOp::Insert {
                container,
                id,
                html,
                at,
            } => {
                assert_eq!(container, "log");
                assert_eq!(id, "m-1");
                assert!(html.contains("hi"));
                assert_eq!(*at, crate::protocol::StreamAt::End);
            }
            other => panic!("expected an insert, got {other:?}"),
        }
        // Escaping still applies to streamed HTML (the XSS boundary holds off the
        // full-render path too).
        let (_, _) = session
            .handle_event("say", &serde_json::json!({"body": "<script>"}))
            .await;
        let ops = session.take_stream_ops();
        assert!(ops.iter().any(|o| matches!(o, crate::protocol::StreamOp::Insert { html, .. } if html.contains("&lt;script&gt;"))));
    }

    // A view that interpolates user-controlled text must escape it: `render` returns a
    // raw `String`, so the view passes the value through `escape_html` before
    // interpolating. This is the XSS regression guard for #18, the broadcast boundary
    // the migration eval flagged as highest-risk.
    #[derive(Default)]
    struct Echo {
        text: String,
    }

    #[async_trait]
    impl LiveView for Echo {
        async fn handle_event(
            &mut self,
            event: &str,
            payload: &Value,
            _s: &mut Socket,
        ) -> EventResult {
            if event == "set" {
                self.text = payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                return EventResult::Handled;
            }
            EventResult::Unhandled
        }
        fn render(&self) -> String {
            format!("<div>{}</div>", onrush_view::escape_html(&self.text))
        }
    }

    #[tokio::test]
    async fn user_text_is_escaped_by_default() {
        let mut session =
            LiveSession::new(Box::new(Echo::default()), PubSub::new(), Session::empty());
        let (_, html) = session
            .handle_event(
                "set",
                &serde_json::json!({ "text": "<img src=x onerror=alert(1)>" }),
            )
            .await;
        // The attacker's tag is escaped, not injected as live markup.
        assert!(html.contains("&lt;img"), "{html}");
        assert!(!html.contains("<img"), "{html}");
    }

    #[tokio::test]
    async fn redirect_is_captured() {
        let mut session = LiveSession::new(
            Box::new(Counter::default()),
            PubSub::new(),
            Session::empty(),
        );
        session.mount(&Value::Null).await;
        assert!(session.take_redirect().is_none());
        session.handle_event("goto", &Value::Null).await;
        assert_eq!(session.take_redirect(), Some("/done".to_string()));
    }
    // ---- coalescing: a view that was busy sees one notice per resource, not one per write ----

    use onrush_orm::changes::{BulkOp, ChangeKind, ChangeNotice, topic_resource};
    use std::sync::{Arc, Mutex};

    use onrush_orm::toasty;

    #[derive(Clone, toasty::Model, onrush_orm::Resource)]
    struct Item {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        title: String,
    }

    /// Records every change notice `handle_info` received (shared, so the test can read it).
    struct Probe {
        notices: Arc<Mutex<Vec<ChangeNotice>>>,
        others: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl LiveView for Probe {
        async fn mount(&mut self, _p: &Value, socket: &mut Socket) {
            assert!(socket.subscribe_changes::<Item>());
            socket.subscribe("room:1");
        }
        async fn handle_info(&mut self, topic: &str, message: &[u8], _s: &mut Socket) {
            match ChangeNotice::decode(message) {
                Some(n) if topic.starts_with("rush:changed:") => {
                    self.notices.lock().unwrap().push(n)
                }
                _ => *self.others.lock().unwrap() += 1,
            }
        }
        fn render(&self) -> String {
            String::new()
        }
    }

    type Seen = Arc<Mutex<Vec<ChangeNotice>>>;

    fn probe(ps: &PubSub) -> (LiveSession, Seen, Arc<Mutex<usize>>) {
        let notices = Arc::new(Mutex::new(Vec::new()));
        let others = Arc::new(Mutex::new(0));
        let view = Probe {
            notices: notices.clone(),
            others: others.clone(),
        };
        (
            LiveSession::new(Box::new(view), ps.clone(), Session::empty()),
            notices,
            others,
        )
    }

    fn created(id: u128) -> ChangeNotice {
        let mut n = ChangeNotice::new("items", ChangeKind::Created);
        n.ids = vec![onrush_core::AnyId::Uuid(onrush_orm::uuid::Uuid::from_u128(
            id,
        ))];
        n.count = 1;
        n
    }

    /// Wait (bounded) until `n` messages are queued for the view: the forwarders are tasks.
    async fn queued(session: &LiveSession, n: usize) {
        for _ in 0..400 {
            if session.info_rx.len() >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("only {} of {n} messages queued", session.info_rx.len());
    }

    const WITHIN: std::time::Duration = std::time::Duration::from_secs(1);

    #[tokio::test]
    async fn a_burst_of_writes_while_the_view_is_busy_is_one_callback() {
        let ps = PubSub::new();
        let (mut session, notices, others) = probe(&ps);
        session.mount(&Value::Null).await;
        for i in 1..=50u128 {
            ps.broadcast(&topic_resource("items"), created(i).encode());
        }
        ps.broadcast("room:1", b"chat".to_vec());
        queued(&session, 51).await;
        session.next_info_within(WITHIN).await.expect("a delivery");
        // 50 notices -> 1 callback (ids unioned, count summed); the chat message is untouched.
        let seen = notices.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].ids.len(), 50);
        assert_eq!(seen[0].count, 50);
        assert_eq!(*others.lock().unwrap(), 1);
        assert!(session.try_next_info().await.is_none(), "nothing left over");
    }

    #[tokio::test]
    async fn a_view_that_keeps_up_still_sees_every_notice_alone() {
        let ps = PubSub::new();
        let (mut session, notices, _) = probe(&ps);
        session.mount(&Value::Null).await;
        for i in 1..=3u128 {
            ps.broadcast(&topic_resource("items"), created(i).encode());
            session.next_info_within(WITHIN).await.expect("a delivery");
            assert_eq!(
                notices.lock().unwrap().len(),
                i as usize,
                "no window, no latency"
            );
        }
    }

    #[tokio::test]
    async fn a_shed_burst_still_ends_in_a_resync_after_coalescing() {
        // More notices than the queue holds: the forwarder sheds the overflow and owes the view
        // a resync, which must still arrive after the coalesced batch has been delivered.
        let ps = PubSub::with_capacity(1024);
        let (mut session, notices, _) = probe(&ps);
        session.mount(&Value::Null).await;
        for i in 1..=(INFO_CHANNEL_BOUND as u128 + 40) {
            ps.broadcast(&topic_resource("items"), created(i).encode());
        }
        queued(&session, INFO_CHANNEL_BOUND).await;
        let mut deliveries = 0;
        while deliveries < 4
            && session
                .next_info_within(std::time::Duration::from_millis(300))
                .await
                .is_some()
        {
            deliveries += 1;
        }
        let seen = notices.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|n| n.kind == ChangeKind::Bulk(BulkOp::Mixed) && n.count == 0),
            "a shed burst must still be owed a resync: {} deliveries, {seen:?}",
            seen.len()
        );
        assert!(
            seen.len() <= 4,
            "coalesced, not one per write: {}",
            seen.len()
        );
    }
}
