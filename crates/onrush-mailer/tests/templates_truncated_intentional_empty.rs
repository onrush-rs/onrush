#![cfg(feature = "templates")]
//! Sibling of `templates_truncated.rs` — split into its own binary because it needs
//! its own `configure_dir` target and these globals are first-wins per process (see
//! that file's module comment).

use onrush_mailer::{Email, configure_mail_templates};
use onrush_view::minijinja::context;

/// Pins the answer to "is a legitimately-empty mail template a thing?" — no, same as
/// onrush-view. A template meant to render nothing keeps the file above 0 bytes with
/// the escape its format allows, and sails through the guard untouched. The escape
/// differs by format: a `.html` file can hold a bare Jinja comment, but mrml rejects
/// a comment-only `.mjml` ("unknown token"), so `.mjml` needs an empty document —
/// `<mjml><mj-body></mj-body></mjml>`. Both are what the guard's error message
/// advises; this test is what keeps that advice honest.
#[test]
fn intentionally_empty_mail_template_configures_and_renders_fine() {
    let dir = onrush_test::ScratchDir::new("mailer-tmpl-intentional-empty");
    std::fs::create_dir_all(dir.join("mail")).unwrap();
    std::fs::write(dir.join("mail/blank.html"), "{# intentionally empty #}").unwrap();
    std::fs::write(
        dir.join("mail/blank_mjml.mjml"),
        "<mjml><mj-body></mj-body></mjml>",
    )
    .unwrap();
    onrush_view::templating::configure_dir(&dir);

    let count = configure_mail_templates().expect("neither escape may trip the guard");
    assert_eq!(count, 2);

    // The .html escape renders to exactly nothing.
    let email = Email::new()
        .to("a@x.com")
        .subject("Hi")
        .template("blank", context! {})
        .expect("render");
    assert_eq!(email.html_body.as_deref(), Some(""));

    // The .mjml escape compiles and renders; mrml emits its document boilerplate,
    // but the body carries no content.
    let email = Email::new()
        .to("a@x.com")
        .subject("Hi")
        .template("blank_mjml", context! {})
        .expect("render");
    let html = email.html_body.unwrap();
    assert!(
        html.contains("<body"),
        "mrml should emit a document:\n{html}"
    );
}
