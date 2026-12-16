//! Bridges this crate's catalog into onrush-web's built-in error/CSRF pages —
//! the `error-pages` feature. onrush-web has no i18n dependency of its own; it
//! exposes `ErrorPages::locale`, which any i18n backend can plug into. This module
//! is the plug for this one.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::{I18n, LanguageIdentifier, negotiate_raw};

/// The `(language, key)` pairs that a catalogue lacked, so a development run names each one once.
#[derive(Default)]
struct MissingKeys(Mutex<HashSet<(String, String)>>);

impl MissingKeys {
    /// Record that `lang` has no message for `id`. `true` the first time, and only for a
    /// language other than English: every built-in text has an English default in the code, so
    /// a catalogue is not expected to carry them.
    fn first(&self, lang: &LanguageIdentifier, id: &str) -> bool {
        if lang.language.as_str() == "en" {
            return false;
        }
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((lang.to_string(), id.to_string()))
    }

    /// Warn once about a missing message, in development only. Production falls back to the
    /// English default without a word.
    fn note(&self, lang: &LanguageIdentifier, id: &str) {
        if onrush_core::error::dev_mode() && self.first(lang, id) {
            tracing::warn!(
                locale = %lang,
                message = id,
                "the `{lang}` catalogue has no `{id}`: onrush prints its English default"
            );
        }
    }
}

/// Wire this catalog into onrush-web's built-in error/CSRF pages, so they render in the
/// visitor's negotiated language instead of always English. It returns a `locale` function for
/// [`ErrorPages::locale`](onrush_web::ErrorPages::locale) (and so the MCP consent page, which
/// asks the installed `ErrorPages` first).
///
/// The same resolver also serves the derived pages, the admin pages and the default flash texts
/// (`Conn::locale`, `Conn::t`; ADR 0036). It reads `?locale=`, the `locale` cookie and
/// `Accept-Language`. In development it warns once for each message that a language other than
/// English lacks. Production falls back to the English default without a log line.
///
/// The framework's own static copy is translated this way (message ids `onrush-<key>`, the same
/// convention [`crate::I18n::localize_errors`] uses for built-in validation messages). The
/// validation messages of the derived pages and the admin and the message keys of the app
/// (`MessageKey`) are looked up too, by their own id with `{ $name }` arguments. A plain-text
/// message of a handler is untouched.
///
/// ```ignore
/// let pages = onrush_web::error_pages::from_fn(|_, _| None)
///     .locale(onrush_i18n::error_pages_locale(i18n.clone()));
/// let app = Onrush::new(config, repo).error_pages(pages);
/// ```
pub fn error_pages_locale(
    i18n: Arc<I18n>,
) -> impl Fn(&onrush_web::RequestHead) -> Option<onrush_web::error::ErrorLocale> + Send + Sync + 'static
{
    let missing = Arc::new(MissingKeys::default());
    move |head| Some(resolve(&i18n, &missing, &head.locale_signals()))
}

fn resolve(
    i18n: &Arc<I18n>,
    missing: &Arc<MissingKeys>,
    signals: &onrush_web::error::LocaleSignals,
) -> onrush_web::error::ErrorLocale {
    let lang = negotiate_raw(
        i18n,
        signals.query.as_deref(),
        signals.cookie.as_deref(),
        signals.accept_language.as_deref(),
    );
    let tag = lang.to_string();
    let i18n = Arc::clone(i18n);
    let missing = Arc::clone(missing);
    let by_id = {
        let (i18n, missing, lang) = (Arc::clone(&i18n), Arc::clone(&missing), lang.clone());
        move |id: &str, args: &[(&str, &str)]| {
            let found = if args.is_empty() {
                i18n.try_t(&lang, id)
            } else {
                i18n.try_t_with(&lang, id, args)
            };
            if found.is_none() {
                missing.note(&lang, id);
            }
            found
        }
    };
    let probe = {
        let (i18n, lang) = (Arc::clone(&i18n), lang.clone());
        move |key: &str| i18n.try_t(&lang, &format!("onrush-{}", key.replace('_', "-")))
    };
    onrush_web::error::ErrorLocale::new(tag, move |key: &str| {
        let id = format!("onrush-{}", key.replace('_', "-"));
        let found = i18n.try_t(&lang, &id);
        if found.is_none() {
            missing.note(&lang, &id);
        }
        found
    })
    .with_messages(by_id)
    .with_probe(probe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::langid;

    fn load() -> I18n {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/locales");
        I18n::from_dir(dir, langid!("en-US")).expect("catalog loads")
    }

    #[test]
    fn locale_translates_a_known_key_and_falls_back_for_an_unknown_one() {
        let f = error_pages_locale(load().shared());
        let head = onrush_web::RequestHead::new(
            axum::http::Method::GET,
            "/x?locale=pl".parse().unwrap(),
            axum::http::HeaderMap::new(),
        );
        let locale = f(&head).expect("always Some");
        assert_eq!(locale.tag(), "pl");

        // The fixture catalog *does* define `onrush-blank` — the known-key half of
        // this test's name — so the `onrush-<key>` id construction and the actual
        // `try_t` lookup must both be exercised, not just assumed correct because
        // the fallback case (below) happens to also pass.
        assert_eq!(locale.t("blank", "should not appear"), "Nie może być puste");

        // The per-status headings use the same convention: `status_404` ->
        // `onrush-status-404`.
        assert_eq!(locale.t("status_404", "Not Found"), "Nie znaleziono");
        assert_eq!(locale.t("status_403", "Forbidden"), "Forbidden");

        // "please_fix_the_following" isn't in the test fixture catalog, so the
        // caller's own English fallback must survive the round trip.
        assert_eq!(
            locale.t("please_fix_the_following", "Please fix the following"),
            "Please fix the following"
        );
    }

    #[test]
    fn a_missing_message_is_noted_once_per_language_and_never_for_english() {
        let missing = MissingKeys::default();
        assert!(missing.first(&langid!("pl"), "onrush-save"));
        assert!(!missing.first(&langid!("pl"), "onrush-save"));
        assert!(missing.first(&langid!("de"), "onrush-save"));
        assert!(!missing.first(&langid!("en-US"), "onrush-save"));
    }

    #[test]
    fn a_probe_reports_no_miss_and_a_plain_lookup_does() {
        // Only a log line depends on the dev flag in this crate.
        onrush_core::error::set_dev_mode(true);
        let missing = Arc::new(MissingKeys::default());
        let mut signals = onrush_web::error::LocaleSignals::default();
        signals.query = Some("locale=pl".to_string());
        let locale = resolve(&load().shared(), &missing, &signals);
        // A probe of a key that has a fallback key: no warning.
        assert_eq!(locale.try_t("field_nowhere"), None);
        assert!(missing.first(&langid!("pl"), "onrush-field-nowhere"));
        // The last lookup reports the miss once.
        assert_eq!(locale.t("field_elsewhere", "Elsewhere"), "Elsewhere");
        assert!(!missing.first(&langid!("pl"), "onrush-field-elsewhere"));
        // The probe still finds a message that the catalogue has.
        assert_eq!(locale.try_t("blank").as_deref(), Some("Nie może być puste"));
    }

    #[test]
    fn error_pages_locale_resolves_a_tag_and_translates() {
        let f = error_pages_locale(load().shared());
        let head = onrush_web::RequestHead::new(
            axum::http::Method::GET,
            "/x?locale=pl".parse().unwrap(),
            axum::http::HeaderMap::new(),
        );
        let locale = f(&head).expect("always Some");
        assert_eq!(locale.tag(), "pl");
        assert_eq!(locale.t("status_404", "Not Found"), "Nie znaleziono");
    }
}
