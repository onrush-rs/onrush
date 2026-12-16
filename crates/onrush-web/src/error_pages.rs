//! Per-app, request-aware error pages.
//!
//! Every HTML error page the framework renders (a `?`-bubbled [`Error`], a CSRF
//! rejection, axum's own empty 404/405/501) goes through one function that tries,
//! in order:
//!
//! 1. the app's [`ErrorPages::render`], installed with
//!    [`Onrush::error_pages`](crate::Onrush::error_pages);
//! 2. the app's `errors/{status}.html` template, then `errors/default.html`;
//! 3. onrush's built-in page.
//!
//! JSON clients keep getting the framework's JSON envelope.
//!
//! # Templates
//!
//! The template context is the layout chrome (`csrf`, `csp_nonce`, assets, flash:
//! exactly what [`page_template`](crate::response::page_template) provides) plus
//! `status` (number), `kind` (e.g. `"not_found"`), `title`, `heading`, `message`
//! and `errors` (a list of `{field, message}`, empty unless the error is a
//! validation failure). `detail` is the real error text in development for a
//! non-public error and `none` otherwise (never in production); render it only
//! inside `{% if detail %}`. Because the chrome is spread in, `{% extends "onrush:layout" %}`
//! and an app's own layout both work.
//!
//! Pages rendered outside the session pipeline (an unmatched URL that no
//! pipeline saw) have no session: `csrf`, `csp_nonce` and the flash are empty,
//! and no `Content-Security-Policy` header is sent for them, so error templates
//! must not rely on inline scripts.
//!
//! # htmx requests
//!
//! An htmx request that is not boosted and not a history restore gets a
//! fragment: [`ErrorPages::render`] (see [`ErrorRequest::wants_fragment`]), then
//! `errors/_{status}.html` and `errors/_default.html`, then a built-in
//! `role="alert"` banner, sent with `HX-Retarget` ([`ErrorPages::htmx_target`],
//! default `#rush-flash`) and `HX-Reswap: innerHTML`. The error status is kept.
//!
//! # Locale
//!
//! [`ErrorPages::locale`], then English. It is resolved lazily, only when something is actually rendered.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use minijinja::context;

use onrush_core::Error;
use onrush_core::error::{ErrorContext, ErrorKind, PendingErrorPage, ValidationErrors};

use crate::error::{ErrorLocale, LocaleSignals, prefers_json};
use crate::session::Session;
use crate::state::AppState;

/// The parts of the request an error page may depend on: captured once by the
/// outermost layer (before any routing or `nest` rewrites the URI) and shared.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RequestHead {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
}

impl RequestHead {
    pub(crate) fn from_request(req: &axum::extract::Request) -> Self {
        RequestHead {
            method: req.method().clone(),
            uri: req.uri().clone(),
            headers: req.headers().clone(),
        }
    }

    /// A head for a request that did not come through the error pipeline, e.g. a
    /// handler outside it (the MCP consent page) resolving its locale with
    /// [`resolve_locale`].
    pub fn new(method: Method, uri: Uri, headers: HeaderMap) -> Self {
        RequestHead {
            method,
            uri,
            headers,
        }
    }

    /// The raw locale signals (query, cookie, `Accept-Language`, path, `Host`) of this request.
    pub fn locale_signals(&self) -> LocaleSignals {
        LocaleSignals::from_parts(&self.uri, &self.headers)
    }
}

/// What is being rendered.
///
/// `source` is for decisions and logging only: its `Display` can carry internal
/// detail (and, for non-public errors, never reaches a visitor), so a renderer
/// must never put it on the page. Use `message` for that.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ErrorPage {
    pub status: StatusCode,
    pub kind: ErrorKind,
    /// `"404 Not Found"`-style document title (the heading is localised).
    pub title: String,
    /// The localised status heading (or "Please fix the following" for validation).
    pub heading: String,
    /// The localised, publicly safe message.
    pub message: String,
    /// Per-field messages for a validation failure.
    pub errors: Option<ValidationErrors>,
    /// The original error, if there was one. Never render its `Display`.
    pub source: Option<Arc<Error>>,
    pub retry_after: Option<Duration>,
}

/// The request an error page is rendered for.
pub struct ErrorRequest<'a> {
    head: &'a RequestHead,
    session: Option<&'a Session>,
    state: &'a AppState,
    locale: &'a LazyLocale,
    wants_json: bool,
    wants_fragment: bool,
}

impl<'a> ErrorRequest<'a> {
    pub fn method(&self) -> &Method {
        &self.head.method
    }
    pub fn uri(&self) -> &Uri {
        &self.head.uri
    }
    pub fn path(&self) -> &str {
        self.head.uri.path()
    }
    /// The `Host` header, or the URI's authority host.
    pub fn host(&self) -> Option<&str> {
        self.head
            .headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| self.head.uri.host())
    }
    pub fn headers(&self) -> &HeaderMap {
        &self.head.headers
    }
    /// The request's session, when a session pipeline handled it (`None` for
    /// errors raised outside any pipeline, such as an unmatched URL).
    pub fn session(&self) -> Option<&Session> {
        self.session
    }
    pub fn state(&self) -> &AppState {
        self.state
    }
    /// The negotiated locale (resolved on first use).
    pub fn locale(&self) -> &ErrorLocale {
        self.locale
    }
    pub fn wants_json(&self) -> bool {
        self.wants_json
    }
    /// Whether the client wants an htmx fragment: an htmx request that is not
    /// boosted, not a history restore and not asking for the whole document.
    /// [`ErrorPages::render`] should then return markup that fits inside
    /// [`ErrorPages::htmx_target`] (no `<html>`, no layout); the headers that
    /// make htmx swap it there are added for you.
    pub fn wants_fragment(&self) -> bool {
        self.wants_fragment
    }
}

/// An app's error-page renderer. Both methods have defaults that decline, so
/// implement only what you need. Install with
/// [`Onrush::error_pages`](crate::Onrush::error_pages).
pub trait ErrorPages: Send + Sync + 'static {
    /// The locale for this request's error pages. `None` falls back to
    /// English.
    fn locale(&self, head: &RequestHead) -> Option<ErrorLocale> {
        let _ = head;
        None
    }

    /// Render the HTML page. For an htmx request [`ErrorRequest::wants_fragment`]
    /// is true and what you return is swapped into [`ErrorPages::htmx_target`]:
    /// return a fragment, or `None` to get the built-in alert. A renderer that
    /// always returns a whole page would put that page inside the region.
    /// `None` falls through to `errors/{status}.html`,
    /// `errors/default.html` and the built-in page. Only the body and its
    /// content type are taken from the returned response; the status and all
    /// other headers stay those of the error response.
    fn render(&self, req: &ErrorRequest<'_>, page: &ErrorPage) -> Option<Response> {
        let _ = (req, page);
        None
    }

    /// The CSS selector an error *fragment* is swapped into, sent as
    /// `HX-Retarget` (with `HX-Reswap: innerHTML`). The default is the layout's
    /// flash region, `#rush-flash` ([`FLASH_REGION_ID`](onrush_view::htmx::FLASH_REGION_ID)).
    ///
    /// Return `None` to opt out: the fragment is then swapped where the request
    /// said (`hx-target` / `hx-swap`), and neither header is sent. A layout that
    /// has no `#rush-flash` element should do this or name its own region, or
    /// htmx drops the message.
    fn htmx_target(&self) -> Option<String> {
        Some(default_htmx_target())
    }
}

/// A closure-based [`ErrorPages`], from [`from_fn`].
pub struct FnErrorPages<F> {
    render: F,
    locale: Option<LocaleFn>,
    htmx_target: Option<Option<String>>,
}

type ResolveFn = dyn Fn(&RequestHead) -> Option<ErrorLocale> + Send + Sync;
type LocaleFn = Box<ResolveFn>;

/// Build an [`ErrorPages`] from a render closure.
pub fn from_fn<F>(render: F) -> FnErrorPages<F>
where
    F: Fn(&ErrorRequest<'_>, &ErrorPage) -> Option<Response> + Send + Sync + 'static,
{
    FnErrorPages {
        render,
        locale: None,
        htmx_target: None,
    }
}

impl<F> FnErrorPages<F> {
    /// Also choose the locale per request.
    pub fn locale(
        mut self,
        f: impl Fn(&RequestHead) -> Option<ErrorLocale> + Send + Sync + 'static,
    ) -> Self {
        self.locale = Some(Box::new(f));
        self
    }

    /// Choose [`ErrorPages::htmx_target`]: `Some("#my-region".into())` names
    /// your own region, `None` opts out of the retarget (the fragment is then
    /// swapped where the request said, and neither header is sent). Without
    /// this call the default, `#rush-flash`, applies.
    pub fn htmx_target(mut self, target: Option<String>) -> Self {
        self.htmx_target = Some(target);
        self
    }
}

impl<F> ErrorPages for FnErrorPages<F>
where
    F: Fn(&ErrorRequest<'_>, &ErrorPage) -> Option<Response> + Send + Sync + 'static,
{
    fn locale(&self, head: &RequestHead) -> Option<ErrorLocale> {
        self.locale.as_ref().and_then(|f| f(head))
    }
    fn render(&self, req: &ErrorRequest<'_>, page: &ErrorPage) -> Option<Response> {
        (self.render)(req, page)
    }
    fn htmx_target(&self) -> Option<String> {
        match &self.htmx_target {
            Some(t) => t.clone(),
            None => Some(default_htmx_target()),
        }
    }
}

/// How the installed renderer is held in [`AppState`].
pub(crate) struct ErrorPagesHandle(pub(crate) Arc<dyn ErrorPages>);

/// Marks a response whose error page has been rendered, so the outer layer
/// does not render it a second time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ErrorPageRendered;

/// Optional request locale shared by pages, fragments, live mounts and error pages.
/// A custom error renderer can still supply its own locale.
#[derive(Clone)]
pub struct RequestLocale {
    resolve: Arc<ResolveFn>,
    translator: minijinja::Value,
    languages: minijinja::Value,
}

impl RequestLocale {
    /// Keep the catalog with this app even when several test servers share a template engine.
    pub fn new(
        resolve: impl Fn(&RequestHead) -> Option<ErrorLocale> + Send + Sync + 'static,
        translator: minijinja::Value,
    ) -> Self {
        Self {
            resolve: Arc::new(resolve),
            translator,
            languages: minijinja::Value::UNDEFINED,
        }
    }

    /// The available catalog tags for a language switcher.
    #[must_use]
    pub fn with_languages(mut self, mut tags: Vec<String>) -> Self {
        tags.sort();
        self.languages = minijinja::Value::from_serialize(tags);
        self
    }
}

/// The request's error locale, resolved only when something derefs it.
pub(crate) struct LazyLocale {
    head: Arc<RequestHead>,
    pages: Option<Arc<dyn ErrorPages>>,
    resolver: Option<RequestLocale>,
    cell: OnceLock<ErrorLocale>,
}

impl LazyLocale {
    pub(crate) fn new(head: Arc<RequestHead>, state: &AppState) -> Self {
        LazyLocale {
            head,
            pages: state.get::<ErrorPagesHandle>().map(|h| h.0.clone()),
            resolver: state.get::<RequestLocale>().cloned(),
            cell: OnceLock::new(),
        }
    }
}

impl std::ops::Deref for LazyLocale {
    type Target = ErrorLocale;
    fn deref(&self) -> &ErrorLocale {
        self.cell
            .get_or_init(|| locale_from(self.pages.as_ref(), self.resolver.as_ref(), &self.head))
    }
}

fn locale_from(
    pages: Option<&Arc<dyn ErrorPages>>,
    resolver: Option<&RequestLocale>,
    head: &RequestHead,
) -> ErrorLocale {
    let from_app = pages.and_then(|p| {
        std::panic::catch_unwind(AssertUnwindSafe(|| p.locale(head)))
            .map_err(|_| tracing::error!("ErrorPages::locale panicked"))
            .ok()
            .flatten()
    });
    let mut locale = from_app
        .or_else(|| resolver.and_then(|r| (r.resolve)(head)))
        .unwrap_or_default();
    if let Some(resolver) = resolver {
        locale.translator = Some(resolver.translator.clone());
        locale.languages = resolver.languages.clone();
    }
    locale
}

/// The locale for a page onrush renders outside the error pipeline (the MCP
/// consent page): the app's installed [`ErrorPages::locale`], else English. The same rule every error page uses.
pub fn resolve_locale(state: &AppState, head: &RequestHead) -> ErrorLocale {
    let pages = state.get::<ErrorPagesHandle>().map(|h| h.0.clone());
    locale_from(pages.as_ref(), state.get::<RequestLocale>(), head)
}

/// Everything the render function needs about the request.
pub(crate) struct RenderCx<'a> {
    pub state: &'a AppState,
    pub head: &'a RequestHead,
    pub locale: &'a LazyLocale,
    pub session: Option<&'a Session>,
    /// `true` inside the session pipeline: the session then supplies the layout
    /// chrome (flash, CSRF token, CSP nonce). The outer layer renders without.
    pub in_pipeline: bool,
    /// The pipeline's format for `*/*` / no `Accept`.
    pub default_json: bool,
}

enum Source {
    Error(Arc<Error>),
    Pending(PendingErrorPage),
    Empty(StatusCode),
}

fn is_empty_rejection(resp: &Response) -> bool {
    use axum::body::HttpBody;
    matches!(
        resp.status(),
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) && resp.body().size_hint().exact() == Some(0)
}

/// Render the error page for `resp` if it is an unrendered framework error
/// (an [`ErrorContext`], a [`PendingErrorPage`], or an empty 404/405/501);
/// anything else passes through untouched. Only the body, `Content-Type` and
/// `Content-Length` are replaced: security headers, the request id, `Set-Cookie`,
/// `Retry-After` and the rest stay.
pub(crate) fn render_error_response(cx: &RenderCx<'_>, resp: Response) -> Response {
    if resp.extensions().get::<ErrorPageRendered>().is_some() {
        return resp;
    }
    let source = if let Some(ErrorContext(err)) = resp.extensions().get::<ErrorContext>() {
        Source::Error(err.clone())
    } else if let Some(p) = resp.extensions().get::<PendingErrorPage>() {
        Source::Pending(p.clone())
    } else if is_empty_rejection(&resp) {
        Source::Empty(resp.status())
    } else {
        return resp;
    };

    let accept = cx
        .head
        .headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok());
    // A rejection from a group's outer layer (timeout, declared-length 413) carries
    // the group's own default format; the pipeline's default does not apply there.
    let default_json = resp
        .extensions()
        .get::<crate::policy_router::GroupJson>()
        .map_or(cx.default_json, |g| g.0);
    let cx = &RenderCx {
        default_json,
        ..*cx
    };
    let json = prefers_json(accept, cx.default_json);

    // htmx wants a piece, not a document: not for boosted navigation or a
    // history restore, which replace the whole `<body>`.
    let fragment = !json
        && crate::htmx::sent_by_htmx(&cx.head.headers)
        && !crate::htmx::wants_whole_document(&cx.head.headers);

    let actual = resp.status();
    let custom = if json {
        None
    } else {
        render_custom(cx, &source, json, fragment, actual)
    };
    let mut out = match custom {
        Some(page) => swap_body(resp, page),
        None if fragment => {
            let page = build_page(&source, cx.locale, actual);
            swap_body(resp, builtin_fragment(cx, &page))
        }
        None => match source {
            Source::Pending(p) => {
                let message = pending_message(&p, cx.locale);
                // `actual`, not `p.status`: the page follows the final status.
                let fresh =
                    crate::error::render_status_response(actual, message, json, p.kind, cx.locale);
                swap_body(resp, fresh)
            }
            // The built-in page: the same code the pipelines always used.
            // `renegotiate` builds a fresh response, so graft only its body and
            // content type onto the original: every header survives.
            // An inner layer changed the status after the error was raised: the
            // page shown must say the status the client actually gets.
            Source::Error(err)
                if !json && StatusCode::from_u16(err.status_code()).is_ok_and(|s| s != actual) =>
            {
                let message = crate::error::public_html_message(&err, cx.locale);
                swap_body(
                    resp,
                    crate::error::render_status_response(
                        actual,
                        message,
                        false,
                        ErrorKind::of(&err),
                        cx.locale,
                    ),
                )
            }
            Source::Error(err) => {
                let mut stub = Response::new(axum::body::Body::empty());
                stub.extensions_mut().insert(ErrorContext(err));
                let fresh = crate::error::renegotiate(accept, cx.default_json, stub, cx.locale);
                swap_body(resp, fresh)
            }
            Source::Empty(_) => {
                crate::error::style_empty_rejection(accept, cx.default_json, || &**cx.locale, resp)
            }
        },
    };
    out.extensions_mut().insert(ErrorPageRendered);
    add_vary_accept(out.headers_mut());
    if !json {
        // Whole page or fragment depends on these, so a cache must tell them apart.
        add_vary(out.headers_mut(), &crate::htmx::HX_REQUEST_HEADERS);
    }
    if fragment {
        apply_htmx_target(cx, out.headers_mut());
    }
    out
}

fn add_vary(headers: &mut HeaderMap, names: &[&'static str]) {
    let present: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .collect();
    if present.iter().any(|t| t == "*") {
        return;
    }
    for name in names {
        if !present.iter().any(|t| t.eq_ignore_ascii_case(name)) {
            headers.append(header::VARY, HeaderValue::from_static(name));
        }
    }
}

/// Point htmx at the error region. A handler that already chose its own
/// `HX-Retarget` keeps it and its own `HX-Reswap` (or none); a handler's
/// `HX-Reswap` alone is kept too. The error status is untouched, so
/// `htmx:response:error` listeners still fire (htmx 4 applies both headers on
/// any status; only `noSwap`, 204 and 304 by default, skips the swap).
fn apply_htmx_target(cx: &RenderCx<'_>, headers: &mut HeaderMap) {
    let Some(pages) = cx.locale.pages.as_ref() else {
        return set_default_target(headers, &default_htmx_target());
    };
    let target = match std::panic::catch_unwind(AssertUnwindSafe(|| pages.htmx_target())) {
        Ok(t) => t,
        Err(_) => {
            tracing::error!("ErrorPages::htmx_target panicked; using the default");
            Some(default_htmx_target())
        }
    };
    if let Some(t) = target {
        set_default_target(headers, &t);
    }
}

fn default_htmx_target() -> String {
    format!("#{}", onrush_view::htmx::FLASH_REGION_ID)
}

fn set_default_target(headers: &mut HeaderMap, target: &str) {
    let Ok(value) = HeaderValue::from_str(target) else {
        tracing::error!("ErrorPages::htmx_target is not a valid header value; ignored");
        return;
    };
    if headers.contains_key("hx-retarget") {
        return;
    }
    headers.insert("hx-retarget", value);
    if !headers.contains_key("hx-reswap") {
        headers.insert("hx-reswap", HeaderValue::from_static("innerHTML"));
    }
}

/// The built-in fragment: the layout's own `role="alert"` banner, plus a way
/// out for a stale CSRF token (the page the form came from is out of date, and
/// only a reload gives it a fresh one).
fn builtin_fragment(cx: &RenderCx<'_>, page: &ErrorPage) -> Response {
    let mut text = page.message.clone();
    if let Some(errors) = &page.errors {
        let items: Vec<String> = errors
            .iter()
            .flat_map(|(field, messages)| messages.iter().map(move |m| format!("{field}: {m}")))
            .collect();
        if !items.is_empty() {
            text = format!("{text} {}", items.join("; "));
        }
    }
    let mut html = onrush_view::htmx::flash_banner("error", &text).into_string();
    if page.kind == ErrorKind::Csrf {
        // An empty `href` is the current document's URL: a reload, without
        // trusting any request header to name it.
        let label = cx.locale.t("reload_the_page", "Reload the page");
        // `hx-boost="false"`: in a layout that boosts `<body>`, a boosted GET would
        // swap the body and keep the stale token on `<body hx-headers>`.
        html.push_str(&format!(
            r#"<p><a href="" hx-boost="false">{}</a></p>"#,
            esc(&label)
        ));
    }
    let mut resp = Response::new(axum::body::Body::from(html));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Append `Vary: Accept` unless some `Vary` value already covers it.
fn add_vary_accept(headers: &mut HeaderMap) {
    let covered = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| matches!(t.trim(), "*") || t.trim().eq_ignore_ascii_case("accept"));
    if !covered {
        headers.append(header::VARY, HeaderValue::from_static("Accept"));
    }
}

fn pending_message(p: &PendingErrorPage, locale: &ErrorLocale) -> String {
    let args: Vec<(&str, &str)> = p
        .args
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    locale.t_with(&p.key, &p.fallback, &args)
}

fn swap_body(orig: Response, new: Response) -> Response {
    let (mut parts, _) = orig.into_parts();
    let (new_parts, body) = new.into_parts();
    // The body is replaced, so every header describing the old representation
    // is now wrong: an inner `CompressionLayer` may have set `Content-Encoding`
    // (the new body is plain), and range/validator headers belong to the old bytes.
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_TYPE,
        header::CONTENT_ENCODING,
        header::CONTENT_RANGE,
        header::ETAG,
        header::LAST_MODIFIED,
        header::ACCEPT_RANGES,
    ] {
        parts.headers.remove(name);
    }
    for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH] {
        if let Some(v) = new_parts.headers.get(&name) {
            parts.headers.insert(name, v.clone());
        }
    }
    if new_parts
        .extensions
        .get::<crate::csp::CspNonceApplied>()
        .is_some()
    {
        parts.extensions.insert(crate::csp::CspNonceApplied);
    }
    Response::from_parts(parts, body)
}

/// The page for `source`, shown with `actual`: the response's status as it is
/// now, which an inner layer may have changed after the error was raised.
fn build_page(source: &Source, locale: &ErrorLocale, actual: StatusCode) -> ErrorPage {
    let mut page = build_source_page(source, locale);
    if page.status != actual {
        let (title, heading) = crate::error::status_texts(actual, locale);
        page.status = actual;
        page.title = title;
        page.heading = heading;
    }
    page
}

fn build_source_page(source: &Source, locale: &ErrorLocale) -> ErrorPage {
    match source {
        Source::Error(err) => {
            let status = StatusCode::from_u16(err.status_code())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let (title, mut heading) = crate::error::status_texts(status, locale);
            let (message, errors) = match &**err {
                Error::Validation(e) => {
                    heading = locale.t("please_fix_the_following", "Please fix the following");
                    (
                        locale.t("input_not_saved", "Your input was not saved."),
                        Some(locale.localize_errors(e)),
                    )
                }
                other => (
                    locale
                        .refusal_reason(other)
                        .filter(|_| other.refusal_key().is_some())
                        .unwrap_or_else(|| crate::error::public_html_message(other, locale)),
                    None,
                ),
            };
            ErrorPage {
                status,
                kind: ErrorKind::of(err),
                title,
                heading,
                message,
                errors,
                source: Some(err.clone()),
                retry_after: None,
            }
        }
        Source::Pending(p) => {
            let (title, heading) = crate::error::status_texts(p.status, locale);
            ErrorPage {
                status: p.status,
                kind: p.kind,
                title,
                heading,
                message: pending_message(p, locale),
                errors: None,
                source: None,
                retry_after: p.retry_after,
            }
        }
        Source::Empty(status) => {
            let (title, heading) = crate::error::status_texts(*status, locale);
            let kind = match *status {
                StatusCode::NOT_FOUND => ErrorKind::NotFound,
                StatusCode::NOT_IMPLEMENTED => ErrorKind::NotImplemented,
                _ => ErrorKind::MethodNotAllowed,
            };
            ErrorPage {
                status: *status,
                kind,
                title,
                heading,
                message: crate::error::empty_rejection_message(*status, locale),
                errors: None,
                source: None,
                retry_after: None,
            }
        }
    }
}

/// Steps 1 and 2 of the render order. `None` means "use the built-in page".
fn render_custom(
    cx: &RenderCx<'_>,
    source: &Source,
    json: bool,
    fragment: bool,
    actual: StatusCode,
) -> Option<Response> {
    let page = build_page(source, cx.locale, actual);
    if let Some(pages) = cx.locale.pages.as_ref() {
        let req = ErrorRequest {
            head: cx.head,
            session: cx.session,
            state: cx.state,
            locale: cx.locale,
            wants_json: json,
            wants_fragment: fragment,
        };
        match std::panic::catch_unwind(AssertUnwindSafe(|| pages.render(&req, &page))) {
            Ok(Some(resp)) => return Some(resp),
            Ok(None) => {}
            Err(_) => tracing::error!("ErrorPages::render panicked; using the built-in page"),
        }
    }
    // Template functions are app code and minijinja does not catch their panics; this
    // runs in `final_router`'s outermost layer, outside `CatchPanicLayer`.
    match std::panic::catch_unwind(AssertUnwindSafe(|| render_template(cx, &page, fragment))) {
        Ok(resp) => resp,
        Err(_) => {
            tracing::error!("error page template panicked; using the built-in page");
            None
        }
    }
}

fn render_template(cx: &RenderCx<'_>, page: &ErrorPage, fragment: bool) -> Option<Response> {
    use onrush_view::templating::{has_template, render_global};
    // A fragment looks for `errors/_404.html` / `errors/_default.html` (the
    // partial naming convention), never the full-page templates: those carry a
    // layout and would nest a document inside the flash region.
    let prefix = if fragment { "_" } else { "" };
    let specific = format!("errors/{prefix}{}.html", page.status.as_u16());
    let default = format!("errors/{prefix}default.html");
    let name = if has_template(&specific) {
        specific
    } else if has_template(&default) {
        default
    } else {
        return None;
    };

    // The flash is taken only once the template has rendered (see below), so a
    // failed render leaves it for the built-in page or the next request.
    // A fragment neither shows nor consumes the flash: it is not a page, and the
    // flash waits for the next full render. It still gets `csrf` and `csp_nonce`, so
    // an `errors/_403.html` can re-render a form with a fresh token.
    let session = if cx.in_pipeline { cx.session } else { None };
    let (flash, csrf, nonce) = match session {
        Some(s) => (
            (!fragment).then(|| s.peek_flash()).flatten(),
            Some(s.csrf_token()),
            s.csp_nonce(),
        ),
        None => (None, None, None),
    };
    let chrome = onrush_view::layout::layout_chrome_context(
        flash.as_ref().map(|(k, m)| (k.as_str(), m.as_str())),
        csrf.as_deref(),
        nonce.as_deref(),
    );
    let errors: Vec<_> = page
        .errors
        .iter()
        .flat_map(|e| e.iter())
        .flat_map(|(field, messages)| {
            messages
                .iter()
                .map(move |message| context! { field => field, message => message })
        })
        .collect();
    // Same rule as the built-in page: the real error only in development, and never
    // for an error that is safe to show (those are already in `message`).
    let detail: Option<String> = page
        .source
        .as_ref()
        .filter(|e| onrush_core::error::dev_mode() && !e.is_public())
        .map(|e| e.to_string());
    let page_ctx = context! {
        status => page.status.as_u16(),
        kind => page.kind.as_str(),
        title => &page.title,
        heading => &page.heading,
        message => &page.message,
        errors => errors,
        detail => detail,
        retry_after => page.retry_after.map(|d| d.as_secs()),
        fragment => fragment,
        ..cx.locale.language_context(),
    };
    // The chrome is spread first, so it wins on a key clash.
    match render_global(&name, context! { ..chrome, ..page_ctx }) {
        Ok(html) => {
            if flash.is_some()
                && let Some(s) = session
            {
                s.take_flash();
            }
            let mut resp = Response::new(axum::body::Body::from(html));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            // Only claim the nonce when it was woven into a page that rendered.
            if nonce.is_some() {
                resp.extensions_mut().insert(crate::csp::CspNonceApplied);
            }
            Some(resp)
        }
        Err(e) => {
            tracing::error!(template = %name, error = %e, "error page template failed; using the built-in page");
            None
        }
    }
}
