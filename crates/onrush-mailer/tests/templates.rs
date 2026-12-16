#![cfg(feature = "templates")]
//! Mail template loading + rendering. This binary owns the process-global template dir /
//! mail-template env; all non-i18n, non-broken template tests live here (one config).

use onrush_mailer::configure_mail_templates;

#[test]
fn configure_loads_mail_templates() {
    onrush_view::templating::configure_dir(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/mail_fixtures"
    ));
    let count = configure_mail_templates().expect("mail templates load");
    assert!(count >= 1, "expected at least welcome.mjml, got {count}");
}

use onrush_mailer::Email;
use onrush_view::minijinja::context;

/// Shared boot for the render tests: point at the fixtures dir and compile the mail
/// templates. First-wins globals make repeat calls idempotent.
fn configure() {
    onrush_view::templating::configure_dir(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/mail_fixtures"
    ));
    onrush_mailer::configure_mail_templates().expect("mail templates load");
}

#[test]
fn template_sets_html_and_auto_text() {
    configure();
    let email = Email::new()
        .to("a@x.com")
        .subject("Welcome")
        .template("welcome", context! { name => "Ada" })
        .unwrap();
    // Auto text alternative derived from the HTML.
    let text = email.text_body.expect("text auto-set");
    assert!(text.contains("Hello Ada, welcome aboard!"), "text:\n{text}");
    assert!(
        text.contains("Get started (https://example.com/start)"),
        "text:\n{text}"
    );
    assert!(!text.contains("<"), "text should have no tags:\n{text}");
}

#[test]
fn template_escapes_context_values() {
    configure();
    let email = Email::new()
        .to("a@x.com")
        .subject("Hi")
        .template("xss", context! { danger => "<script>alert(1)</script>" })
        .unwrap();
    let html = email.html_body.unwrap();
    assert!(
        !html.contains("<script>alert(1)</script>"),
        "unescaped XSS:\n{html}"
    );
    assert!(
        html.contains("&lt;script&gt;"),
        "value not escaped:\n{html}"
    );
}

#[test]
fn template_does_not_overwrite_explicit_text() {
    configure();
    let email = Email::new()
        .to("a@x.com")
        .subject("Hi")
        .text("curated plain text")
        .template("welcome", context! { name => "Ada" })
        .unwrap();
    assert_eq!(email.text_body.as_deref(), Some("curated plain text"));
    assert!(email.html_body.is_some());
}
