#![cfg(feature = "templates")]
//! Sibling of `templates_truncated.rs` — split into its own binary because it needs
//! its own `configure_dir` target and these globals are first-wins per process (see
//! that file's module comment).

use onrush_mailer::{Email, configure_mail_templates};
use onrush_view::minijinja::context;

/// The self-healing property this crate actually has — and it is *not* "the next
/// render heals," unlike onrush-view's `non_empty_path_loader`. `render_mail_template`
/// only ever looks up what's already sitting in the `MAIL_TEMPLATES` `OnceLock`; it
/// never re-reads the filesystem, so there is no per-render retry to heal on. The
/// healing unit here is `configure_mail_templates` itself: a failed attempt never
/// populates `MAIL_TEMPLATES` (see the `let _ = MAIL_TEMPLATES.set(..)` first-wins
/// comment in `templates.rs`), so it poisons nothing — a later attempt, in production
/// a restarted process, configures normally once the writer has finished.
#[test]
fn a_retried_configure_heals_after_the_truncated_file_is_rewritten() {
    let dir = onrush_test::ScratchDir::new("mailer-tmpl-heal");
    std::fs::create_dir_all(dir.join("mail")).unwrap();
    let path = dir.join("mail/welcome.mjml");
    std::fs::write(&path, "").unwrap(); // simulates the writer's truncate window
    onrush_view::templating::configure_dir(&dir);

    configure_mail_templates().expect_err("0-byte read must fail, not compile empty");

    // Writer finishes.
    std::fs::write(
        &path,
        "<mjml><mj-body><mj-section><mj-column>\
         <mj-text>Hello {{ name }}!</mj-text>\
         </mj-column></mj-section></mj-body></mjml>",
    )
    .unwrap();

    let count = configure_mail_templates().expect("retried configure must succeed");
    assert_eq!(count, 1);

    let email = Email::new()
        .to("a@x.com")
        .subject("Hi")
        .template("welcome", context! { name => "Ada" })
        .expect("render must succeed after the retried configure");
    assert!(email.html_body.unwrap().contains("Hello Ada!"));
}
