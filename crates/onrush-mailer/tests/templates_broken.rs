#![cfg(feature = "templates")]
//! Separate binary (own process) so its broken fixtures dir wins the first-call-wins
//! template globals without disturbing the happy-path `templates.rs` binary.

#[test]
fn broken_mjml_fails_configure_naming_the_file() {
    onrush_view::templating::configure_dir(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/broken_fixtures"
    ));
    let err = onrush_mailer::configure_mail_templates().unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("broken"),
        "error should name the template: {msg}"
    );
}
