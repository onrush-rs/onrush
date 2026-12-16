//! # onrush-i18n
//!
//! Internationalization for onrush, built on **[Project Fluent]** — Mozilla's
//! asymmetric localization system (the successor to ICU MessageFormat). Like
//! `onrush-auth` and
//! `onrush-json`, this is an **opt-in extension**:
//! depend on it only when an app needs translated copy, and the rest of the
//! framework stays unaware of it.
//!
//! We deliberately don't hand-roll a message format. Fluent already solves the
//! hard parts of natural-language translation — gendered/plural variants,
//! per-locale number and date formatting, and translator-authored fallbacks —
//! and `.ftl` files are the format translators expect. This crate is a thin,
//! framework-shaped wrapper over [`fluent_templates::ArcLoader`] (which loads
//! `.ftl` resources at *runtime* from a directory) plus an axum extractor that
//! negotiates the visitor's locale from the request.
//!
//! ## Catalog layout
//!
//! Point [`I18n::from_dir`] at a directory whose subdirectories are named with
//! [Unicode language identifiers][uli]; each holds one or more `.ftl` files:
//!
//! ```text
//! locales/
//!   en-US/
//!     main.ftl        # greeting = Hello, { $name }!
//!   pl/
//!     main.ftl        # greeting = Cześć, { $name }!
//! ```
//!
//! ## Using it in an app
//!
//! With the onrush `locales` feature, import `onrush::prelude::*` and call
//! `.locales("locales", "en")` before `.startup()`. This also supplies `t()` in
//! templates. For a manual setup, load the catalog once at boot, share it as an [`Arc`], and install it as an
//! axum [`axum::Extension`] layer so the [`Translator`] extractor can
//! find it:
//!
//! ```ignore
//! use onrush_i18n::I18n;
//! use unic_langid::langid;
//!
//! let i18n = I18n::from_dir("locales", langid!("en-US"))?;
//! let app = Router::new()
//!     .route("/", get(home))
//!     .layer(axum::Extension(i18n.shared()));
//!
//! // In a handler — the locale is negotiated from ?locale=, a `locale` cookie,
//! // or the Accept-Language header (in that order):
//! async fn home(t: Translator) -> String {
//!     t.t("greeting") // → "Hello, { $name }!" rendered for the visitor's locale
//! }
//! ```
//!
//! ## Built-in validation messages
//!
//! onrush's own changeset validation messages (`blank`, `too_short`, …) are localizable
//! too: each carries a stable key + args, and [`Translator::localize_errors`] re-renders
//! them from your catalog (message ids `onrush-<key>`), falling back to English for any
//! key you haven't translated. The derived pages and the admin call it for you. An app
//! message with a key (`MessageKey`, `Access::deny_with_key`, `Error::invalid_key`) is
//! looked up by its own id, with no prefix.
//!
//! ## The framework's error/CSRF pages (the `error-pages` feature)
//!
//! onrush-web's built-in error pages, CSRF rejections, and "body too large" responses
//! carry a small amount of framework-authored copy of their own ("Please fix the
//! following", "invalid or missing CSRF token", …) — separate from your app's templates
//! and from the validation messages above. Enable `error-pages` and call
//! `error_pages_locale` with `Onrush::error_pages` to translate that copy too and set
//! `<html lang="...">` from the negotiated locale:
//!
//! ```toml
//! onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["i18n-error-pages"] }
//! ```
//!
//! ```ignore
//! let i18n = I18n::from_dir("locales", langid!("en-US"))?.shared();
//! let pages = onrush_web::error_pages::from_fn(|_, _| None)
//!     .locale(onrush_i18n::error_pages_locale(i18n.clone()));
//! let app = Onrush::new(config, repo).error_pages(pages);
//! ```
//!
//! Translate onrush's built-in keys by adding `onrush-<key>` messages to your catalog —
//! the same convention `localize_errors` uses (e.g. `onrush-please-fix-the-following`,
//! `onrush-csrf-invalid-or-missing`); an untranslated key keeps onrush's English default.
//! This is off by default because it pulls in `onrush-web` (the whole web-framework
//! crate) — worth it once an app already depends on it, not before.
//!
//! [Project Fluent]: https://projectfluent.org/
//! [uli]: https://unicode.org/reports/tr35/tr35.html#Unicode_language_identifier

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};

use fluent_templates::fluent_bundle::FluentValue;
use fluent_templates::{ArcLoader, Loader};

use onrush_core::error::ValidationErrors;

// Re-exported so callers can name `LanguageIdentifier` / `FluentValue` / build
// `langid!`s without adding `unic-langid` and `fluent-templates` to their own
// `Cargo.toml`.
pub use fluent_templates::fluent_bundle;
pub use unic_langid::{LanguageIdentifier, langid};

#[cfg(feature = "error-pages")]
mod error_pages;
#[cfg(feature = "error-pages")]
pub use error_pages::error_pages_locale;

/// The arguments map Fluent's runtime API expects: keys are `Cow<'static, str>`,
/// values are [`FluentValue`]s (strings, numbers, …). Use it with
/// [`I18n::t_args`] / [`Translator::t_args`] to fill `{ $placeholders }`.
///
/// ```ignore
/// use onrush_i18n::{Args, fluent_bundle::FluentValue};
/// let mut args = Args::new();
/// args.insert("name".into(), FluentValue::from("Ada"));
/// ```
pub type Args = HashMap<std::borrow::Cow<'static, str>, FluentValue<'static>>;

/// Errors raised while loading a Fluent catalog from disk.
///
/// Wraps [`fluent_templates::LoaderError`] (an I/O error reading the directory,
/// an `.ftl` parse error, or a directory name that isn't a valid language id)
/// and converts into an [`onrush_core::Error`] so app boot code can use the
/// framework's `Result` end to end.
#[derive(Debug, thiserror::Error)]
#[error("failed to load i18n catalog: {0}")]
pub struct LoadError(#[from] pub fluent_templates::LoaderError);

impl From<LoadError> for onrush_core::Error {
    fn from(err: LoadError) -> Self {
        onrush_core::Error::internal(err.to_string())
    }
}

/// Configures an [`I18n`] before it loads; see [`I18n::builder`].
#[derive(Debug, Clone)]
pub struct I18nBuilder {
    dir: std::path::PathBuf,
    default: LanguageIdentifier,
    use_isolating: bool,
}

impl I18nBuilder {
    /// Whether Fluent wraps interpolated `{ $args }` in invisible bidi isolate marks
    /// (U+2066 FIRST STRONG ISOLATE … U+2069 POP DIRECTIONAL ISOLATE). The default is
    /// `true`, as in [`I18n::from_dir`]: the marks keep right-to-left values from
    /// reordering the surrounding text. An app that only ships left-to-right locales
    /// can turn them off so rendered copy contains no invisible characters.
    pub fn use_isolating(mut self, on: bool) -> Self {
        self.use_isolating = on;
        self
    }

    /// Load the catalogs. Errors are the same [`LoadError`]s as [`I18n::from_dir`].
    pub fn build(self) -> Result<I18n, LoadError> {
        let use_isolating = self.use_isolating;
        let loader = ArcLoader::builder(&self.dir, self.default.clone())
            .customize(move |bundle| bundle.set_use_isolating(use_isolating))
            .build()?;
        Ok(I18n {
            loader,
            default: self.default,
        })
    }
}

/// A loaded set of Fluent translation catalogs plus the fallback locale.
///
/// Construct it once at boot with [`I18n::from_dir`], then either call
/// [`I18n::t`] / [`I18n::t_args`] directly with a chosen
/// [`LanguageIdentifier`], or share it (see [`I18n::shared`]) and let the
/// [`Translator`] extractor pick the locale per request.
pub struct I18n {
    loader: ArcLoader,
    default: LanguageIdentifier,
}

impl std::fmt::Debug for I18n {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("I18n")
            .field("default", &self.default)
            .field("available", &self.available())
            .finish()
    }
}

impl I18n {
    /// Load every `.ftl` catalog under `dir` (one subdirectory per locale),
    /// falling back to `default` when a key or locale is missing.
    ///
    /// Errors surface as [`LoadError`] — which also `impl From`s into
    /// [`onrush_core::Error`] — so a missing directory or a malformed `.ftl`
    /// file fails boot loudly rather than silently serving untranslated copy.
    ///
    /// # A relative `dir` follows the working directory, not the crate
    ///
    /// `dir` is resolved against **the directory the process was started in**, which
    /// for `cargo run` is wherever you invoked cargo — not the crate root. So
    /// `from_dir("locales", …)` in a workspace member loads from that member's own
    /// directory and returns a "No such file or directory" [`LoadError`] from the
    /// workspace root.
    ///
    /// That is the right default for an application, whose catalogs ship alongside the
    /// binary. Code that must boot from *any* directory — an example inside a Cargo
    /// workspace, or a test binary — should pin the path at compile time with
    /// onrush-view's `crate_dir!("locales")` (or the `concat!(env!("CARGO_MANIFEST_DIR"),
    /// "/locales")` it expands to), but an application should not:
    /// `CARGO_MANIFEST_DIR` is a *build-time* path baked into the binary, so a deployed
    /// binary would point at a directory that exists only on the machine that compiled
    /// it. The same applies to `onrush_view::templating::configure_dir` (not linked:
    /// onrush-view isn't a dependency of this crate), and a boot that fixes one path
    /// this way usually has to fix the other too — the second failure only surfaces
    /// once the first stops aborting the boot.
    pub fn from_dir(dir: impl AsRef<Path>, default: LanguageIdentifier) -> Result<I18n, LoadError> {
        I18n::builder(dir, default).build()
    }

    /// Like [`I18n::from_dir`], but returns an [`I18nBuilder`] so the catalog can be
    /// configured before it loads. Today that is [`I18nBuilder::use_isolating`].
    pub fn builder(dir: impl AsRef<Path>, default: LanguageIdentifier) -> I18nBuilder {
        I18nBuilder {
            dir: dir.as_ref().to_path_buf(),
            default,
            use_isolating: true,
        }
    }

    /// The fallback locale used when negotiation finds no match and when a key
    /// is missing from the requested locale.
    pub fn default_lang(&self) -> &LanguageIdentifier {
        &self.default
    }

    /// Every locale that was loaded, in arbitrary order.
    pub fn available(&self) -> Vec<LanguageIdentifier> {
        self.loader.locales().cloned().collect()
    }

    /// Pick the best available locale for an HTTP `Accept-Language` value,
    /// falling back to [`I18n::default_lang`] when nothing matches.
    ///
    /// Entries are tried by their `q=` weight, highest first (equal weights keep
    /// the order of the header). An entry with `q=0` is "not acceptable" and is
    /// skipped; a weight that does not parse counts as `1`. Each entry is
    /// matched against the loaded locales first exactly, then by primary
    /// language subtag (so `pl-PL` will match a loaded `pl`). `*` matches
    /// nothing specific: the default wins.
    pub fn negotiate(&self, accept_language: &str) -> LanguageIdentifier {
        let available = self.available();
        let mut wanted_tags: Vec<(&str, f32)> = accept_language
            .split(',')
            .take(64)
            .map(|entry| {
                let mut parts = entry.split(';');
                let tag = parts.next().unwrap_or("").trim();
                let q = parts
                    .filter_map(|p| p.trim().strip_prefix("q="))
                    .find_map(|q| q.trim().parse::<f32>().ok())
                    .filter(|q| q.is_finite())
                    .unwrap_or(1.0);
                (tag, q)
            })
            .filter(|(_, q)| *q > 0.0)
            .collect();
        // A stable sort: equal weights keep the order of the header.
        wanted_tags.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (tag, _) in wanted_tags {
            if tag.is_empty() || tag == "*" {
                continue;
            }
            let Ok(wanted) = tag.parse::<LanguageIdentifier>() else {
                continue;
            };
            // Exact match wins.
            if let Some(found) = available.iter().find(|l| **l == wanted) {
                return found.clone();
            }
            // Otherwise match on the primary language subtag (pl-PL ⇒ pl).
            if let Some(found) = available
                .iter()
                .find(|l| l.language == wanted.language && !l.language.as_str().is_empty())
            {
                return found.clone();
            }
        }
        self.default.clone()
    }

    /// Translate `key` for `lang`. A **missing key returns the key itself**
    /// (never panics, never an empty string) so untranslated copy is visible in
    /// the UI rather than silently dropped.
    pub fn t(&self, lang: &LanguageIdentifier, key: &str) -> String {
        self.loader
            .try_lookup(lang, key)
            .unwrap_or_else(|| key.to_string())
    }

    /// Translate `key` for `lang`, filling `{ $placeholders }` from `args`.
    /// A missing key returns the key itself, exactly like [`I18n::t`].
    pub fn t_args(&self, lang: &LanguageIdentifier, key: &str, args: &Args) -> String {
        self.loader
            .try_lookup_with_args(lang, key, args)
            .unwrap_or_else(|| key.to_string())
    }

    /// Translate `key` for `lang`, returning `None` when the catalog has no
    /// translation for it — unlike [`I18n::t`], which falls back to the key
    /// itself. Meant for callers that have their own, nicer fallback text (e.g.
    /// the `error-pages` feature's bridge into onrush-web's built-in error copy).
    pub fn try_t(&self, lang: &LanguageIdentifier, key: &str) -> Option<String> {
        self.loader.try_lookup(lang, key)
    }

    /// [`try_t`](Self::try_t) with named arguments, bound to the `{ $name }` placeholders of
    /// the message. `None` when the catalog has no such message.
    pub fn try_t_with(
        &self,
        lang: &LanguageIdentifier,
        key: &str,
        args: &[(&str, &str)],
    ) -> Option<String> {
        let map: Args = args
            .iter()
            .map(|(k, v)| ((*k).to_string().into(), fluent_arg(v)))
            .collect();
        self.loader.try_lookup_with_args(lang, key, &map)
    }

    /// Localize a [`ValidationErrors`] for `lang`: re-render onrush's **built-in**
    /// validation messages (the changeset's `blank`, `too_short`, `number_too_small`, …)
    /// from this catalog, leaving custom app messages untouched. Each built-in key `k`
    /// is looked up as the Fluent message id `onrush-<k-with-dashes>` (e.g. `too_short`
    /// → `onrush-too-short`), with its interpolation args (`count`, `min`, `max`) bound
    /// as `{ $arg }`. A key your catalog doesn't define keeps onrush's English default,
    /// so you translate only the messages you care about.
    ///
    /// An app message that carries a key (`ValidationErrors::add_message`, `Error::invalid_key`)
    /// is looked up by its own id, with no prefix.
    pub fn localize_errors(
        &self,
        lang: &LanguageIdentifier,
        errors: &ValidationErrors,
    ) -> ValidationErrors {
        let lookup = |id: &str, args: &[(&str, &str)]| {
            if args.is_empty() {
                self.loader.try_lookup(lang, id)
            } else {
                self.try_t_with(lang, id, args)
            }
        };
        errors.localized_messages(
            |key, args| lookup(&format!("onrush-{}", key.replace('_', "-")), args),
            lookup,
        )
    }

    /// Wrap `self` in an [`Arc`] for sharing across handlers — typically
    /// installed as `.layer(axum::Extension(i18n.shared()))`.
    pub fn shared(self) -> Arc<I18n> {
        Arc::new(self)
    }
}

/// The internal-error response returned when an extractor can't find the
/// [`I18n`] catalog in the request extensions — i.e. the app forgot the layer.
fn missing_layer() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "onrush-i18n: no I18n catalog in request extensions. \
         Install it with `.layer(axum::Extension(i18n.shared()))`.",
    )
        .into_response()
}

/// Axum extractor that resolves the visitor's locale and hands back an
/// ergonomic translator bound to it.
///
/// The locale is chosen, in order, from:
/// 1. a `?locale=<lang>` query parameter,
/// 2. a `locale=<lang>` cookie,
/// 3. the `Accept-Language` request header,
///
/// each negotiated against the loaded locales (see [`I18n::negotiate`]), and
/// finally the catalog's default. Install the [`I18n`] catalog through `.locales(..)` or
/// as an [`axum::Extension`]; if it isn't, the request is rejected with a clear
/// internal-error response telling the developer to add the layer.
#[derive(Clone)]
pub struct Translator {
    i18n: Arc<I18n>,
    lang: LanguageIdentifier,
}

impl Translator {
    /// The locale resolved for this request.
    pub fn lang(&self) -> &LanguageIdentifier {
        &self.lang
    }

    /// Translate `key` for this request's locale (missing key ⇒ the key).
    pub fn t(&self, key: &str) -> String {
        self.i18n.t(&self.lang, key)
    }

    /// Translate `key` for this request's locale, filling placeholders.
    pub fn t_args(&self, key: &str, args: &Args) -> String {
        self.i18n.t_args(&self.lang, key, args)
    }

    /// The shared catalog this translator draws from.
    pub fn i18n(&self) -> &Arc<I18n> {
        &self.i18n
    }

    /// Localize a [`ValidationErrors`] for this request's locale — see
    /// [`I18n::localize_errors`]. Call it in a handler before rendering a form so the
    /// framework's built-in validation messages appear in the visitor's language:
    /// `let errors = t.localize_errors(&errors);`.
    pub fn localize_errors(&self, errors: &ValidationErrors) -> ValidationErrors {
        self.i18n.localize_errors(&self.lang, errors)
    }
}

/// Negotiate a locale from the raw query string / `Cookie` header / `Accept-Language`
/// header, in that precedence — the core of [`resolve_lang`], factored out so the
/// `error-pages` feature (which only has these as plain strings, not a `Parts`) can
/// share it instead of re-implementing the precedence.
fn negotiate_raw(
    i18n: &I18n,
    query: Option<&str>,
    cookie_header: Option<&str>,
    accept_language: Option<&str>,
) -> LanguageIdentifier {
    // 1. `?locale=` query parameter.
    if let Some(query) = query
        && let Some(loc) = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == "locale")
            .map(|(_, v)| v)
    {
        // Query values are percent-encoded; locale tags are ASCII so the
        // common `pl`, `en-US` cases need no decoding, but be lenient.
        let loc = loc.replace('+', " ");
        return i18n.negotiate(&loc);
    }

    // 2. `locale` cookie.
    if let Some(loc) = cookie_header.and_then(cookie_locale) {
        return i18n.negotiate(&loc);
    }

    // 3. `Accept-Language` header.
    if let Some(accept) = accept_language {
        return i18n.negotiate(accept);
    }

    // 4. Fallback.
    i18n.default_lang().clone()
}

/// Resolve the request locale against `i18n` using the query/cookie/header
/// precedence described on [`Translator`].
fn resolve_lang(parts: &Parts, i18n: &I18n) -> LanguageIdentifier {
    negotiate_raw(
        i18n,
        parts.uri.query(),
        // HTTP/2 may split the cookies over several `cookie` fields: read them all.
        joined_cookies(&parts.headers).as_deref(),
        parts
            .headers
            .get(axum::http::header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    )
}

/// Every `Cookie` header of a request, joined with `; `.
fn joined_cookies(headers: &axum::http::HeaderMap) -> Option<String> {
    let parts: Vec<&str> = headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Pull the `locale` value out of a `Cookie` header (`a=b; locale=pl; c=d`).
fn cookie_locale(header: &str) -> Option<String> {
    header
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .find(|(k, _)| *k == "locale")
        .map(|(_, v)| v.to_string())
}

fn request_catalog(parts: &Parts) -> Option<Arc<I18n>> {
    if let Some(catalog) = parts.extensions.get::<Arc<I18n>>() {
        return Some(catalog.clone());
    }
    #[cfg(feature = "error-pages")]
    if let Some(state) = parts.extensions.get::<onrush_web::AppState>() {
        return state.get::<Arc<I18n>>().cloned();
    }
    None
}

impl<S: Send + Sync> FromRequestParts<S> for Translator {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> std::result::Result<Self, Response> {
        let i18n = request_catalog(parts).ok_or_else(missing_layer)?;
        let lang = resolve_lang(parts, &i18n);
        Ok(Translator { i18n, lang })
    }
}

/// A lighter extractor than [`Translator`] that resolves only the locale,
/// using the same query/cookie/header precedence. Useful when a handler wants
/// the [`LanguageIdentifier`] (e.g. to set `<html lang>`) without a translator.
#[derive(Clone, Debug)]
pub struct Locale(pub LanguageIdentifier);

impl<S: Send + Sync> FromRequestParts<S> for Locale {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> std::result::Result<Self, Response> {
        let i18n = request_catalog(parts).ok_or_else(missing_layer)?;
        let lang = resolve_lang(parts, &i18n);
        Ok(Locale(lang))
    }
}

/// Register a **template-level** `t()` function on a minijinja [`Environment`](minijinja::Environment),
/// bound to this catalog — so copy is translated where it lives, in the template:
///
/// ```text
/// <h1>{{ t("greeting", name=user_name) }}</h1>
/// ```
///
/// Wire it once at boot through the template env hook, next to `configure_dir`:
///
/// ```ignore
/// let i18n = I18n::from_dir("locales", langid!("en-US"))?.shared();
/// onrush::view::templating::configure_env({
///     let i18n = i18n.clone();
///     move |env| onrush_i18n::add_t_function(env, i18n.clone())
/// });
/// ```
///
/// The language comes from the render context's `locale` value when present —
/// put the [`Locale`] extractor's language there, e.g.
/// `context! { locale => locale.0.to_string(), … }` — falling back to the
/// catalog's default language. Keyword arguments fill Fluent `{ $placeholders }`
/// (numbers stay numbers, everything else is stringified); a missing key renders
/// as the key itself (visible, never blank), exactly like [`I18n::t`]. Output
/// passes through the environment's auto-escaping like any other template value.
pub fn add_t_function(env: &mut minijinja::Environment<'static>, i18n: Arc<I18n>) {
    env.add_global("t", template_translator(i18n));
}

fn template_translator(i18n: Arc<I18n>) -> minijinja::Value {
    use minijinja::value::{Kwargs, Value};
    Value::from_function(
        move |state: &minijinja::State,
              key: &str,
              rest: minijinja::value::Rest<Value>|
              -> Result<String, minijinja::Error> {
            let (default, kwargs): (Option<&str>, Kwargs) =
                if rest.first().is_some_and(|v| !v.is_kwargs()) {
                    let (text, kwargs): (&str, Kwargs) = minijinja::value::from_args(&rest)?;
                    (Some(text), kwargs)
                } else {
                    let (kwargs,): (Kwargs,) = minijinja::value::from_args(&rest)?;
                    (None, kwargs)
                };
            let lang = state
                .lookup("locale")
                .and_then(|v| {
                    v.as_str()
                        .and_then(|s| s.parse::<LanguageIdentifier>().ok())
                })
                .unwrap_or_else(|| i18n.default_lang().clone());
            let mut args = Args::new();
            for name in kwargs.args() {
                let value = kwargs.get::<Value>(name)?;
                let fluent: FluentValue<'static> = if let Some(i) = value.as_i64() {
                    FluentValue::from(i)
                } else if let Ok(f) = f64::try_from(value.clone()) {
                    FluentValue::from(f)
                } else {
                    fluent_arg(&value.to_string())
                };
                args.insert(std::borrow::Cow::Owned(name.to_string()), fluent);
            }
            kwargs.assert_all_used()?;
            Ok(i18n
                .loader
                .try_lookup_with_args(&lang, key, &args)
                .unwrap_or_else(|| {
                    let mut fallback =
                        onrush_core::error::MessageKey::new(key, default.unwrap_or(key));
                    for (name, value) in args {
                        fallback = fallback.arg(
                            name,
                            match value {
                                FluentValue::String(s) => s.into_owned(),
                                FluentValue::Number(n) => n.value.to_string(),
                                _ => String::new(),
                            },
                        );
                    }
                    fallback.default_text().to_owned()
                }))
        },
    )
}

/// One text argument as a Fluent value. A plain decimal number (`3`, `-2`, `1.5`) becomes a
/// Fluent number, so a plural selector (`{ $n -> [one] .. *[other] .. }`) selects by it. It
/// prints as it was written (`1.50` stays `1.50`). Any other text stays a string: a value
/// with a sign `+`, a leading zero (`007`), an exponent, spaces, or more than 15 digits (an id
/// that a float would round).
fn fluent_arg(value: &str) -> FluentValue<'static> {
    if is_plain_number(value)
        && let Ok(number) = value.parse::<fluent_bundle::types::FluentNumber>()
    {
        return number.into();
    }
    FluentValue::from(value.to_string())
}

fn is_plain_number(value: &str) -> bool {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let (int, frac) = match unsigned.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (unsigned, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(int)
        && (int == "0" || !int.starts_with('0'))
        && frac.is_none_or(digits)
        && int.len() + frac.map_or(0, str::len) <= 15
}

/// POST handler for a browser route protected by the usual CSRF pipeline.
/// Set the preference only on an explicit choice. A query override lasts one request.
/// The redirect remounts live views with a new signed locale, also on an htmx POST.
#[cfg(feature = "error-pages")]
pub async fn switch_locale(conn: onrush_web::Conn) -> Result<Response, onrush_core::Error> {
    use axum::http::header::SET_COOKIE;
    use onrush_core::Error;
    let catalog = conn
        .state()
        .get::<Arc<I18n>>()
        .ok_or_else(|| Error::refusal("switch_locale requires .locales(...) at startup"))?;
    let choice = conn.params().get("language").unwrap_or_default();
    let language = catalog
        .available()
        .into_iter()
        .find(|lang| *lang == choice)
        .ok_or_else(|| Error::bad_request("unsupported language"))?;
    let next = conn.params().get("return_to").unwrap_or("/");
    if !next.starts_with('/')
        || next.starts_with("//")
        || next.contains('\\')
        || !next.bytes().all(|c| c.is_ascii_graphic())
    {
        return Err(Error::bad_request("expected a local return path"));
    }
    let secure = if conn.state().hardened_cookies() {
        "; Secure"
    } else {
        ""
    };
    let cookie =
        format!("locale={language}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax{secure}");
    let mut response = conn.redirect(next);
    response
        .headers_mut()
        .append(SET_COOKIE, cookie.parse().map_err(Error::internal)?);
    Ok(response)
}

/// Configure request negotiation, Fluent templates, handlers and framework messages together.
#[cfg(feature = "error-pages")]
pub trait Locales: Sized {
    /// Load catalogs from `dir` once. Configuration errors surface at startup.
    fn locales(self, dir: impl AsRef<Path>, fallback: &str) -> Self;
}

#[cfg(feature = "error-pages")]
impl Locales for onrush_web::Onrush {
    fn locales(self, dir: impl AsRef<Path>, fallback: &str) -> Self {
        let load = || -> Result<_, String> {
            let lang = fallback
                .parse()
                .map_err(|_| format!("invalid fallback locale {fallback:?}"))?;
            let catalog = I18n::from_dir(dir, lang).map_err(|e| e.to_string())?;
            if !catalog.available().contains(catalog.default_lang()) {
                return Err(format!("missing fallback catalog for {fallback}"));
            }
            Ok(catalog.shared())
        };
        match load() {
            Err(message) => self.boot(move |_| Err(onrush_core::Error::refusal(message.clone()))),
            Ok(catalog) => self.manage(catalog.clone()).manage(
                onrush_web::error_pages::RequestLocale::new(
                    error_pages_locale(catalog.clone()),
                    template_translator(catalog.clone()),
                )
                .with_languages(
                    catalog
                        .available()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::error::ValidationErrors;

    #[test]
    fn a_plain_number_is_a_fluent_number_and_other_text_a_string() {
        for n in ["0", "3", "-2", "1.5", "1.50", "22", "123456789012345"] {
            let FluentValue::Number(number) = fluent_arg(n) else {
                panic!("{n} is not a number");
            };
            assert_eq!(number.as_string(), n);
        }
        for t in [
            "",
            "-",
            "+3",
            "007",
            "1e3",
            " 3",
            "3 ",
            "1.",
            ".5",
            "1.2.3",
            "abc",
            "NaN",
            "inf",
            "1234567890123456",
            "١٢",
        ] {
            assert!(matches!(fluent_arg(t), FluentValue::String(_)), "{t:?}");
        }
    }

    fn load() -> I18n {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/locales");
        I18n::from_dir(dir, langid!("en-US")).expect("catalog loads")
    }

    /// Fluent wraps interpolated `{ $args }` in invisible bidi isolate characters
    /// (U+2066–U+2069) by default; strip them so assertions read naturally.
    fn plain(s: &str) -> String {
        s.chars()
            .filter(|c| !matches!(*c, '\u{2066}'..='\u{2069}'))
            .collect()
    }

    #[test]
    fn use_isolating_false_emits_no_bidi_marks_and_default_keeps_them() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/locales");
        let mut args = Args::new();
        args.insert("count".into(), FluentValue::from(3));
        let on = I18n::from_dir(&dir, langid!("en-US")).unwrap();
        let off = I18n::builder(&dir, langid!("en-US"))
            .use_isolating(false)
            .build()
            .unwrap();
        // `onrush-too-short` interpolates `$count`.
        let marked = on.t_args(&langid!("pl"), "onrush-too-short", &args);
        let clean = off.t_args(&langid!("pl"), "onrush-too-short", &args);
        assert!(marked.contains('\u{2068}'), "{marked:?}");
        assert!(!clean.contains(['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}']));
        assert_eq!(plain(&marked), clean);
    }

    #[test]
    fn localize_errors_translates_builtin_keys_with_args_and_falls_back() {
        let i18n = load();
        let mut errs = ValidationErrors::new();
        errs.add_keyed("title", "blank", vec![], "can't be blank");
        errs.add_keyed(
            "title",
            "too_short",
            vec![("count", "3".to_string())],
            "should be at least 3 character(s)",
        );
        // No `onrush-invalid-email` in the pl catalog → keeps onrush's English default.
        errs.add_keyed("email", "invalid_email", vec![], "must be a valid email");
        errs.add("title", "is reserved"); // custom (no key) → never rewritten

        let pl = i18n.localize_errors(&langid!("pl"), &errs);
        let title: Vec<String> = pl.get("title").unwrap().iter().map(|s| plain(s)).collect();
        assert_eq!(
            title,
            vec![
                "Nie może być puste".to_string(),
                "Za krótkie (minimum 3)".to_string(), // arg interpolated from `count`
                "is reserved".to_string(),            // custom message untouched
            ]
        );
        // Untranslated key falls back to the English default.
        assert_eq!(
            pl.get("email").unwrap(),
            &["must be a valid email".to_string()]
        );

        // The default locale has no `onrush-*` messages, so everything stays English.
        let en = i18n.localize_errors(i18n.default_lang(), &errs);
        assert_eq!(en.get("title").unwrap()[0], "can't be blank");
    }

    /// The template-level `t()`: reads the render context's `locale`, fills Fluent
    /// args from kwargs, falls back to the default language, and shows a missing
    /// key as itself.
    #[test]
    fn template_t_function_translates_by_context_locale() {
        let i18n = load().shared();
        let mut env = minijinja::Environment::new();
        add_t_function(&mut env, i18n);
        env.add_template("g", r#"{{ t("greeting", name="Ada") }}"#)
            .unwrap();
        env.add_template("missing", r#"{{ t("no-such-key") }}"#)
            .unwrap();

        let render = |name: &str, ctx: minijinja::Value| {
            plain(&env.get_template(name).unwrap().render(ctx).unwrap())
        };

        // Context locale wins…
        assert_eq!(
            render("g", minijinja::context! { locale => "pl" }),
            "Cześć, Ada!"
        );
        // …no locale (or an unparsable one) falls back to the default language.
        assert_eq!(render("g", minijinja::context! {}), "Hello, Ada!");
        assert_eq!(
            render("g", minijinja::context! { locale => "not a lang id" }),
            "Hello, Ada!"
        );
        // A missing key is visible, never blank.
        assert_eq!(render("missing", minijinja::context! {}), "no-such-key");
    }
}
