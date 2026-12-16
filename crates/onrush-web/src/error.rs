//! Turning a [`onrush_core::Error`] into an HTTP response.
//!
//! There is **one** `Result` in onrush: [`Result<T>`](Result) is
//! `Result<T, onrush_core::Error>`. Handlers return `Result<Response>`, `main`
//! returns `Result<()>`, and `?` works everywhere because [`onrush_core::Error`]
//! implements `IntoResponse` (via onrush-core's `axum` feature, which this crate
//! enables).
//!
//! **How an error becomes a body.** `IntoResponse` on `Error` renders a minimal
//! HTML page and tags the response with an [`ErrorContext`] extension. When the
//! request runs inside [`browser_pipeline`](crate::middleware::browser_pipeline) or
//! [`api_pipeline`](crate::middleware::api_pipeline) — i.e. always, in a normally
//! wired app — the pipeline re-renders the error at the edge: the full styled HTML
//! error page, or a JSON envelope (`{"code": "not_found", "error": ...}` /
//! `{"code": "validation", "errors": {...}}`), chosen from the request's `Accept` header with the pipeline's
//! format as the default. Either way an [`Internal`](onrush_core::Error::Internal)
//! error's message is logged but **never** sent to the client in production.
//!
//! One wrapper survives that override: [`ApiError`] (force-JSON; used by
//! `onrush-json`, and still handy when an endpoint must answer JSON regardless of
//! what the client's `Accept` header claims).
//!
//! **Language.** The pipeline's re-render is also where the framework's own static
//! copy ("Please fix the following", the CSRF-rejection message, …) is translated,
//! via [`ErrorPages::locale`](crate::error_pages::ErrorPages::locale). onrush-web has no
//! i18n dependency itself — `onrush-i18n`'s `error_pages_locale` (the `error-pages` feature)
//! builds that function from a catalog (see its docs). Without one these pages render in
//! English. The very first pass — `Error`'s own
//! `IntoResponse` impl, before any pipeline sees the request — has no request
//! access at all (it's a bare trait method) and so always renders in English; that
//! matters only for apps that skip `browser_pipeline`/`api_pipeline` entirely, since
//! a normally wired app's pipeline immediately re-renders over it.

use std::sync::OnceLock;

use axum::Json;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use minijinja::{Environment, context};
use serde::Serialize;

use onrush_core::Error;
use onrush_core::error::{ErrorContext, ErrorKind, PendingErrorPage, ValidationErrors, dev_mode};

/// onrush's one `Result`. The error type defaults to [`onrush_core::Error`], which
/// renders as an HTTP response (HTML or JSON, negotiated per request) *and* works
/// with `?` in `main` — so handlers and `main` share the same alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Map a bare status + message onto the [`Error`] variant of the matching class
/// (used by middleware so CSRF / bad-request rejections render the same pages as
/// `?`-bubbled errors).
///
/// The mapping is by status class, because `Error`'s variants are what carry the
/// status:
///
/// * `400/401/403/404/409/413` → the dedicated variant.
/// * `422` → [`Error::Validation`] with the message as a base (form-wide) error.
/// * any other **4xx** → [`Error::BadRequest`] (renders as `400`).
/// * any **5xx** or unrecognized status → [`Error::Internal`] (renders as `500`,
///   and the message is treated as non-public: logged, never shown to clients).
pub fn status_error(status: StatusCode, message: impl std::fmt::Display) -> Error {
    match status {
        StatusCode::BAD_REQUEST => Error::bad_request(message),
        StatusCode::UNAUTHORIZED => Error::unauthorized(message),
        StatusCode::FORBIDDEN => Error::forbidden(message),
        StatusCode::NOT_FOUND => Error::not_found(message),
        StatusCode::CONFLICT => Error::conflict(message),
        StatusCode::PAYLOAD_TOO_LARGE => Error::payload_too_large(message),
        StatusCode::UNPROCESSABLE_ENTITY => {
            let mut errors = ValidationErrors::new();
            errors.add_base(message.to_string());
            Error::Validation(errors)
        }
        s if s.is_client_error() => Error::bad_request(message),
        // 5xx — and anything unrecognized — must stay in the server-error class:
        // it would be both a lie and a potential leak to downgrade it to a public 400.
        _ => Error::internal(message),
    }
}

fn status_of(err: &Error) -> StatusCode {
    StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// The publicly-safe message for an error: the real message when it's public
/// (a handler's or a changeset's own words — not the framework's to translate), a
/// generic, locale-translated phrase when it isn't (internal errors).
fn public_message(err: &Error, locale: &ErrorLocale) -> String {
    if err.is_public() {
        err.to_string()
    } else {
        locale.t("something_went_wrong", "Something went wrong on our end.")
    }
}

/// Like [`public_message`] but for HTML pages, which show the message under a
/// status heading: the variant's own text without the English "not found: " prefix.
/// The JSON envelope's `error` uses it too (its machine part is `code`).
pub(crate) fn public_html_message(err: &Error, locale: &ErrorLocale) -> String {
    match err.public_detail() {
        Some(detail) => detail.to_string(),
        None => public_message(err, locale),
    }
}

/// Raw, request-derived signals for negotiating a locale — kept as plain strings
/// (never parsed) so onrush-web incurs no dependency on any specific i18n crate.
/// Passed to [`ErrorPages::locale`](crate::error_pages::ErrorPages::locale) through its `RequestHead`.
///
/// `#[non_exhaustive]`: new signals can be added without breaking a resolver, so a
/// struct literal does not compile outside this crate. Build one with
/// [`LocaleSignals::default`] and assign the fields, or take it from a request with
/// [`from_request`](Self::from_request) / [`from_parts`](Self::from_parts).
///
/// ```compile_fail
/// use onrush_web::error::LocaleSignals;
/// let _ = LocaleSignals {
///     query: None,
///     cookie: None,
///     accept_language: None,
///     path: None,
///     host: None,
/// };
/// ```
///
/// ```
/// use onrush_web::error::LocaleSignals;
/// let mut signals = LocaleSignals::default();
/// signals.path = Some("/pl/koszyk".into());
/// signals.host = Some("sklep.example".into());
/// assert_eq!(signals.path.as_deref(), Some("/pl/koszyk"));
/// ```
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LocaleSignals {
    /// The request's raw query string (e.g. `locale=pl&x=1`), if any.
    pub query: Option<String>,
    /// The raw `Cookie` header value, if any.
    pub cookie: Option<String>,
    /// The raw `Accept-Language` header value, if any.
    pub accept_language: Option<String>,
    /// The request path (e.g. `/pl/cart`), for apps that carry the locale in a path
    /// prefix.
    pub path: Option<String>,
    /// The raw `Host` header value (e.g. `sklep.example:8080`), for apps that carry
    /// the locale in the domain.
    pub host: Option<String>,
}

/// Every `Cookie` header of a request, joined with `; ` (RFC 9113, 8.2.3), or `None` when it
/// has none that is text.
pub(crate) fn joined_cookies(headers: &axum::http::HeaderMap) -> Option<String> {
    let parts: Vec<&str> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

impl LocaleSignals {
    /// Pull the raw signals out of `req`'s URI/headers. Reads only —
    /// safe to call before the body is consumed (and must be, at every call site:
    /// none of these live past a body-buffering step).
    pub fn from_request(req: &Request) -> Self {
        Self::from_parts(req.uri(), req.headers())
    }

    /// [`from_request`](Self::from_request) for a captured URI and headers.
    pub fn from_parts(uri: &axum::http::Uri, headers: &axum::http::HeaderMap) -> Self {
        LocaleSignals {
            query: uri.query().map(str::to_string),
            // HTTP/2 may split the cookies over several `cookie` fields: join them all.
            cookie: joined_cookies(headers),
            accept_language: headers
                .get(header::ACCEPT_LANGUAGE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            path: Some(uri.path().to_string()),
            host: headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .or_else(|| uri.authority().map(|a| a.to_string())),
        }
    }
}

/// A negotiated locale for rendering the framework's own error/CSRF pages: a
/// language tag (for `<html lang>`) plus a lookup for the framework's own small set
/// of built-in copy. The lookup takes a bare `snake_case` key (e.g.
/// `"please_fix_the_following"`) and returns `None` when it has no translation for
/// it — the caller then falls back to onrush's English default, exactly like the
/// `onrush-<key>` message-id convention `onrush-i18n`'s `Translator::localize_errors`
/// already uses for onrush's built-in validation messages.
///
/// Built by [`ErrorPages::locale`](crate::error_pages::ErrorPages::locale); without one,
/// every request gets [`ErrorLocale::default`] (English, untranslated).
pub struct ErrorLocale {
    tag: String,
    /// `false` only for the default locale, which no resolver chose.
    resolved: bool,
    translate: Box<TranslateFn>,
    messages: Option<Box<MessagesFn>>,
    probe: Option<Box<TranslateFn>>,
    pub(crate) translator: Option<minijinja::Value>,
    pub(crate) languages: minijinja::Value,
}

type TranslateFn = dyn Fn(&str) -> Option<String> + Send + Sync;

/// A lookup by full catalogue id, with named arguments.
type MessagesFn = dyn Fn(&str, &[(&str, &str)]) -> Option<String> + Send + Sync;

impl ErrorLocale {
    /// Build a locale from a language tag and a translation lookup.
    pub fn new(
        tag: impl Into<String>,
        translate: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        ErrorLocale {
            tag: tag.into(),
            resolved: true,
            translate: Box::new(translate),
            messages: None,
            probe: None,
            translator: None,
            languages: minijinja::Value::UNDEFINED,
        }
    }

    /// The app's template translator. A live render carries it with the signed locale.
    pub fn template_translator(&self) -> Option<minijinja::Value> {
        self.translator.clone()
    }

    /// Request template values, also used to render a live view after mounting.
    pub fn language_context(&self) -> minijinja::Value {
        match self.template_translator() {
            Some(t) => {
                minijinja::context! { t, languages => self.languages.clone(), lang => self.tag(), locale => self.tag() }
            }
            None => minijinja::context! { lang => self.tag(), locale => self.tag() },
        }
    }

    /// Add a lookup for [`try_t`](Self::try_t) that does not report a miss. onrush tries
    /// several keys for one text (the name of a column) and reports only the last miss.
    /// `onrush_i18n::error_pages_locale` sets it. Without it, `try_t` uses the lookup of
    /// [`new`](Self::new).
    #[must_use]
    pub fn with_probe(
        mut self,
        probe: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.probe = Some(Box::new(probe));
        self
    }

    /// Add a lookup of a **full catalogue id** with named arguments (a Fluent message id such as
    /// `onrush-blank` or `orders-refund-manager-only`). `onrush_i18n::error_pages_locale` sets
    /// it. [`localize_errors`](Self::localize_errors) and [`message`](Self::message) use it for
    /// the validation messages and the message keys of an app. Without it, a built-in
    /// validation message falls back to the text of [`t`](Self::t) and an app key keeps its
    /// English default.
    #[must_use]
    pub fn with_messages(
        mut self,
        lookup: impl Fn(&str, &[(&str, &str)]) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.messages = Some(Box::new(lookup));
        self
    }

    /// The message with the catalogue id `id`, its `{ $name }` placeholders filled from
    /// `args`. `None` when the catalogue has no such message, or no lookup is installed.
    pub fn message(&self, id: &str, args: &[(&str, &str)]) -> Option<String> {
        self.messages.as_ref().and_then(|f| f(id, args))
    }

    /// Translate the validation messages of `errors` into this locale: the built-in messages
    /// (`blank`, `too_short`, ..: ids `onrush-<key>`) and the app messages that carry a key
    /// (`ValidationErrors::add_message`, `Error::invalid_key`). A message that the catalogue
    /// lacks keeps its English default. The field names and the order stay the same.
    pub fn localize_errors(&self, errors: &ValidationErrors) -> ValidationErrors {
        errors.localized_messages(
            |key, args| {
                let id = format!("onrush-{}", key.replace('_', "-"));
                match &self.messages {
                    Some(f) => f(&id, args),
                    None => (self.translate)(key).map(|text| substitute(&text, args)),
                }
            },
            |id, args| self.message(id, args),
        )
    }

    /// The reason of a `403` in this locale: the translation of a keyed refusal
    /// (`Access::deny_with_key`), else the plain reason. `None` for any other error.
    pub fn refusal_reason(&self, error: &Error) -> Option<String> {
        match error.refusal_key() {
            Some(m) => {
                let args: Vec<(&str, &str)> = m
                    .args()
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                Some(
                    self.message(m.key(), &args)
                        .unwrap_or_else(|| m.default_text().to_string()),
                )
            }
            None => error.refusal_reason().map(str::to_string),
        }
    }

    /// The language tag, for `<html lang="...">`.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// `true` when a locale resolver chose this locale for the request. The default locale (no
    /// resolver) is not resolved: dates and numbers keep their English output.
    pub(crate) fn is_resolved(&self) -> bool {
        self.resolved
    }

    /// Translate `key`; `None` when the app has no translation for it. A miss is not reported
    /// when the locale has a probe ([`with_probe`](Self::with_probe)): use it for a key that
    /// has a fallback key.
    pub fn try_t(&self, key: &str) -> Option<String> {
        match &self.probe {
            Some(probe) => probe(key),
            None => (self.translate)(key),
        }
    }

    /// Translate `key`, falling back to `fallback` (onrush's English default) when
    /// the app has no translation for it.
    pub fn t(&self, key: &str, fallback: &str) -> String {
        self.translation(key)
            .unwrap_or_else(|| fallback.to_string())
    }

    /// The translation of `key` in the catalogue of the app, or `None` when it has none.
    pub(crate) fn translation(&self, key: &str) -> Option<String> {
        (self.translate)(key)
    }

    /// [`t`](Self::t) followed by a plain `{name}` substitution for each of
    /// `args`. The substitution runs on the translated text, so a translation
    /// may place (or omit) each placeholder wherever its grammar needs it.
    ///
    /// The substitution is one pass over the translated text. A value is never read again, so
    /// a value that holds `{name}` (a record label, a refusal reason) prints as it is.
    pub fn t_with(&self, key: &str, fallback: &str, args: &[(&str, &str)]) -> String {
        substitute(&self.t(key, fallback), args)
    }
}

/// A plain `{name}` substitution, in one pass over `text`.
fn substitute(text: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let hit = after.find('}').and_then(|close| {
            let name = &after[..close];
            args.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, value)| (close, *value))
        });
        match hit {
            Some((close, value)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

impl Default for ErrorLocale {
    /// English, untranslated — what every request gets until an app installs
    /// [`ErrorPages::locale`](crate::error_pages::ErrorPages::locale).
    fn default() -> Self {
        ErrorLocale {
            resolved: false,
            ..ErrorLocale::new("en", |_| None)
        }
    }
}

/// Decide whether a request wants JSON error bodies, from its `Accept` header.
/// An explicit `application/json` wins, an explicit `text/html` wins next, and
/// anything else (missing header, `*/*`) falls back to `default_json` — which the
/// browser pipeline sets to `false` and the API pipeline to `true`.
pub(crate) fn prefers_json(accept: Option<&str>, default_json: bool) -> bool {
    match accept {
        Some(a) if a.contains("application/json") => true,
        Some(a) if a.contains("text/html") => false,
        _ => default_json,
    }
}

/// Re-render an error response in the format the request asked for.
///
/// `IntoResponse` can't see the request, so [`onrush_core::Error`] renders a
/// minimal page and attaches [`ErrorContext`]; the pipelines call this with the
/// request's `Accept` header and negotiated `locale` to swap in the full styled
/// HTML page or the JSON envelope. Responses without an `ErrorContext` (success,
/// or an [`ApiError`] which already chose its format) pass through untouched.
pub(crate) fn renegotiate(
    accept: Option<&str>,
    default_json: bool,
    resp: Response,
    locale: &ErrorLocale,
) -> Response {
    let Some(ErrorContext(err)) = resp.extensions().get::<ErrorContext>() else {
        return resp;
    };
    let err = err.clone();
    let mut new_resp = if prefers_json(accept, default_json) {
        render_error_json(&err, locale)
    } else {
        render_error_html(&err, locale)
    };
    new_resp.extensions_mut().insert(ErrorContext(err));
    new_resp
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        ApiError(e)
    }
}

/// The name onrush's built-in error page is registered under in [`error_env`].
const ERROR_TEMPLATE_NAME: &str = "onrush:error";

/// The styled framework error page, as a minijinja template — one shape that serves
/// the plain error, the validation list, and the dev panic page (each passes only the
/// context fields it needs; missing fields render nothing). `stylesheet` and `back_onclick`
/// are trusted constants injected with `| safe`; everything else (messages, field
/// names, dev detail) is auto-escaped, which matters because an error message can
/// carry user input.
const ERROR_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="{{ lang }}">
  <head>
    <meta charset="utf-8">
    <title>{{ title }}</title>
    {{ stylesheet | safe }}
  </head>
  <body><main class="container">
    <h1>{{ heading }}</h1>
    {% if message %}<p>{{ message }}</p>{% endif %}
    {% if errors %}<ul class="field-errors">{% for e in errors %}<li><b>{{ e.field }}</b> {{ e.message }}</li>{% endfor %}</ul>{% endif %}
    {% if note %}<p>{{ note }}</p>{% endif %}
    {% if detail %}<p><em>Development detail (hidden in production):</em></p><pre class="error-detail">{{ detail }}</pre>{% endif %}
    {% if hints %}<p><em>Hints:</em></p><ul>{% for h in hints %}<li>{{ h }}</li>{% endfor %}</ul>{% endif %}
    {% if back_onclick %}<p><a href="{{ back_href }}" onclick="{{ back_onclick | safe }}">{{ back_text }}</a></p>{% else %}<p><a href="{{ back_href }}">{{ back_text }}</a></p>{% endif %}
  </main></body>
</html>
"#;

/// A self-contained [`Environment`] holding the error page template, with forced
/// escape-by-default. Self-contained on purpose: error pages must render even when an
/// app's own template engine was never configured (e.g. a 500 during boot).
fn error_env() -> &'static Environment<'static> {
    static ENV: OnceLock<Environment<'static>> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut env = onrush_view::templating::base_environment();
        env.add_template(ERROR_TEMPLATE_NAME, ERROR_TEMPLATE)
            .expect("onrush's built-in error template compiles");
        env
    })
}

/// Render the error template with `ctx` to an HTML [`Response`] with `status`. A
/// render failure degrades to a minimal page rather than panicking inside the error
/// path.
fn render_page<S: Serialize>(status: StatusCode, ctx: S) -> Response {
    let html = onrush_view::templating::render_to_string(error_env(), ERROR_TEMPLATE_NAME, ctx)
        .unwrap_or_else(|e| {
            tracing::error!("onrush error page failed to render: {e}");
            "<!DOCTYPE html><title>Error</title><h1>Error</h1>".to_string()
        });
    let mut response = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response();
    *response.status_mut() = status;
    response
}

/// `(title, heading)` for a status page: the heading is `status_<code>` from the
/// locale (English reason phrase as fallback); the title is the numeric code
/// followed by the heading.
pub(crate) fn status_texts(status: StatusCode, locale: &ErrorLocale) -> (String, String) {
    let heading = locale.t(
        &format!("status_{}", status.as_u16()),
        status.canonical_reason().unwrap_or("Error"),
    );
    (format!("{} {}", status.as_u16(), heading), heading)
}

/// Render the full styled HTML error page (the one with the framework CSS). Does
/// not log — the `IntoResponse` impls do that exactly once.
///
/// The heading is the status' translatable `status_<code>` copy (falling back to
/// the English reason phrase); the `<title>` keeps the numeric prefix
/// (`"404 Nie znaleziono"`). The message is the error's own text without the
/// English variant prefix ("not found: ...").
pub(crate) fn render_error_html(err: &Error, locale: &ErrorLocale) -> Response {
    let status = status_of(err);
    let (title, heading) = status_texts(status, locale);
    let stylesheet = onrush_view::layout::stylesheet_html();
    let lang = locale.tag().to_string();
    match err {
        // The default page for an unhandled validation error (a handler that just
        // `?`s it): a 422 listing every field error, with a way back so it's not a
        // dead end.
        Error::Validation(errors) => {
            // The same messages as a derived page: built-in and keyed ones in the locale.
            let errors = locale.localize_errors(errors);
            let items: Vec<_> = errors
                .iter()
                .flat_map(|(field, messages)| {
                    messages
                        .iter()
                        .map(move |message| context! { field => field, message => message })
                })
                .collect();
            render_page(
                status,
                context! {
                    title => title,
                    heading => locale.t("please_fix_the_following", "Please fix the following"),
                    errors => items,
                    note => locale.t("input_not_saved", "Your input was not saved."),
                    back_href => "#",
                    back_text => locale.t("go_back", "← Go back"),
                    back_onclick => "history.back();return false",
                    stylesheet => stylesheet,
                    lang => lang,
                },
            )
        }
        // In development, show the real error so debugging isn't blind; in production,
        // only the public message ever reaches the client.
        other => {
            let detail: Option<String> = if dev_mode() && !other.is_public() {
                Some(other.to_string())
            } else {
                None
            };
            render_page(
                status,
                context! {
                    title => title,
                    heading => heading,
                    message => locale
                        .refusal_reason(other)
                        .filter(|_| other.refusal_key().is_some())
                        .unwrap_or_else(|| public_html_message(other, locale)),
                    detail => detail,
                    back_href => "/",
                    back_text => locale.t("back_home", "← Back home"),
                    stylesheet => stylesheet,
                    lang => lang,
                },
            )
        }
    }
}

/// An error wrapper that always renders as a JSON envelope, regardless of the
/// request's `Accept` header. With one `Result` this is rarely needed — under
/// [`api_pipeline`](crate::middleware::api_pipeline) plain `Error`s already render
/// as JSON — but it remains the explicit opt-out from content negotiation.
#[derive(Debug)]
pub struct ApiError(pub Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if !self.0.is_public() {
            tracing::error!(error = %self.0, "request failed");
        }
        // `IntoResponse` has no request access, so this direct render (unlike the
        // pipeline's `renegotiate` call) always renders in English — the same
        // constraint `onrush_core::Error`'s own `IntoResponse` impl has.
        render_error_json(&self.0, &ErrorLocale::default())
    }
}

/// Render the JSON envelope: `{"code": "validation", "errors": {...}}` for validation
/// (per-field arrays), `{"code": "not_found", "error": "the post"}` for everything
/// else (`code` is [`ErrorKind::as_str`]; `error` has no English variant prefix).
/// Does not log.
pub(crate) fn render_error_json(err: &Error, locale: &ErrorLocale) -> Response {
    let status = status_of(err);
    let body = match err {
        Error::Validation(errors) => {
            serde_json::json!({ "code": ErrorKind::Validation.as_str(), "errors": errors })
        }
        other => serde_json::json!({
            "code": ErrorKind::of(other).as_str(),
            "error": public_html_message(other, locale),
        }),
    };
    (status, Json(body)).into_response()
}

/// Render a status-only error page or envelope (404/405/429 — statuses whose
/// copy is the framework's own words, not an [`Error`] variant's `Display`, which
/// would prefix it with "bad request: " / "not found: "). The page title follows
/// `status`; `message` is shown as-is; `kind` is the JSON envelope's `code`.
pub(crate) fn render_status_response(
    status: StatusCode,
    message: String,
    json: bool,
    kind: ErrorKind,
    locale: &ErrorLocale,
) -> Response {
    if json {
        let body = serde_json::json!({ "code": kind.as_str(), "error": message });
        return (status, Json(body)).into_response();
    }
    let (title, heading) = status_texts(status, locale);
    render_page(
        status,
        context! {
            title => title,
            heading => heading,
            message => message,
            back_href => "/",
            back_text => locale.t("back_home", "← Back home"),
            stylesheet => onrush_view::layout::stylesheet_html(),
            lang => locale.tag().to_string(),
        },
    )
}

/// A response that asks the error-page renderer to draw `page`: the status, a
/// [`PendingErrorPage`] extension, and a plain English page as the body for
/// callers that run without the renderer (a bare axum router). Both render
/// points replace that body with the negotiated, localised page.
pub(crate) fn pending_response(page: PendingErrorPage) -> Response {
    let fallback = page
        .args
        .iter()
        .fold(page.fallback.to_string(), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        });
    let mut response = render_status_response(
        page.status,
        fallback,
        false,
        page.kind,
        &ErrorLocale::default(),
    );
    response.extensions_mut().insert(page);
    response
}

/// A request-body rejection from an extractor, drawn by the error-page renderer:
/// `413` when `status` is `413`, a malformed-body `400` otherwise.
pub(crate) fn body_rejection(status: StatusCode) -> Response {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        pending_response(PendingErrorPage::new(
            status,
            ErrorKind::PayloadTooLarge,
            "body_too_large",
            "The request body is too large.",
        ))
    } else {
        pending_response(PendingErrorPage::new(
            StatusCode::BAD_REQUEST,
            ErrorKind::BadRequest,
            "malformed_form_data",
            "malformed form data",
        ))
    }
}

/// A `400` for a form body that does not parse, drawn by the error-page renderer.
pub(crate) fn malformed_form() -> Response {
    body_rejection(StatusCode::BAD_REQUEST)
}

/// A byte count for people: `64 bytes`, `1.5 KB`, `10 MB`.
pub(crate) fn human_bytes(n: usize) -> String {
    const KB: f64 = 1024.0;
    let n_f = n as f64;
    let (value, unit) = if n_f >= KB * KB * KB {
        (n_f / (KB * KB * KB), "GB")
    } else if n_f >= KB * KB {
        (n_f / (KB * KB), "MB")
    } else if n_f >= KB {
        (n_f / KB, "KB")
    } else {
        return format!("{n} bytes");
    };
    let text = format!("{value:.1}");
    format!("{} {unit}", text.strip_suffix(".0").unwrap_or(&text))
}

/// The public message for an empty framework 404/405/501.
pub(crate) fn empty_rejection_message(status: StatusCode, locale: &ErrorLocale) -> String {
    if status == StatusCode::NOT_FOUND {
        locale.t("page_not_found", "Page not found.")
    } else if status == StatusCode::NOT_IMPLEMENTED {
        locale.t("not_implemented", "This action is not implemented.")
    } else {
        locale.t("method_not_allowed", "Method not allowed.")
    }
}

/// Restyle an empty-bodied framework `404`/`405` (or `501` from an unimplemented
/// controller action) — what axum emits for an
/// unmatched URL or a wrong method, which no pipeline sees an [`Error`] for —
/// through the negotiated error page (HTML, or the JSON envelope when the client
/// asks for it; `default_json` is the pipeline's default for `*/*`/no `Accept`).
/// This keys on status and an exactly-empty body only, so an empty `404`/`405`/`501`
/// returned by an app's own handler (a bare `StatusCode::NOT_FOUND`) is restyled too;
/// return a non-empty body to keep it.
/// Anything else, including a response that already carries an [`ErrorContext`]
/// or a body, passes through untouched. Only the body and its `Content-Type` /
/// `Content-Length` are replaced: every other header (security headers, request
/// id, `Allow`, CORS, handler headers) and the extensions are kept.
pub(crate) fn style_empty_rejection<L: std::borrow::Borrow<ErrorLocale>>(
    accept: Option<&str>,
    default_json: bool,
    locale: impl FnOnce() -> L,
    resp: Response,
) -> Response {
    use axum::body::HttpBody;
    let status = resp.status();
    if !matches!(
        status,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) || resp.extensions().get::<ErrorContext>().is_some()
        || resp.body().size_hint().exact() != Some(0)
    {
        return resp;
    }
    let locale = locale();
    let locale: &ErrorLocale = locale.borrow();
    let message = empty_rejection_message(status, locale);
    let kind = match status {
        StatusCode::NOT_FOUND => ErrorKind::NotFound,
        StatusCode::METHOD_NOT_ALLOWED => ErrorKind::MethodNotAllowed,
        _ => ErrorKind::NotImplemented,
    };
    let styled = render_status_response(
        status,
        message,
        prefers_json(accept, default_json),
        kind,
        locale,
    );
    let (mut parts, _) = resp.into_parts();
    let (styled_parts, body) = styled.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CONTENT_TYPE);
    for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH] {
        if let Some(v) = styled_parts.headers.get(&name) {
            parts.headers.insert(name, v.clone());
        }
    }
    Response::from_parts(parts, body)
}

/// The custom panic responder behind [`Onrush::harden`](crate::Onrush::harden)'s
/// `CatchPanicLayer`: in development it renders the panic message on the styled
/// error page (with targeted hints for the classic Toasty boot mistakes); in
/// production it stays a generic `500` — the payload is logged, never sent.
#[derive(Clone, Copy, Debug, Default)]
pub struct PanicResponder;

impl tower_http::catch_panic::ResponseForPanic for PanicResponder {
    type ResponseBody = axum::body::Body;

    fn response_for_panic(
        &mut self,
        err: Box<dyn std::any::Any + Send + 'static>,
    ) -> axum::http::Response<Self::ResponseBody> {
        let detail = if let Some(s) = err.downcast_ref::<String>() {
            s.clone()
        } else if let Some(s) = err.downcast_ref::<&str>() {
            (*s).to_string()
        } else {
            "panic payload of unknown type".to_string()
        };
        tracing::error!(panic = %detail, "handler panicked");

        if !dev_mode() {
            // No request access here, so the page is drawn later: the app's 500
            // page or the built-in one, in the visitor's locale, as JSON when the
            // client asked for it. The payload never reaches the response.
            return pending_response(PendingErrorPage::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorKind::Panic,
                "something_went_wrong",
                "Something went wrong on our end.",
            ));
        }

        // Development: surface the panic where the developer is looking, with
        // remediation for the panics newcomers actually hit.
        let mut hints: Vec<&str> = Vec::new();
        if detail.contains("invalid model ID") {
            hints.push(
                "a model was used without being registered — add `.register::<YourModel>()` \
                 to `Repo::builder()`",
            );
        }
        if detail.contains("no such table") {
            hints.push(
                "the table doesn't exist yet — call `repo.sync_schema().await?` after \
                 `connect`, or reset the dev database file",
            );
        }
        if detail.contains("has no column named") {
            hints.push(
                "the model changed after the table was created — migrate or reset the dev \
                 database (delete the .db file) so `sync_schema` can recreate it",
            );
        }

        // An empty `hints` list is falsy in the template, so the Hints block is
        // skipped when there's nothing to add.
        //
        // English only: `ResponseForPanic` gets no request access (a hard
        // constraint of the `tower_http` trait it implements), so there is no
        // locale to negotiate here — this is a developer-facing dev-mode panic
        // page, not end-user copy.
        render_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            context! {
                title => "500 Internal Server Error",
                heading => "500 Internal Server Error",
                message => "The handler panicked.",
                detail => detail,
                hints => hints,
                back_href => "/",
                back_text => "← Back home",
                stylesheet => onrush_view::layout::stylesheet_html(),
                lang => "en",
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use onrush_core::error::MessageKey;

    async fn body_string(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn plain_error_renders_status_and_message() {
        // The unified path: a core Error is itself a response.
        let resp = Error::not_found("the post").into_response();
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("404"));
        assert!(body.contains("the post"));
    }

    #[test]
    fn status_error_maps_known_4xx_to_variant() {
        assert_eq!(status_error(StatusCode::FORBIDDEN, "x").status_code(), 403);
        assert_eq!(
            status_error(StatusCode::BAD_REQUEST, "x").status_code(),
            400
        );
        assert_eq!(status_error(StatusCode::NOT_FOUND, "x").status_code(), 404);
        assert_eq!(
            status_error(StatusCode::UNAUTHORIZED, "x").status_code(),
            401
        );
        assert_eq!(status_error(StatusCode::CONFLICT, "x").status_code(), 409);
        assert_eq!(
            status_error(StatusCode::PAYLOAD_TOO_LARGE, "x").status_code(),
            413
        );
    }

    #[test]
    fn status_error_422_is_a_base_validation_error() {
        let err = status_error(StatusCode::UNPROCESSABLE_ENTITY, "broken");
        assert_eq!(err.status_code(), 422);
        match err {
            Error::Validation(errors) => {
                assert_eq!(
                    errors.get(ValidationErrors::BASE).unwrap(),
                    &["broken".to_string()]
                );
            }
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn status_error_5xx_and_unknown_become_internal_not_400() {
        // Regression (L5): these used to silently downgrade to a *public* 400.
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let err = status_error(status, "secret detail");
            assert_eq!(err.status_code(), 500, "{status} must stay a server error");
            assert!(!err.is_public(), "{status} message must not become public");
        }
        // Unmapped 4xx stays a (public) client error.
        assert_eq!(
            status_error(StatusCode::IM_A_TEAPOT, "x").status_code(),
            400
        );
    }

    #[tokio::test]
    async fn internal_error_message_is_hidden_in_html() {
        let resp = Error::internal("db password leaked").into_response();
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.contains("db password leaked"));
        assert!(body.contains("Something went wrong"));
    }

    #[tokio::test]
    async fn internal_error_message_is_hidden_in_styled_html_too() {
        let resp = render_error_html(
            &Error::internal("db password leaked"),
            &ErrorLocale::default(),
        );
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.contains("db password leaked"));
        assert!(body.contains("Something went wrong"));
    }

    #[tokio::test]
    async fn json_envelope_has_a_machine_code_for_every_error_variant() {
        let loc = ErrorLocale::default();
        let mut errs = ValidationErrors::new();
        errs.add("title", "can't be blank");
        for (err, body) in [
            (
                Error::bad_request("nope"),
                r#"{"code":"bad_request","error":"nope"}"#,
            ),
            (
                Error::Unauthorized("sign in".into()),
                r#"{"code":"unauthorized","error":"sign in"}"#,
            ),
            (
                Error::forbidden("no"),
                r#"{"code":"forbidden","error":"no"}"#,
            ),
            (
                Error::NotFound("the post".into()),
                r#"{"code":"not_found","error":"the post"}"#,
            ),
            (
                Error::Conflict("taken".into()),
                r#"{"code":"conflict","error":"taken"}"#,
            ),
            (
                Error::PayloadTooLarge("too big".into()),
                r#"{"code":"payload_too_large","error":"too big"}"#,
            ),
            (
                Error::ServiceUnavailable("busy".into()),
                r#"{"code":"service_unavailable","error":"busy"}"#,
            ),
            (
                Error::internal("db password"),
                r#"{"code":"internal","error":"Something went wrong on our end."}"#,
            ),
            (
                Error::Validation(errs),
                r#"{"code":"validation","errors":{"title":["can't be blank"]}}"#,
            ),
        ] {
            let (_, json) = body_string(render_error_json(&err, &loc)).await;
            assert_eq!(json, body);
        }
    }

    #[tokio::test]
    async fn json_status_responses_carry_their_machine_codes() {
        // These statuses have no `Error` variant: the framework renders them through
        // `render_status_response` with an `ErrorKind`, which supplies the JSON `code`.
        let loc = ErrorLocale::default();
        for (status, kind, code) in [
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorKind::Timeout,
                "timeout",
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                ErrorKind::TooManyRequests,
                "too_many_requests",
            ),
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                ErrorKind::UnsupportedMediaType,
                "unsupported_media_type",
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorKind::ServiceUnavailable,
                "service_unavailable",
            ),
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorKind::PayloadTooLarge,
                "payload_too_large",
            ),
        ] {
            let resp = render_status_response(status, "msg".into(), true, kind, &loc);
            let (got, json) = body_string(resp).await;
            assert_eq!(got, status);
            assert_eq!(json, format!(r#"{{"code":"{code}","error":"msg"}}"#));
        }
        // And the two that do come from an `Error` go through `render_error_json`.
        let (_, json) = body_string(render_error_json(
            &Error::ServiceUnavailable("x".into()),
            &loc,
        ))
        .await;
        assert!(json.contains(r#""code":"service_unavailable""#));
    }

    #[test]
    fn t_with_fills_each_placeholder_once() {
        let locale = ErrorLocale::default();
        // A value that holds another placeholder is not filled again.
        assert_eq!(
            locale.t_with(
                "k",
                "{reason} ({count})",
                &[("reason", "a {count} b"), ("count", "3")]
            ),
            "a {count} b (3)"
        );
        // An unknown placeholder and a lone brace stay as they are.
        assert_eq!(locale.t_with("k", "{x} { {y", &[("y", "1")]), "{x} { {y");
        assert_eq!(locale.t_with("k", "{y}{y}", &[("y", "é")]), "éé");
    }

    #[test]
    fn locale_signals_join_every_cookie_header() {
        // HTTP/2 may split the cookies of one request over several `cookie` fields.
        let uri: axum::http::Uri = "/".parse().unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.append(header::COOKIE, "_rush_session=abc".parse().unwrap());
        headers.append(header::COOKIE, "locale=pl".parse().unwrap());
        let signals = LocaleSignals::from_parts(&uri, &headers);
        assert_eq!(
            signals.cookie.as_deref(),
            Some("_rush_session=abc; locale=pl")
        );
    }

    #[test]
    fn locale_signals_carry_path_and_host() {
        let uri: axum::http::Uri = "/pl/cart?locale=pl".parse().unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::HOST, "sklep.example:8080".parse().unwrap());
        let signals = LocaleSignals::from_parts(&uri, &headers);
        assert_eq!(signals.path.as_deref(), Some("/pl/cart"));
        assert_eq!(signals.host.as_deref(), Some("sklep.example:8080"));
        assert_eq!(signals.query.as_deref(), Some("locale=pl"));

        // No Host header: fall back to the URI's authority, else None.
        let bare = LocaleSignals::from_parts(&uri, &axum::http::HeaderMap::new());
        assert_eq!(bare.host, None);
        let abs: axum::http::Uri = "http://shop.example/x".parse().unwrap();
        let from_uri = LocaleSignals::from_parts(&abs, &axum::http::HeaderMap::new());
        assert_eq!(from_uri.host.as_deref(), Some("shop.example"));
    }

    #[tokio::test]
    async fn api_error_is_json() {
        let resp = ApiError(Error::bad_request("nope")).into_response();
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("\"error\""));
        assert!(body.contains("nope"));
    }

    #[tokio::test]
    async fn api_validation_error_lists_fields() {
        let mut errs = ValidationErrors::new();
        errs.add("title", "can't be blank");
        let resp = ApiError(Error::Validation(errs)).into_response();
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("\"errors\""));
        assert!(body.contains("title"));
    }

    #[tokio::test]
    async fn validation_page_lists_fields_and_offers_a_way_back() {
        // L6: the default 422 page must not be a dead end.
        let mut errs = ValidationErrors::new();
        errs.add("title", "can't be blank");
        errs.add("body", "is too short");
        let resp = render_error_html(&Error::Validation(errs), &ErrorLocale::default());
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("title"));
        assert!(body.contains("is too short"));
        assert!(body.contains("history.back()"));
        assert!(body.contains("Your input was not saved."));
    }

    #[tokio::test]
    async fn payload_too_large_renders_the_styled_413_page() {
        // Previously 413 had no `Error` variant and so stayed a bare, unstyled
        // response — see `Error::PayloadTooLarge` and `reject()` in `middleware.rs`.
        let resp = render_error_html(
            &Error::payload_too_large("form body too large"),
            &ErrorLocale::default(),
        );
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(body.contains("413"), "{body}");
        assert!(body.contains("form body too large"), "{body}");
        assert!(body.contains("Back home"), "{body}");
    }

    #[test]
    fn accept_header_negotiation() {
        // Explicit JSON wins, explicit HTML wins next, otherwise the default rules.
        assert!(prefers_json(Some("application/json"), false));
        assert!(!prefers_json(Some("text/html,application/xhtml+xml"), true));
        assert!(!prefers_json(Some("*/*"), false));
        assert!(prefers_json(Some("*/*"), true));
        assert!(!prefers_json(None, false));
        assert!(prefers_json(None, true));
    }

    #[tokio::test]
    async fn renegotiate_rerenders_a_core_error_as_json() {
        let resp = Error::not_found("the post").into_response();
        let resp = renegotiate(
            Some("application/json"),
            false,
            resp,
            &ErrorLocale::default(),
        );
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("\"error\""));
        assert!(body.contains("the post"));
    }

    #[tokio::test]
    async fn renegotiate_leaves_explicit_format_wrappers_alone() {
        // ApiError chose JSON on purpose; an HTML-preferring Accept must not flip it.
        let resp = ApiError(Error::bad_request("nope")).into_response();
        let resp = renegotiate(Some("text/html"), false, resp, &ErrorLocale::default());
        let (_, body) = body_string(resp).await;
        assert!(body.contains("\"error\""));
    }

    #[test]
    fn t_with_substitutes_after_translating() {
        let en = ErrorLocale::default();
        assert_eq!(
            en.t_with(
                "k",
                "max {limit} for {what}",
                &[("limit", "5 MB"), ("what", "files")]
            ),
            "max 5 MB for files"
        );
        let pl = ErrorLocale::new("pl", |k| (k == "k").then(|| "limit: {limit}".to_string()));
        assert_eq!(
            pl.t_with("k", "max {limit}", &[("limit", "5 MB")]),
            "limit: 5 MB"
        );
        // An unknown placeholder is left alone.
        assert_eq!(en.t_with("k", "a {b}", &[("c", "x")]), "a {b}");
    }

    #[test]
    fn human_bytes_picks_a_unit() {
        assert_eq!(human_bytes(64), "64 bytes");
        assert_eq!(human_bytes(1024), "1 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(10 * 1024 * 1024), "10 MB");
    }

    #[tokio::test]
    async fn panic_responder_is_generic_in_production() {
        use tower_http::catch_panic::ResponseForPanic;
        let resp = PanicResponder.response_for_panic(Box::new("kaboom secret".to_string()));
        let (status, body) = body_string(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.contains("kaboom secret"));
    }

    async fn body_of(resp: Response) -> String {
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&b).into_owned()
    }

    #[tokio::test]
    async fn empty_404_and_405_are_restyled_and_keep_every_header() {
        let loc = || ErrorLocale::default();
        let empty = |status: StatusCode| {
            let mut r = Response::new(axum::body::Body::empty());
            *r.status_mut() = status;
            let h = r.headers_mut();
            h.insert(header::ALLOW, axum::http::HeaderValue::from_static("GET"));
            h.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                axum::http::HeaderValue::from_static("nosniff"),
            );
            h.insert(
                "x-frame-options",
                axum::http::HeaderValue::from_static("DENY"),
            );
            h.insert(
                header::CONTENT_LENGTH,
                axum::http::HeaderValue::from_static("0"),
            );
            r
        };
        let html = style_empty_rejection(None, false, loc, empty(StatusCode::NOT_FOUND));
        assert_eq!(html.status(), StatusCode::NOT_FOUND);
        assert_eq!(html.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(html.headers()["x-frame-options"], "DENY");
        let body = body_of(html).await;
        assert!(body.contains("404 Not Found"), "{body}");
        assert!(body.contains("Page not found."), "{body}");
        assert!(!body.contains("not found: "), "{body}");

        let json = style_empty_rejection(
            Some("application/json"),
            false,
            loc,
            empty(StatusCode::METHOD_NOT_ALLOWED),
        );
        assert_eq!(json.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(json.headers().get(header::ALLOW).unwrap(), "GET");
        assert_eq!(json.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            body_of(json).await,
            r#"{"code":"method_not_allowed","error":"Method not allowed."}"#
        );

        // API default: no Accept -> JSON.
        let api = style_empty_rejection(None, true, loc, empty(StatusCode::NOT_FOUND));
        assert_eq!(api.headers()[header::CONTENT_TYPE], "application/json");

        // A body, or another status, is left alone.
        let mut with_body = Response::new(axum::body::Body::from("custom"));
        *with_body.status_mut() = StatusCode::NOT_FOUND;
        let out = style_empty_rejection(None, false, loc, with_body);
        assert_eq!(body_of(out).await, "custom");
        let nope = style_empty_rejection(
            Some("application/json"),
            false,
            loc,
            empty(StatusCode::NOT_IMPLEMENTED),
        );
        assert_eq!(nope.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            body_of(nope).await,
            r#"{"code":"not_implemented","error":"This action is not implemented."}"#
        );
        let ok = style_empty_rejection(None, false, loc, empty(StatusCode::OK));
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn status_response_titles_and_words_follow_the_status() {
        let resp = render_status_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please slow down.".into(),
            false,
            ErrorKind::TooManyRequests,
            &ErrorLocale::default(),
        );
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = body_of(resp).await;
        assert!(body.contains("429 Too Many Requests"), "{body}");
        assert!(!body.contains("400 Bad Request"));
        assert!(!body.contains("bad request"));
    }

    #[tokio::test]
    async fn html_and_json_show_the_detail_without_the_variant_prefix() {
        let err = Error::not_found("the post");
        let (_, body) = body_string(render_error_html(&err, &ErrorLocale::default())).await;
        assert!(body.contains("the post"), "{body}");
        assert!(!body.contains("not found: "), "{body}");
        assert!(body.contains("<h1>Not Found</h1>"), "{body}");
        assert!(body.contains("<title>404 Not Found</title>"), "{body}");

        let (_, json) = body_string(render_error_json(&err, &ErrorLocale::default())).await;
        assert_eq!(json, r#"{"code":"not_found","error":"the post"}"#);
    }

    #[tokio::test]
    async fn status_heading_is_translated_and_title_keeps_the_numeric_prefix() {
        let locale = ErrorLocale::new("pl", |key| {
            (key == "status_404").then(|| "Nie znaleziono".to_string())
        });
        let (_, body) =
            body_string(render_error_html(&Error::not_found("the post"), &locale)).await;
        assert!(body.contains("<h1>Nie znaleziono</h1>"), "{body}");
        assert!(body.contains("<title>404 Nie znaleziono</title>"), "{body}");
        assert!(body.contains("the post"), "{body}");

        let resp = render_status_response(
            StatusCode::NOT_FOUND,
            "x".into(),
            false,
            ErrorKind::NotFound,
            &locale,
        );
        let body = body_of(resp).await;
        assert!(body.contains("<h1>Nie znaleziono</h1>"), "{body}");
    }

    /// A Polish locale with a lookup of full catalogue ids, as `error_pages_locale` builds it.
    fn polish_messages() -> ErrorLocale {
        ErrorLocale::new("pl", |_| None).with_messages(|id, args| match id {
            "onrush-blank" => Some("nie może być puste".to_string()),
            "tickets-closed" => Some("Zamknięte.".to_string()),
            "tickets-bad" => Some(format!(
                "Zły tytuł: {}",
                args.iter().find(|(n, _)| *n == "title").map_or("", |a| a.1)
            )),
            _ => None,
        })
    }

    #[tokio::test]
    async fn the_built_in_page_localizes_field_errors_and_a_keyed_refusal() {
        let locale = polish_messages();
        let mut errs = ValidationErrors::new();
        errs.add_keyed("title", "blank", vec![], "can't be blank");
        // An argument can hold user input: the page escapes it.
        errs.add_message(
            "title",
            MessageKey::new("tickets-bad", "Bad title.").arg("title", "<script>x</script>"),
        );
        let (status, body) =
            body_string(render_error_html(&Error::Validation(errs.clone()), &locale)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("nie może być puste"), "{body}");
        assert!(!body.contains("can't be blank"), "{body}");
        assert!(body.contains("Zły tytuł: &lt;script&gt;"), "{body}");
        assert!(!body.contains("<script>x"), "{body}");

        let refusal = Error::forbidden_key(MessageKey::new("tickets-closed", "Closed."));
        let (status, body) = body_string(render_error_html(&refusal, &locale)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("Zamknięte."), "{body}");
        assert!(!body.contains("Closed."), "{body}");

        // JSON is a machine edge: English text, the same code, under the same locale.
        let (_, json) = body_string(render_error_json(&refusal, &locale)).await;
        assert_eq!(json, r#"{"code":"forbidden","error":"Closed."}"#);
        let (_, json) = body_string(render_error_json(&Error::Validation(errs), &locale)).await;
        assert!(json.contains("can't be blank"), "{json}");
    }
}
