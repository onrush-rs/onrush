#![cfg(feature = "templates")]
//! i18n mail bodies. Own binary so the boot order (configure_env BEFORE
//! configure_mail_templates) is deterministic and isolated from other test binaries.

use onrush_i18n::{I18n, langid};
use onrush_mailer::{Email, configure_mail_templates};
use onrush_view::minijinja::context;

/// Fluent wraps interpolated `{ $args }` in invisible bidi isolate characters
/// (U+2066–U+2069) by default; strip them so the `contains` assertions below read
/// naturally (see `onrush_i18n`'s own `template_t_function_translates_by_context_locale`
/// test, which does the same).
fn plain(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(*c, '\u{2066}'..='\u{2069}'))
        .collect()
}

#[test]
fn mail_template_t_translates_by_context_locale() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/i18n_fixtures");
    let i18n = I18n::from_dir(format!("{dir}/locales"), langid!("en-US"))
        .unwrap()
        .shared();

    // 1. Register the i18n hook FIRST…
    onrush_view::templating::configure_env(move |env| {
        onrush_i18n::add_t_function(env, i18n.clone());
    });
    // 2. …THEN point the templates dir and compile the mail env (snapshots the hook).
    onrush_view::templating::configure_dir(dir);
    configure_mail_templates().unwrap();

    let pl = Email::new()
        .to("a@x.com")
        .subject("s")
        .template("greeting", context! { locale => "pl", name => "Ada" })
        .unwrap();
    assert!(plain(&pl.html_body.unwrap()).contains("Cześć, Ada!"));

    // No locale in context → catalog default (en-US).
    let en = Email::new()
        .to("a@x.com")
        .subject("s")
        .template("greeting", context! { name => "Ada" })
        .unwrap();
    assert!(plain(&en.html_body.unwrap()).contains("Hello, Ada!"));
}
