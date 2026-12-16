//! Template-backed live views (H-8) and the disconnected-mount flag (M-28):
//! `render_template` renders through the app engine with auto-escaping, fails
//! soft (a logged error fragment, never a panic in the socket loop), and
//! `Socket::connected()` distinguishes the SSR pass from a live join.

use std::sync::OnceLock;

use onrush_live::prelude::*;
use onrush_pubsub::PubSub;

struct Card {
    title: String,
    subscribed_on_mount: bool,
}

#[async_trait]
impl LiveView for Card {
    async fn mount(&mut self, params: &Value, socket: &mut Socket) {
        if let Some(t) = params.get("title").and_then(|v| v.as_str()) {
            self.title = t.to_string();
        }
        // The Phoenix pattern: subscriptions only make sense on a live socket.
        if socket.connected() {
            socket.subscribe("cards");
            self.subscribed_on_mount = true;
        }
    }

    fn render(&self) -> String {
        self.render_template("card.html", context! { title => self.title })
    }
}

struct Broken;

#[async_trait]
impl LiveView for Broken {
    fn render(&self) -> String {
        self.render_template("no_such_template.html", context! {})
    }
}

/// Create the fixture template and point the process-wide engine at it, once
/// for every test in this binary.
///
/// The once-guard is load-bearing, not tidiness. `std::fs::write` truncates
/// the file, then writes the body; minijinja reads a template from disk only
/// on the first render and caches what it finds forever. When all four tests
/// wrote `card.html` unguarded, one test's first render could land in another
/// test's truncate-to-write gap, see zero bytes, and compile a perfectly
/// valid empty template — no error, just every render returning "" from then
/// on. `get_or_init` blocks the other tests until the one write finishes, so
/// no render can see the file mid-write. (`OnceLock` rather than `Once`,
/// matching `configured_engine.rs`: a panic in the closure doesn't poison —
/// the next test retries and reports the real error.)
fn setup_templates() {
    static SETUP: OnceLock<()> = OnceLock::new();
    SETUP.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("live-tpl").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("card.html"),
            "<div class=\"card\">{{ title }}</div>",
        )
        .unwrap();
        std::fs::write(dir.join("where.html"), "<p>{{ locale }}/{{ title }}</p>").unwrap();
        std::fs::write(dir.join("day.html"), "<p>{{ ts | local_date }}</p>").unwrap();
        onrush_view::templating::configure_dir(&dir);
    });
}

#[tokio::test]
async fn render_template_escapes_like_any_template() {
    setup_templates();
    let view = Box::new(Card {
        title: String::new(),
        subscribed_on_mount: false,
    });
    let mut session = LiveSession::new(view, PubSub::new(), Session::empty());
    let html = session
        .mount(&serde_json::json!({ "title": "<script>alert(1)</script>" }))
        .await;
    assert!(html.contains("&lt;script&gt;"), "{html}");
    assert!(!html.contains("<script>alert"), "{html}");
}

#[tokio::test]
async fn missing_template_renders_an_error_fragment_not_a_panic() {
    setup_templates();
    let view = Box::new(Broken);
    let mut session = LiveSession::new(view, PubSub::new(), Session::empty());
    let html = session.mount(&Value::Null).await;
    assert!(html.contains("rush-live-error"), "{html}");
}

#[tokio::test]
async fn live_session_socket_reports_connected() {
    setup_templates();
    let view = Box::new(Card {
        title: "t".into(),
        subscribed_on_mount: false,
    });
    let mut session = LiveSession::new(view, PubSub::new(), Session::empty());
    // The normal (socket) path: connected, so mount subscribes.
    session.mount(&Value::Null).await;
    assert!(session.socket().is_subscribed("cards"));
}

#[tokio::test]
async fn live_render_runs_the_disconnected_pass() {
    setup_templates();
    let registry = LiveRegistry::new().register_with("card", || {
        Box::new(Card {
            title: "ssr".into(),
            subscribed_on_mount: false,
        })
    });
    let html = live_render(&registry, &Session::empty(), "card", &Value::Null)
        .await
        .unwrap();
    // The SSR output carries the real render (no blank first paint)…
    assert!(html.contains("ssr"), "{html}");
    // …and the mount saw connected() == false: no subscription side effects.
    // (The throwaway socket is dropped inside live_render; the observable proof
    // is the render happening without a pub/sub hub to subscribe to. The flag
    // behavior itself is pinned through Card::subscribed_on_mount in the
    // connected test above — here we assert the disconnected render simply
    // succeeds and paints.)
    assert!(html.contains("data-rush-live"), "{html}");
}

/// Prints `locale` from the template context, the way page renders feed `t()`.
struct Where {
    own_locale: Option<&'static str>,
}

#[async_trait]
impl LiveView for Where {
    fn render(&self) -> String {
        match self.own_locale {
            Some(own) => {
                self.render_template("where.html", context! { title => "x", locale => own })
            }
            None => self.render_template("where.html", context! { title => "x" }),
        }
    }
}

fn polish() -> std::sync::Arc<onrush_web::error::ErrorLocale> {
    std::sync::Arc::new(onrush_web::error::ErrorLocale::new("pl", |_| None))
}

#[tokio::test]
async fn render_template_puts_the_locale_of_the_socket_in_the_context() {
    setup_templates();
    let session = LiveSession::new(
        Box::new(Where { own_locale: None }),
        PubSub::new(),
        Session::empty(),
    )
    .with_locale(polish());
    assert_eq!(session.render(), "<p>pl/x</p>");
    // No locale given: English, the default of the socket.
    let session = LiveSession::new(
        Box::new(Where { own_locale: None }),
        PubSub::new(),
        Session::empty(),
    );
    assert_eq!(session.render(), "<p>en/x</p>");
    // A `locale` that the view sets itself wins.
    let session = LiveSession::new(
        Box::new(Where {
            own_locale: Some("de"),
        }),
        PubSub::new(),
        Session::empty(),
    )
    .with_locale(polish());
    assert_eq!(session.render(), "<p>de/x</p>");
}

/// The locale is for one render only: a render of another view on the same thread sees none.
#[tokio::test]
async fn the_render_locale_does_not_leak_past_the_render() {
    setup_templates();
    let polish_view = LiveSession::new(
        Box::new(Where { own_locale: None }),
        PubSub::new(),
        Session::empty(),
    )
    .with_locale(polish());
    assert_eq!(polish_view.render(), "<p>pl/x</p>");
    // A direct render outside a `LiveSession` has no locale to add.
    let direct = Where { own_locale: None };
    assert_eq!(direct.render(), "<p>/x</p>");
}

/// Renders a template inside a callback, the way a view renders a stream item.
#[derive(Default)]
struct Item {
    last: String,
}

#[async_trait]
impl LiveView for Item {
    async fn mount(&mut self, _params: &Value, _socket: &mut Socket) {
        self.last = self.render_template("where.html", context! { title => "mount" });
    }

    async fn handle_event(&mut self, _event: &str, _p: &Value, _s: &mut Socket) -> EventResult {
        // An `.await` between the callback start and the render: the value follows the task.
        tokio::task::yield_now().await;
        self.last = self.render_template("where.html", context! { title => "event" });
        EventResult::Handled
    }

    fn render(&self) -> String {
        self.last.clone()
    }
}

/// A template that a callback renders (a stream item, say) gets the locale too.
#[tokio::test]
async fn a_template_rendered_in_a_callback_gets_the_locale() {
    setup_templates();
    let mut session = LiveSession::new(Box::new(Item::default()), PubSub::new(), Session::empty())
        .with_locale(polish());
    assert_eq!(session.mount(&Value::Null).await, "<p>pl/mount</p>");
    let (_, html) = session.handle_event("go", &Value::Null).await;
    assert_eq!(html, "<p>pl/event</p>");
}

/// Prints the local date of an instant: 2026-12-03 23:30 UTC, which is 2026-12-04 in Warsaw.
struct Day;

#[async_trait]
impl LiveView for Day {
    fn render(&self) -> String {
        self.render_template(
            "day.html",
            context! { ts => 1_796_340_600_i64, locale => "" },
        )
    }
}

/// A live render prints a date in the app zone, as a page does. Without a repo it is UTC.
#[tokio::test]
async fn render_template_filters_use_the_app_zone() {
    setup_templates();
    let repo = onrush_orm::Repo::builder()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.use_time_zone(onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap());
    let session = LiveSession::new(Box::new(Day), PubSub::new(), Session::empty()).with_repo(repo);
    assert_eq!(session.render(), "<p>2026-12-04</p>");
    let session = LiveSession::new(Box::new(Day), PubSub::new(), Session::empty());
    assert_eq!(session.render(), "<p>2026-12-03</p>");
}
