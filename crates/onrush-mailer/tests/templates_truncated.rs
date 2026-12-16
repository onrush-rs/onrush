#![cfg(feature = "templates")]
//! The truncation guard (#168) — onrush-mailer's analogue of onrush-view's #159 fix
//! (`non_empty_path_loader`, `onrush-view/src/templating.rs`). Own binary, own
//! fixtures dir: like `templates_broken.rs`/`templates_i18n.rs`,
//! `configure_dir`/`configure_mail_templates` are first-wins process globals, and
//! multiple `#[test]`s in one binary share a process — so a *second* test here
//! calling `configure_dir` with a different directory would just be ignored, not
//! exercise its own fixtures. `templates_truncated_heal.rs` and
//! `templates_truncated_intentional_empty.rs` are the sibling scenarios, split into
//! their own binaries for the same reason.

use onrush_mailer::configure_mail_templates;

/// A 0-byte `.mjml` file fails `configure_mail_templates`, naming the template,
/// instead of compiling into a template that renders blank for the life of the
/// process. This is the whole point of #168: a blank *page* is visible and
/// reloadable; a blank *email* is invisible and already sent.
#[test]
fn zero_byte_mail_template_fails_configure_instead_of_compiling_empty() {
    let dir = onrush_test::ScratchDir::new("mailer-tmpl-truncated");
    std::fs::create_dir_all(dir.join("mail")).unwrap();
    std::fs::write(dir.join("mail/welcome.mjml"), "").unwrap();
    onrush_view::templating::configure_dir(&dir);

    let err = configure_mail_templates().unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("welcome"),
        "error should name the template: {msg}"
    );
    assert!(msg.contains("0 bytes"), "error should say why: {msg}");
}
