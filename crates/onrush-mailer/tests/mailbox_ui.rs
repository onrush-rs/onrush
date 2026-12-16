//! The dev-mailbox pages, driven end-to-end through `onrush-test`'s browser-grade
//! [`TestClient`]: the index lists what the app sent (newest first), the detail
//! page renders bodies *safely* (text escaped, HTML sandboxed in an `iframe
//! srcdoc` — never injected into the page DOM), the clear action empties the
//! buffer, and outside development everything is a 404.

#![cfg(feature = "mailbox")]

use onrush_core::{Config, Environment};
use onrush_mailer::{Email, MailboxAdapter, Mailer, MemoryAdapter};
use onrush_test::TestClient;
use onrush_web::AppState;

/// An `AppState` in the given environment. `Config::for_test()` is the *test*
/// environment (not development), which is exactly what the gating tests need;
/// the page tests flip it to `Development`.
async fn state(environment: Environment) -> AppState {
    let mut config = Config::for_test();
    config.environment = environment;
    let repo = onrush_orm::Repo::builder()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    AppState::new(&config, repo, onrush_pubsub::PubSub::new())
}

/// A client over a freshly mounted mailbox, plus the adapter handle to feed it.
async fn client(environment: Environment) -> (TestClient, MailboxAdapter, Mailer) {
    let mailbox = MailboxAdapter::new(MemoryAdapter::new());
    let mailer = Mailer::new(mailbox.clone()).with_default_from(("My App", "app@example.com"));
    let router = mailbox.routes("/dev/mailbox");
    let client = TestClient::new(router, state(environment).await);
    (client, mailbox, mailer)
}

#[tokio::test]
async fn index_lists_sent_mail_newest_first() {
    let (client, _mailbox, mailer) = client(Environment::Development).await;

    mailer
        .deliver(
            Email::new()
                .to("first@example.com")
                .subject("First message")
                .text("one"),
        )
        .await
        .unwrap();
    mailer
        .deliver(
            Email::new()
                .to("second@example.com")
                .subject("Second message")
                .text("two"),
        )
        .await
        .unwrap();

    let resp = client
        .request("GET", "/dev/mailbox", &[("host", "localhost")], Vec::new())
        .await;
    resp.assert_ok()
        .assert_text_contains("Dev mailbox")
        .assert_text_contains("First message")
        .assert_text_contains("Second message")
        .assert_text_contains("first@example.com")
        .assert_text_contains("app@example.com"); // the default From shows too

    // Newest first: the second delivery is listed before the first.
    let body = resp.text();
    assert!(
        body.find("Second message").unwrap() < body.find("First message").unwrap(),
        "expected newest-first ordering, got:\n{body}"
    );
}

#[tokio::test]
async fn index_when_empty_explains_itself() {
    let (client, _mailbox, _mailer) = client(Environment::Development).await;
    client
        .request("GET", "/dev/mailbox", &[("host", "localhost")], Vec::new())
        .await
        .assert_ok()
        .assert_text_contains("No emails yet");
}

#[tokio::test]
async fn detail_shows_headers_and_escapes_the_text_body() {
    let (client, mailbox, mailer) = client(Environment::Development).await;

    mailer
        .deliver(
            Email::new()
                .to("ada@example.com")
                .cc("cc@example.com")
                .reply_to("replies@example.com")
                .header("X-Campaign", "welcome-42")
                .subject("Hello")
                .text("<b>not bold</b> — plain text is text"),
        )
        .await
        .unwrap();

    let id = mailbox.last().unwrap().id;
    let resp = client
        .request(
            "GET",
            &format!("/dev/mailbox/{id}"),
            &[("host", "localhost")],
            Vec::new(),
        )
        .await;
    resp.assert_ok()
        .assert_text_contains("Hello")
        .assert_text_contains("ada@example.com")
        .assert_text_contains("cc@example.com")
        .assert_text_contains("replies@example.com")
        // Custom headers are shown…
        .assert_text_contains("X-Campaign")
        .assert_text_contains("welcome-42")
        // …and the text body is escaped, not parsed as markup. (Assert the
        // engine-stable escaped opening tag; the raw-not-present check below confirms
        // it isn't live. minijinja escapes `/` numerically, so `&lt;/b&gt;` varies.)
        .assert_text_contains("&lt;b&gt;not bold");
    assert!(
        !resp.text().contains("<b>not bold</b>"),
        "text body leaked into the page unescaped:\n{}",
        resp.text()
    );
}

#[tokio::test]
async fn html_body_is_sandboxed_in_an_iframe_never_injected() {
    let (client, mailbox, mailer) = client(Environment::Development).await;

    let payload = r#"<script>alert('xss')</script><p onclick="evil()">Hi</p>"#;
    mailer
        .deliver(
            Email::new()
                .to("ada@example.com")
                .subject("Rich mail")
                .html(payload),
        )
        .await
        .unwrap();

    let id = mailbox.last().unwrap().id;
    let resp = client
        .request(
            "GET",
            &format!("/dev/mailbox/{id}"),
            &[("host", "localhost")],
            Vec::new(),
        )
        .await;
    resp.assert_ok();
    let body = resp.text();

    // The HTML body rides in a fully sandboxed iframe via srcdoc…
    let iframe_at = body
        .find("<iframe")
        .expect("an iframe renders the HTML body");
    let iframe_tag = &body[iframe_at..iframe_at + body[iframe_at..].find('>').unwrap()];
    assert!(iframe_tag.contains("sandbox"), "iframe tag: {iframe_tag}");
    assert!(iframe_tag.contains("srcdoc=\""), "iframe tag: {iframe_tag}");
    // …attribute-escaped, so the script tag is *content* of the attribute, not live
    // markup. (minijinja escapes `'` and `/` numerically — `&#x27;`, `&#x2f;` — so
    // assert on the engine-stable escaped opening tag, which only appears if escaped.)
    assert!(
        body.contains("&lt;script&gt;"),
        "expected the script payload escaped (not live) in srcdoc, got:\n{body}"
    );
    // …and the raw payload never reaches the page's own DOM.
    assert!(
        !body.contains("<script>alert"),
        "raw HTML body injected into the page:\n{body}"
    );
    assert!(
        !body.contains("<p onclick"),
        "raw HTML body injected into the page:\n{body}"
    );
}

#[tokio::test]
async fn unknown_evicted_or_garbage_ids_are_not_found() {
    let (client, _mailbox, mailer) = client(Environment::Development).await;
    mailer
        .deliver(Email::new().to("a@x.com").subject("Hi").text("hello"))
        .await
        .unwrap();

    client
        .request(
            "GET",
            "/dev/mailbox/999",
            &[("host", "localhost")],
            Vec::new(),
        )
        .await
        .assert_status(404);
    client
        .request(
            "GET",
            "/dev/mailbox/not-a-number",
            &[("host", "localhost")],
            Vec::new(),
        )
        .await
        .assert_status(404);
}

#[tokio::test]
async fn clear_empties_the_mailbox_and_redirects_back() {
    let (client, mailbox, mailer) = client(Environment::Development).await;
    mailer
        .deliver(Email::new().to("a@x.com").subject("Hi").text("hello"))
        .await
        .unwrap();
    assert_eq!(mailbox.len(), 1);

    // The mailbox mounts outside the browser pipeline (like the MCP endpoints), so
    // the POST carries browser provenance (Host + Origin), without a session CSRF token.
    let resp = client
        .request(
            "POST",
            "/dev/mailbox/clear",
            &[("host", "localhost"), ("origin", "http://localhost")],
            Vec::new(),
        )
        .await;
    resp.assert_redirect("/dev/mailbox");
    assert!(mailbox.is_empty(), "clear must empty the retained buffer");

    client
        .request("GET", "/dev/mailbox", &[("host", "localhost")], Vec::new())
        .await
        .assert_ok()
        .assert_text_contains("No emails yet");
}

#[tokio::test]
async fn every_route_is_404_outside_development() {
    // Production mode: the pages must not even acknowledge they exist.
    let (client, mailbox, mailer) = client(Environment::Production).await;
    mailer
        .deliver(
            Email::new()
                .to("a@x.com")
                .subject("Secret")
                .text("reset link"),
        )
        .await
        .unwrap();
    let id = mailbox.last().unwrap().id;

    let index = client
        .request("GET", "/dev/mailbox", &[("host", "localhost")], Vec::new())
        .await;
    index.assert_status(404);
    assert!(
        !index.text().contains("Secret"),
        "mail content leaked in production:\n{}",
        index.text()
    );
    client
        .request(
            "GET",
            &format!("/dev/mailbox/{id}"),
            &[("host", "localhost")],
            Vec::new(),
        )
        .await
        .assert_status(404);
    let clear = client
        .request(
            "POST",
            "/dev/mailbox/clear",
            &[("host", "localhost"), ("origin", "http://localhost")],
            Vec::new(),
        )
        .await;
    clear.assert_status(404);
    assert_eq!(mailbox.len(), 1, "the gated clear action must not run");
}

#[tokio::test]
async fn routes_are_recorded_in_the_registry_for_rush_routes() {
    let (_client, _mailbox, _mailer) = client(Environment::Development).await;

    let routes = onrush_web::routes::all();
    let mailbox_routes: Vec<(String, String)> = routes
        .iter()
        .filter(|r| r.source == "mailbox")
        .map(|r| (r.method.clone(), r.path.clone()))
        .collect();
    for expected in [
        ("GET", "/dev/mailbox"),
        ("GET", "/dev/mailbox/{id}"),
        ("POST", "/dev/mailbox/clear"),
    ] {
        assert!(
            mailbox_routes
                .iter()
                .any(|(m, p)| m == expected.0 && p == expected.1),
            "missing {expected:?} in {mailbox_routes:?}"
        );
    }
}

#[tokio::test]
async fn mailbox_requires_local_host_and_same_origin_to_clear() {
    let (client, mailbox, mailer) = client(Environment::Development).await;
    mailer
        .deliver(Email::new().to("a@example.com").subject("retained"))
        .await
        .unwrap();
    // `TestClient` sends `Host: localhost` by default, so name an empty Host to test a missing one.
    let empty = client
        .request("GET", "/dev/mailbox", &[("host", "")], Vec::new())
        .await;
    empty.assert_status(403);
    assert!(empty.text().contains("Host"), "{}", empty.text());
    client
        .request(
            "GET",
            "/dev/mailbox",
            &[("host", "attacker.invalid")],
            Vec::new(),
        )
        .await
        .assert_status(403);
    for headers in [
        vec![("host", "localhost")],
        vec![("host", "localhost"), ("origin", "http://attacker.invalid")],
    ] {
        client
            .request("POST", "/dev/mailbox/clear", &headers, Vec::new())
            .await
            .assert_status(403);
        assert_eq!(mailbox.len(), 1);
    }
}
