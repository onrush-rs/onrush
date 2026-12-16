//! The **dev mailbox**: rush's answer to Phoenix's `/dev/mailbox`.
//!
//! Two halves live here:
//!
//! - [`MailboxAdapter`] — a transport *wrapper*: it delivers every email through
//!   whatever adapter it wraps (so the dev logger still logs, a real transport
//!   still sends) and additionally **retains the last N messages** (default
//!   [`MailboxAdapter::DEFAULT_CAPACITY`]) in a shared ring buffer. Always
//!   available, whatever features are enabled.
//! - [`MailboxAdapter::routes`] *(the default-on `mailbox` cargo feature)* — the
//!   browser pages over that buffer: an index of everything the app sent, a detail
//!   page rendering each message (HTML bodies sandboxed in an `<iframe srcdoc
//!   sandbox>`), and a clear action. **Dev-gated**: outside development every
//!   route answers `404`.
//!
//! In development you usually want *both* the logger behavior and the mailbox,
//! which is exactly what wrapping gives you:
//!
//! ```
//! use onrush_mailer::{Email, LoggerAdapter, Mailer, MailboxAdapter};
//!
//! # async fn run() -> onrush_core::Result<()> {
//! let mailbox = MailboxAdapter::new(LoggerAdapter::new());
//! let mailer = Mailer::new(mailbox.clone()).with_default_from("app@example.com");
//!
//! mailer.deliver(Email::new().to("u@x.com").subject("Hi").text("hello")).await?;
//!
//! assert_eq!(mailbox.len(), 1); // logged by the inner adapter *and* retained
//! # Ok(())
//! # }
//! ```

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use jiff::Timestamp;
use onrush_core::Result;

use crate::email::Email;
use crate::mailer::MailerAdapter;

/// One retained message: the [`Email`] plus when it went out and a stable id the
/// detail page links to. Ids increase monotonically and survive ring-buffer
/// eviction (clearing the mailbox does not reuse them either), so a bookmarked
/// detail URL never silently shows a *different* message.
#[derive(Debug, Clone)]
pub struct MailboxEntry {
    /// A process-unique, monotonically increasing id.
    pub id: u64,
    /// When the mailbox saw the (successful) delivery.
    pub received_at: Timestamp,
    /// The message itself.
    pub email: Email,
}

/// How the dev mailbox pages print a received instant: `2023-11-14 22:13:20 UTC`.
#[cfg(any(feature = "mailbox", test))]
fn received_label(at: Timestamp) -> String {
    at.strftime("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// A deliver-through, retaining wrapper around any [`MailerAdapter`].
///
/// Every email is first handed to the wrapped adapter; on success a copy is kept
/// in a fixed-capacity ring buffer (oldest evicted first). Clones share the same
/// buffer, so keep one handle for the [`Mailer`](crate::Mailer) and one for the
/// dev pages / your assertions.
///
/// A delivery the inner adapter *rejects* is **not** retained — the mailbox shows
/// what was actually sent, and the error propagates to the caller unchanged.
#[derive(Clone)]
pub struct MailboxAdapter {
    inner: Arc<dyn MailerAdapter>,
    store: Arc<Mutex<Store>>,
}

struct Store {
    entries: VecDeque<MailboxEntry>,
    capacity: usize,
    next_id: u64,
}

impl MailboxAdapter {
    /// How many messages are retained unless [`with_capacity`](Self::with_capacity)
    /// says otherwise.
    pub const DEFAULT_CAPACITY: usize = 50;

    /// Wrap `inner`, retaining the last [`DEFAULT_CAPACITY`](Self::DEFAULT_CAPACITY)
    /// delivered emails.
    pub fn new(inner: impl MailerAdapter) -> Self {
        Self::from_arc(Arc::new(inner))
    }

    /// Wrap an already-`Arc`'d adapter (mirrors [`Mailer::from_arc`](crate::Mailer::from_arc)).
    pub fn from_arc(inner: Arc<dyn MailerAdapter>) -> Self {
        MailboxAdapter {
            inner,
            store: Arc::new(Mutex::new(Store {
                entries: VecDeque::new(),
                capacity: Self::DEFAULT_CAPACITY,
                next_id: 1,
            })),
        }
    }

    /// Retain the last `capacity` messages instead of the default. A capacity of
    /// `0` is clamped to `1` — a mailbox that can never show anything is only a
    /// way to lose an afternoon.
    pub fn with_capacity(self, capacity: usize) -> Self {
        {
            let mut store = self.lock();
            store.capacity = capacity.max(1);
            while store.entries.len() > store.capacity {
                store.entries.pop_front();
            }
        }
        self
    }

    /// The configured retention cap.
    pub fn capacity(&self) -> usize {
        self.lock().capacity
    }

    /// The wrapped adapter's [`name`](MailerAdapter::name) (e.g. `"logger"`).
    pub fn inner_name(&self) -> &'static str {
        self.inner.name()
    }

    /// A snapshot of the retained entries, **oldest first** (the dev pages reverse
    /// this for their newest-first listing).
    pub fn entries(&self) -> Vec<MailboxEntry> {
        self.lock().entries.iter().cloned().collect()
    }

    /// The retained entry with this id, if it hasn't been evicted or cleared.
    pub fn entry(&self, id: u64) -> Option<MailboxEntry> {
        self.lock().entries.iter().find(|e| e.id == id).cloned()
    }

    /// The most recently retained entry, if any.
    pub fn last(&self) -> Option<MailboxEntry> {
        self.lock().entries.back().cloned()
    }

    /// How many messages are currently retained (at most [`capacity`](Self::capacity)).
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether the mailbox is empty.
    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// Forget every retained message. Ids are not reused.
    pub fn clear(&self) {
        self.lock().entries.clear();
    }

    /// Lock the store, recovering from a poisoned mutex the same way
    /// [`MemoryAdapter`](crate::MemoryAdapter) does — a panic elsewhere shouldn't
    /// take the dev mailbox down with it.
    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for MailboxAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailboxAdapter")
            .field("inner", &self.inner.name())
            .field("retained", &self.len())
            .field("capacity", &self.capacity())
            .finish()
    }
}

#[async_trait]
impl MailerAdapter for MailboxAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        // Deliver through first: the mailbox lists what was sent, so a transport
        // rejection (propagated unchanged) must not leave a phantom entry behind.
        self.inner.deliver(email).await?;

        let mut store = self.lock();
        let id = store.next_id;
        store.next_id += 1;
        store.entries.push_back(MailboxEntry {
            id,
            received_at: Timestamp::now(),
            email: email.clone(),
        });
        while store.entries.len() > store.capacity {
            store.entries.pop_front();
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "mailbox"
    }
}

// ---------------------------------------------------------------------------
// The dev pages (the `mailbox` cargo feature)
// ---------------------------------------------------------------------------

#[cfg(feature = "mailbox")]
mod ui {
    use std::sync::OnceLock;

    use axum::Router;
    use axum::extract::{Path, State};
    use axum::http::header;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use onrush_core::{Error, Result};
    use onrush_view::minijinja::{Environment, Value, context};
    use onrush_web::AppState;
    use onrush_web::response::redirect;

    use super::{MailboxAdapter, MailboxEntry, received_label};
    use crate::email::Mailbox;

    impl MailboxAdapter {
        /// Mount the dev-mailbox pages at `path` (e.g. `"/dev/mailbox"`), mirroring
        /// `IntrospectServer::routes` (onrush-introspect) in shape: it returns a `Router<AppState>` to
        /// `.merge(...)` into the app and records its routes in the
        /// [`onrush_web::routes`](onrush_web::routes!) registry so `rush routes` lists them.
        ///
        /// Three routes are mounted:
        ///
        /// - `GET {path}` — the index, newest first: time, from, to, subject.
        /// - `GET {path}/{id}` — one message: headers, the text body (escaped), and
        ///   the HTML body sandboxed in an `<iframe srcdoc sandbox>` — the raw HTML is
        ///   never injected into the page's own DOM.
        /// - `POST {path}/clear` — forget every retained message, then redirect back.
        ///
        /// **Dev-gated**: outside development every route answers `404 Not Found`
        /// (there is deliberately no production override — sent mail is exactly the
        /// kind of data a stray dev tool shouldn't expose). Mount it **outside the
        /// browser pipeline**, next to the introspection MCP server: the pages carry
        /// no session, so the clear POST is CSRF-exempt by construction — acceptable
        /// because it is dev-only and the only thing it can destroy is the buffer
        /// itself.
        ///
        /// ```no_run
        /// # use axum::Router;
        /// # use onrush_web::AppState;
        /// use onrush_mailer::{LoggerAdapter, Mailer, MailboxAdapter};
        ///
        /// let mailbox = MailboxAdapter::new(LoggerAdapter::new());
        /// let mailer = Mailer::new(mailbox.clone()).with_default_from("app@example.com");
        /// let dev_pages: Router<AppState> = mailbox.routes("/dev/mailbox");
        /// ```
        pub fn routes(&self, path: &str) -> Router<AppState> {
            // `base` is what links/sub-routes are built from; mounting at the root
            // ("/") leaves it empty, which still formats into valid sub-paths.
            let base = path.trim_end_matches('/').to_string();
            let index_path = if base.is_empty() {
                "/".to_string()
            } else {
                base.clone()
            };
            let detail_path = format!("{base}/{{id}}");
            let clear_path = format!("{base}/clear");

            onrush_web::routes::register(
                "GET",
                &index_path,
                "mailbox",
                "Dev mailbox — sent emails (dev only)",
            );
            onrush_web::routes::register(
                "GET",
                &detail_path,
                "mailbox",
                "Dev mailbox — message detail (dev only)",
            );
            onrush_web::routes::register(
                "POST",
                &clear_path,
                "mailbox",
                "Dev mailbox — clear retained messages (dev only)",
            );

            let on_index = {
                let mailbox = self.clone();
                let base = base.clone();
                move |_: onrush_web::dev_hosts::AllowedDevRequest, state: State<AppState>| {
                    let mailbox = mailbox.clone();
                    let base = base.clone();
                    async move { index(state, mailbox, base).await }
                }
            };
            let on_detail = {
                let mailbox = self.clone();
                let base = base.clone();
                move |_: onrush_web::dev_hosts::AllowedDevRequest,
                      state: State<AppState>,
                      id: Path<String>| {
                    let mailbox = mailbox.clone();
                    let base = base.clone();
                    async move { detail(state, id, mailbox, base).await }
                }
            };
            let on_clear = {
                let mailbox = self.clone();
                move |_: onrush_web::dev_hosts::AllowedDevRequest, state: State<AppState>| {
                    let mailbox = mailbox.clone();
                    let index_path = index_path.clone();
                    async move { clear(state, mailbox, index_path).await }
                }
            };

            // Static segments win over captures in axum, so `/clear` never shadows
            // an `{id}` (ids are numeric anyway).
            Router::new()
                .route(
                    if base.is_empty() { "/" } else { base.as_str() },
                    get(on_index),
                )
                .route(&clear_path, post(on_clear))
                .route(&detail_path, get(on_detail))
        }
    }

    /// The whole feature hides behind this: outside development every route is a
    /// plain `404` (not `403` — the mailbox shouldn't even reveal that it exists).
    fn dev_gate(state: &AppState) -> Result<()> {
        if state.is_dev() {
            Ok(())
        } else {
            Err(Error::not_found("not found"))
        }
    }

    /// `GET {path}` — every retained message, newest first.
    async fn index(
        State(state): State<AppState>,
        mailbox: MailboxAdapter,
        base: String,
    ) -> Result<Response> {
        dev_gate(&state)?;
        let entries = mailbox.entries();
        // Newest first; build each row's display strings in Rust, the template just
        // lays them out (and auto-escapes them).
        let rows: Vec<Value> = entries
            .iter()
            .rev()
            .map(|entry| {
                context! {
                    received => received_label(entry.received_at),
                    from => sender_of(entry),
                    to => join_addresses(&entry.email.to),
                    subject => subject_of(entry),
                    href => format!("{base}/{}", entry.id),
                }
            })
            .collect();
        Ok(render_page(
            "mailbox:index",
            context! {
                title => "Dev mailbox",
                css => mailbox_css(),
                count => entries.len(),
                capacity => mailbox.capacity(),
                adapter => mailbox.inner_name(),
                base => base,
                entries => rows,
            },
        ))
    }

    /// `GET {path}/{id}` — one message: headers, then the bodies.
    async fn detail(
        State(state): State<AppState>,
        Path(id): Path<String>,
        mailbox: MailboxAdapter,
        base: String,
    ) -> Result<Response> {
        dev_gate(&state)?;
        let entry = id
            .parse::<u64>()
            .ok()
            .and_then(|id| mailbox.entry(id))
            .ok_or_else(|| {
                Error::not_found("no such message — it may have been evicted or cleared")
            })?;
        let email = &entry.email;
        let index_href = if base.is_empty() { "/" } else { base.as_str() };

        // Build the header rows in Rust (which ones to show is logic, not layout).
        let mut headers: Vec<Value> = vec![
            context! { label => "Received", value => received_label(entry.received_at) },
            context! { label => "From", value => sender_of(&entry) },
            context! { label => "To", value => join_addresses(&email.to) },
        ];
        if !email.cc.is_empty() {
            headers.push(context! { label => "Cc", value => join_addresses(&email.cc) });
        }
        if !email.bcc.is_empty() {
            headers.push(context! { label => "Bcc", value => join_addresses(&email.bcc) });
        }
        if let Some(reply_to) = &email.reply_to {
            headers.push(context! { label => "Reply-To", value => reply_to.to_string() });
        }
        for (name, value) in &email.headers {
            headers.push(context! { label => name, value => value });
        }

        // The HTML body is *content*, not markup for this page: it goes into the
        // `srcdoc` attribute of a fully sandboxed iframe (`sandbox` with no token list
        // = no scripts/forms/same-origin), and minijinja attribute-escapes the value,
        // so a hostile email can't script against the dev origin. The text body is
        // likewise escaped, so markup in it renders as text.
        Ok(render_page(
            "mailbox:detail",
            context! {
                title => format!("Dev mailbox — {}", subject_of(&entry)),
                css => mailbox_css(),
                index_href => index_href,
                subject => subject_of(&entry),
                headers => headers,
                text_body => email.text_body.as_deref(),
                html_body => email.html_body.as_deref(),
                no_body => email.text_body.is_none() && email.html_body.is_none(),
            },
        ))
    }

    /// `POST {path}/clear` — drop everything, bounce back to the index.
    ///
    /// Mounted outside the browser pipeline (like the introspection MCP endpoint),
    /// so no CSRF token exists to check: the action is deliberately CSRF-exempt.
    /// It is a POST (no prefetcher/crawler can trigger it), dev-gated, and the only
    /// state it touches is the in-memory buffer itself.
    async fn clear(
        State(state): State<AppState>,
        mailbox: MailboxAdapter,
        index_path: String,
    ) -> Result<Response> {
        dev_gate(&state)?;
        mailbox.clear();
        Ok(redirect(&index_path))
    }

    // --- rendering helpers ---------------------------------------------------

    /// Render a mailbox template with `ctx` to an HTML [`Response`]. A render failure
    /// degrades to a minimal page rather than panicking in a handler.
    fn render_page(name: &str, ctx: Value) -> Response {
        let html = onrush_view::templating::render_to_string(mailbox_env(), name, ctx)
            .unwrap_or_else(|e| {
                tracing::error!("dev mailbox template failed to render: {e}");
                "<!DOCTYPE html><title>Dev mailbox</title><h1>Render error</h1>".to_string()
            });
        ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
    }

    /// The framework's default stylesheet plus the mailbox-specific rules, combined
    /// into one trusted blob injected with `| safe`.
    fn mailbox_css() -> String {
        format!("{}\n{}", onrush_view::layout::DEFAULT_CSS, MAILBOX_CSS)
    }

    /// The self-contained [`Environment`] for the dev-mailbox pages (the shared chrome
    /// plus the index and detail templates), with forced escape-by-default.
    fn mailbox_env() -> &'static Environment<'static> {
        static ENV: OnceLock<Environment<'static>> = OnceLock::new();
        ENV.get_or_init(|| {
            let mut env = onrush_view::templating::base_environment();
            env.add_template("mailbox:base", MAILBOX_BASE)
                .expect("mailbox base template compiles");
            env.add_template("mailbox:index", MAILBOX_INDEX)
                .expect("mailbox index template compiles");
            env.add_template("mailbox:detail", MAILBOX_DETAIL)
                .expect("mailbox detail template compiles");
            env
        })
    }

    /// Shared page chrome the index/detail templates extend.
    const MAILBOX_BASE: &str = r#"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <title>{{ title }}</title>
    <style>{{ css | safe }}</style>
  </head>
  <body><main class="container">{% block content %}{% endblock %}</main></body>
</html>
"#;

    const MAILBOX_INDEX: &str = r#"{% extends "mailbox:base" %}
{% block content %}
<h1>Dev mailbox</h1>
<p class="mailbox-meta">{{ count }} message{{ "s" if count != 1 else "" }} retained (last {{ capacity }} kept), delivered through the “{{ adapter }}” adapter.</p>
{% if entries %}
<form action="{{ base }}/clear" method="post"><button type="submit">Clear mailbox</button></form>
<table>
  <thead><tr><th>Received</th><th>From</th><th>To</th><th>Subject</th></tr></thead>
  <tbody>
  {% for e in entries %}<tr><td>{{ e.received }}</td><td>{{ e.from }}</td><td>{{ e.to }}</td><td><a href="{{ e.href }}">{{ e.subject }}</a></td></tr>
  {% endfor %}
  </tbody>
</table>
{% else %}
<p>No emails yet — anything the app sends will show up here.</p>
{% endif %}
{% endblock %}
"#;

    const MAILBOX_DETAIL: &str = r#"{% extends "mailbox:base" %}
{% block content %}
<p><a href="{{ index_href }}">← Dev mailbox</a></p>
<h1>{{ subject }}</h1>
<table class="mailbox-headers">
{% for h in headers %}<tr><th>{{ h.label }}</th><td>{{ h.value }}</td></tr>
{% endfor %}
</table>
{% if text_body %}<h2>Text body</h2><pre class="mailbox-text">{{ text_body }}</pre>{% endif %}
{% if html_body %}<h2>HTML body</h2><iframe class="mailbox-html" sandbox srcdoc="{{ html_body }}" title="HTML body (sandboxed preview)"></iframe>{% endif %}
{% if no_body %}<p><em>(this message has no body)</em></p>{% endif %}
{% endblock %}
"#;

    const MAILBOX_CSS: &str = "\
.mailbox-meta { color: var(--muted); }\n\
.mailbox-headers th { width: 8rem; vertical-align: top; }\n\
.mailbox-text { background: #16161e; color: #e8e8f0; padding: 1rem; border-radius: 8px; overflow: auto; }\n\
.mailbox-html { width: 100%; min-height: 24rem; border: 1px solid var(--border); border-radius: 8px; background: #fff; }\n";

    fn subject_of(entry: &MailboxEntry) -> &str {
        if entry.email.subject.is_empty() {
            "(no subject)"
        } else {
            &entry.email.subject
        }
    }

    fn sender_of(entry: &MailboxEntry) -> String {
        entry
            .email
            .from
            .as_ref()
            .map(Mailbox::to_string)
            .unwrap_or_else(|| "—".to_string())
    }

    fn join_addresses(mailboxes: &[Mailbox]) -> String {
        if mailboxes.is_empty() {
            return "—".to_string();
        }
        mailboxes
            .iter()
            .map(Mailbox::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_received_label_at_fixed_instants() {
        for (secs, expected) in [
            (0, "1970-01-01 00:00:00 UTC"),
            (1_700_000_000, "2023-11-14 22:13:20 UTC"),
            (1_704_164_645, "2024-01-02 03:04:05 UTC"),
            (4_102_444_799, "2099-12-31 23:59:59 UTC"),
        ] {
            let at = Timestamp::new(secs, 999_999_999).unwrap();
            assert_eq!(received_label(at), expected, "received at {secs}");
        }
    }
    use crate::MemoryAdapter;
    use onrush_core::Error;

    fn email(subject: &str) -> Email {
        Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject(subject)
            .text("body")
    }

    /// An adapter that always refuses, to prove rejected mail is never retained.
    struct RefusingAdapter;

    #[async_trait]
    impl MailerAdapter for RefusingAdapter {
        async fn deliver(&self, _email: &Email) -> Result<()> {
            Err(Error::internal("transport said no"))
        }
        fn name(&self) -> &'static str {
            "refusing"
        }
    }

    #[tokio::test]
    async fn delivers_through_to_the_inner_adapter_and_retains() {
        let inner = MemoryAdapter::new();
        let mailbox = MailboxAdapter::new(inner.clone());

        mailbox.deliver(&email("Hi")).await.unwrap();

        // Both the wrapped adapter and the mailbox saw the message.
        assert_eq!(inner.len(), 1);
        assert_eq!(inner.last().unwrap().subject, "Hi");
        assert_eq!(mailbox.len(), 1);
        let entry = mailbox.last().unwrap();
        assert_eq!(entry.email.subject, "Hi");
        assert_eq!(entry.id, 1);
        assert_eq!(mailbox.name(), "mailbox");
        assert_eq!(mailbox.inner_name(), "memory");
    }

    #[tokio::test]
    async fn ring_buffer_caps_and_evicts_oldest_first() {
        let mailbox = MailboxAdapter::new(MemoryAdapter::new()).with_capacity(3);
        assert_eq!(mailbox.capacity(), 3);

        for n in 0..5 {
            mailbox.deliver(&email(&format!("n{n}"))).await.unwrap();
        }

        // Only the newest 3 survive, oldest-first order preserved…
        let subjects: Vec<String> = mailbox
            .entries()
            .iter()
            .map(|e| e.email.subject.clone())
            .collect();
        assert_eq!(subjects, ["n2", "n3", "n4"]);
        // …and ids keep counting across evictions (n2 was the third delivery).
        let ids: Vec<u64> = mailbox.entries().iter().map(|e| e.id).collect();
        assert_eq!(ids, [3, 4, 5]);
        // The evicted entries are gone; the survivors are reachable by id.
        assert!(mailbox.entry(1).is_none());
        assert_eq!(mailbox.entry(4).unwrap().email.subject, "n3");
    }

    #[tokio::test]
    async fn rejected_deliveries_propagate_and_are_not_retained() {
        let mailbox = MailboxAdapter::new(RefusingAdapter);
        let err = mailbox.deliver(&email("Hi")).await.unwrap_err();
        assert!(format!("{err}").contains("transport said no"), "got: {err}");
        assert!(mailbox.is_empty(), "a rejected email must not be retained");
    }

    #[tokio::test]
    async fn clear_empties_without_reusing_ids() {
        let mailbox = MailboxAdapter::new(MemoryAdapter::new());
        mailbox.deliver(&email("one")).await.unwrap();
        mailbox.deliver(&email("two")).await.unwrap();
        assert_eq!(mailbox.len(), 2);

        mailbox.clear();
        assert!(mailbox.is_empty());

        mailbox.deliver(&email("three")).await.unwrap();
        assert_eq!(mailbox.last().unwrap().id, 3, "ids continue after clear");
    }

    #[tokio::test]
    async fn clones_share_the_buffer_and_zero_capacity_is_clamped() {
        let mailbox = MailboxAdapter::new(MemoryAdapter::new()).with_capacity(0);
        assert_eq!(mailbox.capacity(), 1, "0 clamps to 1");

        let other = mailbox.clone();
        mailbox.deliver(&email("first")).await.unwrap();
        mailbox.deliver(&email("second")).await.unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other.last().unwrap().email.subject, "second");

        // Shrinking an already-full mailbox drops the oldest entries immediately.
        let shrunk = MailboxAdapter::new(MemoryAdapter::new());
        shrunk.deliver(&email("a")).await.unwrap();
        shrunk.deliver(&email("b")).await.unwrap();
        shrunk.deliver(&email("c")).await.unwrap();
        let shrunk = shrunk.with_capacity(2);
        let subjects: Vec<String> = shrunk
            .entries()
            .iter()
            .map(|e| e.email.subject.clone())
            .collect();
        assert_eq!(subjects, ["b", "c"]);
    }

    #[test]
    fn debug_shows_inner_and_counts() {
        let mailbox = MailboxAdapter::new(MemoryAdapter::new());
        let dbg = format!("{mailbox:?}");
        assert!(dbg.contains("memory"), "got: {dbg}");
        assert!(dbg.contains("capacity"), "got: {dbg}");
    }
}
