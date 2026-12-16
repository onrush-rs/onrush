//! Response helpers: HTML, redirects, and full-page rendering with flash.
//!
//! These are the things you reach for at the end of a handler. [`page_template`]
//! renders a page authored as an HTML template inside the default layout, pulling in
//! any pending flash message from the session; [`fragment`] renders a chrome-less
//! htmx partial; [`render_template`] renders a template with no layout and no
//! session; [`redirect`] and [`redirect_with_flash`] implement the
//! POST→redirect→GET pattern that keeps refreshes from re-submitting forms. [`Html`]
//! is axum's own wrapper, re-exported here, for the rare handler that has finished
//! HTML in hand and just needs the content type set.

use axum::extract::FromRequestParts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use minijinja::{Value, context};
use serde::Serialize;
use std::convert::Infallible;

use crate::session::Session;

/// An HTML response body: wrap finished HTML and return it from a handler to get
/// `Content-Type: text/html; charset=utf-8`.
///
/// This is [`axum::response::Html`], re-exported so it's in the onrush prelude
/// alongside the template helpers rather than needing an `axum::` path of its own.
/// It escapes nothing — everything it wraps must already be finished, safe markup.
/// A page assembled from data belongs in a template, rendered with
/// [`page_template`], where escaping is the default rather than your responsibility.
pub use axum::response::Html;

/// Render an app template (an HTML file under the configured `templates/` dir) with
/// `ctx`, as an HTML response.
///
/// No layout and no session: this is the helper for a page that is its own whole
/// document, or for a fragment that needs neither the CSRF token nor the app's
/// configured assets. Reach for [`page_template`] when the template extends
/// `onrush:layout`, and [`fragment`] when a chrome-less partial still contains a
/// form.
///
/// Build `ctx` with [`context!`](onrush_view::minijinja::context) or any `Serialize`
/// value. A missing template or render error becomes a logged `500` (via
/// [`Error::internal`](onrush_core::Error::internal)), never a panic.
///
/// ```ignore
/// async fn hello() -> Result<Response> {
///     Ok(render_template("hello.html", context! { name => "onrush" }))
/// }
/// ```
pub fn render_template<S: Serialize>(name: &str, ctx: S) -> Response {
    match onrush_view::templating::render_global(name, ctx) {
        Ok(html) => {
            // A full document out of the *chrome-less* helper almost always means the
            // template `{% extends "onrush:layout" %}` but was rendered without the
            // CSRF/flash/assets context — its forms would 403 far from the cause.
            // Say so in development, next to the actual mistake.
            if onrush_core::error::dev_mode() && html.trim_start().starts_with("<!DOCTYPE") {
                tracing::warn!(
                    template = name,
                    "render_template returned a full HTML document — if this template \
                     extends the layout, render it with `page_template(&session, …)`, \
                     or `layout_template` if it has no session, so the CSRF token, \
                     flash and assets are injected; without them forms will 403 \
                     (development-only warning)"
                );
            }
            ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
        }
        Err(e) => {
            // `Error::into_response` logs internal errors centrally — don't double-log.
            onrush_core::Error::internal(format!("template render error: {e}")).into_response()
        }
    }
}

/// Render a page with an explicit HTTP status while retaining template errors.
/// Use 422 for validation forms; ordinary `page_template` continues to return 200.
pub fn page_template_status<S: Serialize>(
    session: &Session,
    status: StatusCode,
    name: &str,
    ctx: S,
) -> Response {
    let mut response = page_template(session, name, ctx);
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

/// Render an app page **template** wrapped in the onrush layout, as an HTML response.
///
/// The template should `{% extends "onrush:layout" %}` and fill the `{% block content %}`;
/// this injects the shell's chrome — the CSRF token, any pending flash (consumed so it
/// shows once), and the configured stylesheet/htmx/live-client assets — into the
/// render context. The app's `ctx` supplies the page `title` and its data.
///
/// ```ignore
/// async fn home(session: Session) -> Result<Response> {
///     Ok(page_template(&session, "home.html", context! { title => "Home", posts => posts }))
/// }
/// ```
///
/// # The htmx fragment convention
///
/// When htmx asked for a piece of the page (a boosted navigation or history
/// restore wants the whole document, so it does not count) *and* the app wrote a `_`-prefixed sibling of
/// `name` — `posts/index.html` → `posts/_index.html` — that partial is rendered
/// instead, via [`fragment`]: no layout, no chrome, just the piece being swapped.
/// One route then serves both a full navigation and an htmx swap with no `if` in
/// the handler.
///
/// The convention is **opt-in by writing the partial**: with no `_`-prefixed
/// sibling, htmx gets the same full page as everyone else, and a template asked
/// for by its `_` name is rendered as-is rather than prefixed twice. See
/// [`fragment`] for the two behaviors that differ on the partial path (a pending
/// flash is preserved, and no CSP header is emitted).
pub fn page_template<S: Serialize>(session: &Session, name: &str, ctx: S) -> Response {
    // htmx asked for a piece of the page, and the app wrote a partial for this
    // page: send the fragment, chrome-less, so one route serves both a navigation
    // and a swap. Boosted navigations and history restores swap the whole body, so
    // they fall through to the full page.
    if let Some(partial) = fragment_for(name) {
        if session.wants_fragment() {
            return vary_on_htmx(fragment(session, &partial, ctx));
        }
        return vary_on_htmx(page_template_full(session, name, ctx));
    }
    page_template_full(session, name, ctx)
}

/// Mark a response that could have been the other variant as varying on the
/// request headers `page_template` chose by, so a shared cache never serves a
/// fragment to a navigation (or the reverse).
fn vary_on_htmx(mut resp: Response) -> Response {
    let names = crate::htmx::HX_REQUEST_HEADERS.join(", ");
    resp.headers_mut().append(
        header::VARY,
        HeaderValue::from_str(&names).expect("header names are valid header values"),
    );
    resp
}

fn page_template_full<S: Serialize>(session: &Session, name: &str, ctx: S) -> Response {
    let flash = session.take_flash();
    let flash_ref = flash.as_ref().map(|(k, m)| (k.as_str(), m.as_str()));
    let csrf = session.csrf_token();
    let csp_nonce = session.csp_nonce();
    let chrome =
        onrush_view::layout::layout_chrome_context(flash_ref, Some(&csrf), csp_nonce.as_deref());
    // Any `Serialize` context works (`context! { … }` included) — the same contract
    // as `render_template`, so switching helpers never means reshaping the context.
    let ctx = Value::from_serialize(&ctx);
    // Chrome is authoritative: it's the first spread, so it wins on any key conflict —
    // a page can't accidentally clobber the CSRF token or assets. The page's own fields
    // (title, data) ride along.
    // `rush_origin` lets `form_open(..)` keep the CSRF token on an absolute action at the
    // app's own origin (see `Session::app_origin`).
    let rush_origin = session.app_origin();
    let rush_time_zone = session.app_time_zone();
    let mut resp = render_page_response(
        name,
        context! { ..context! { rush_origin => rush_origin, rush_time_zone => rush_time_zone }, ..chrome, ..ctx, ..session.language_context() },
    );
    // Only mark the response when a nonce was actually embedded — see
    // `crate::csp::CspNonceApplied`'s doc for why an unmarked response must never
    // get a `Content-Security-Policy` header. `render_page_response` falls back to
    // the framework's own (nonce-free) error page on a template render failure, so
    // also check the render actually succeeded — an `Error::internal` 500 never got
    // the nonce woven in.
    if csp_nonce.is_some() && resp.status().is_success() {
        resp.extensions_mut().insert(crate::csp::CspNonceApplied);
    }
    resp
}

/// [`fragment`], plus any pending flash rendered **out of band** so it shows on
/// the swap instead of waiting for the next full page.
///
/// [`fragment`] deliberately leaves a pending flash pending: a fragment has no
/// layout, so there's nowhere to render one. This is the other half of that
/// trade — it consumes the flash and appends an
/// [`htmx::flash_oob`](onrush_view::htmx::flash_oob) element, which htmx lifts out
/// of the response and applies to the page's flash region separately from the
/// swap.
///
/// Opt-in rather than the default for [`fragment`], because it trades one failure
/// mode for another: htmx **discards** an out-of-band element whose target `id`
/// isn't on the page, so an app whose shell lacks the default layout's
/// `<div id="rush-flash">` would consume the message and show it nowhere. Losing a
/// flash outright is worse than showing it a page late, so the safe behavior is
/// what you get by default and this is what you reach for once you know your
/// layout has the region.
///
/// With no flash pending, this is exactly [`fragment`].
pub fn fragment_with_flash<S: Serialize>(session: &Session, name: &str, ctx: S) -> Response {
    let Some((kind, message)) = session.take_flash() else {
        return fragment(session, name, ctx);
    };
    match render_fragment_html(session, name, ctx) {
        // Append rather than re-render: htmx lifts the `hx-swap-oob` element out of
        // the response and applies it to the flash region, leaving the rest to be
        // swapped normally. Both halves are already escaped HTML strings.
        Ok(html) => html_response(html + &onrush_view::htmx::flash_oob(&kind, &message)),
        // A render failure returns the framework's own error page; grafting a flash
        // banner onto that would corrupt it, and the message is better shown a page
        // late than spliced into a 500. Put it back rather than swallow it.
        Err(e) => {
            session.flash(kind, message);
            fragment_error(e)
        }
    }
}

/// The `_`-prefixed partial that stands in for full page `name` on an htmx
/// request, if the app wrote one: `posts/index.html` → `posts/_index.html`.
///
/// `None` when the app didn't write that partial (so the full page renders as
/// always), or when `name` is *already* a partial — a template the app asked for
/// by its `_` name is what it meant, not something to redirect a second time.
fn fragment_for(name: &str) -> Option<String> {
    fragment_name(name).filter(|c| onrush_view::templating::has_template(c))
}

/// The `_`-prefixed name alone, with no engine lookup — split out so the naming
/// rule is testable without a configured template dir.
fn fragment_name(name: &str) -> Option<String> {
    let (dir, file) = match name.rsplit_once('/') {
        Some((dir, file)) => (Some(dir), file),
        None => (None, name),
    };
    if file.starts_with('_') {
        return None;
    }
    Some(match dir {
        Some(dir) => format!("{dir}/_{file}"),
        None => format!("_{file}"),
    })
}

/// Render a template as a **chrome-less fragment** that still has the session's
/// CSRF token — the htmx partial counterpart to [`page_template`].
///
/// [`render_template`] is the wrong tool for a partial containing a form: it
/// renders with no context of its own, so `{{ csrf_token }}` comes out empty and
/// the submission 403s far from the cause (its dev-mode warning says as much).
/// This injects the same chrome [`page_template`] does — CSRF token, configured
/// assets, this request's CSP nonce — and then renders *without* the layout.
///
/// The canonical use is re-rendering a form after failed validation, swapped
/// back over the form the user submitted:
///
/// ```no_run
/// # use onrush_web::prelude::*;
/// # use onrush_view::minijinja::context;
/// # fn example(session: Session, errors: Vec<String>) -> Response {
/// fragment(&session, "posts/_form.html", context! { errors })
///     .hx()
///     .retarget("#post-form")
///     .reswap("outerHTML")
///     .into_response()
/// # }
/// ```
///
/// Two deliberate differences from [`page_template`]:
///
/// - **A pending flash is left pending.** A fragment has no layout to render one
///   into, so consuming it here would show the message to nobody and lose it. It
///   survives for the next full page — or use [`fragment_with_flash`] to show it
///   on the swap itself, out of band.
/// - **No `Content-Security-Policy` header is emitted**, because the layout —
///   which is what weaves the nonce into the HTML — didn't run. If the fragment
///   embeds the nonce itself, insert [`CspNonceApplied`](crate::csp::CspNonceApplied)
///   on the response, exactly as a hand-written inline script would.
pub fn fragment<S: Serialize>(session: &Session, name: &str, ctx: S) -> Response {
    match render_fragment_html(session, name, ctx) {
        Ok(html) => html_response(html),
        Err(e) => fragment_error(e),
    }
}

/// Render a fragment's HTML with the session's chrome. Shared by [`fragment`] and
/// [`fragment_with_flash`] so both agree on the context they inject — and so the
/// latter can append to the HTML rather than rebuild a rendered response.
///
/// Hands back the raw render error rather than a finished `Response` so callers
/// can act before turning it into one (`fragment_with_flash` puts the flash back),
/// and because a `Response` is a large `Err` variant to carry around.
fn render_fragment_html<S: Serialize>(
    session: &Session,
    name: &str,
    ctx: S,
) -> Result<String, minijinja::Error> {
    let chrome = onrush_view::layout::layout_chrome_context(
        None,
        Some(&session.csrf_token()),
        session.csp_nonce().as_deref(),
    );
    let ctx = Value::from_serialize(&ctx);
    let rush_origin = session.app_origin();
    let rush_time_zone = session.app_time_zone();
    onrush_view::templating::render_global(
        name,
        context! { ..context! { rush_origin => rush_origin, rush_time_zone => rush_time_zone }, ..chrome, ..ctx, ..session.language_context() },
    )
}

/// The logged 500 a failed fragment render becomes — the same treatment
/// `render_page_response` gives a failed page render.
fn fragment_error(e: minijinja::Error) -> Response {
    onrush_core::Error::internal(format!("fragment render error: {e}")).into_response()
}

/// An HTML response with the content type set — the tail end of every render helper.
fn html_response(html: String) -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

/// Like [`page_template`] but **without a session** — for static, anonymous pages
/// (e.g. a [`StaticPage`](crate::staticgen::StaticPage)). No CSRF token, CSP nonce,
/// or flash is injected, so the rendered page is safe to cache and serve to every
/// visitor: each of those three is minted for one session (or one response) and must
/// never be shared beyond it.
pub fn layout_template<S: Serialize>(name: &str, ctx: S) -> Response {
    let chrome = onrush_view::layout::layout_chrome_context(None, None, None);
    let ctx = Value::from_serialize(&ctx);
    render_page_response(name, context! { ..chrome, ..ctx })
}

/// Render an app template that's already had its chrome merged in, to an HTML
/// response — a render failure becomes a logged `500`, never a panic.
///
/// In [`dev_mode`](onrush_core::error::dev_mode) this is also where the page learns its own
/// template name. `name` is a live `&str` here and nowhere downstream — `render_global` takes
/// it, looks the template up, and it is gone — so this is the one place that can hand it to
/// the layout, which emits it as `data-onrush-template` on `<body>` for the dev agent's
/// element picker to report.
///
/// **Top-level template only.** minijinja has no source maps, so a node produced by an
/// `{% include %}`, an `{% extends %}` block, or a macro cannot be attributed to its own file;
/// the overlay says so rather than implying a precision it does not have. Absent entirely
/// outside dev mode, so no production page carries it.
fn render_page_response(name: &str, ctx: Value) -> Response {
    let ctx = if onrush_core::error::dev_mode() {
        context! { dev_template => name, ..ctx }
    } else {
        ctx
    };
    match onrush_view::templating::render_global(name, ctx) {
        Ok(html) => ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response(),
        Err(e) => {
            onrush_core::Error::internal(format!("page template render error: {e}")).into_response()
        }
    }
}

/// A `303 See Other` redirect to `location`, **exactly as given** — the raw escape hatch.
///
/// This is the plain HTTP redirect, and htmx does not do what you want with
/// it: `fetch` follows a 303 transparently, so htmx swaps the *redirect
/// target's* body into the fragment slot instead of navigating. When a session
/// is in hand, prefer [`redirect_for`] (or [`redirect_with_flash`], which
/// already does this) — they issue an `HX-Redirect` to htmx and this exact 303
/// to everyone else, **and** refuse a script scheme.
///
/// This function does no filtering. Use it for what the filter would refuse on purpose,
/// such as a custom-scheme deep link (`myapp://open`), and never with a URL a user
/// supplied unless you have checked it yourself.
pub fn redirect(location: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, location.to_string())],
    )
        .into_response()
}

/// Redirect `location`, correctly for whoever asked: an `HX-Redirect` when htmx
/// sent the request, an ordinary [`redirect`] 303 otherwise.
///
/// htmx follows a 303 with `fetch` and swaps the response body, so a plain
/// redirect after an htmx form post lands the *next page's* HTML inside the
/// fragment's slot. `HX-Redirect` tells htmx to navigate instead. Requires the
/// pipeline (that's what records [`Session::is_htmx`](crate::session::Session::is_htmx));
/// outside one it degrades to the plain 303.
///
/// **The URL's scheme is filtered**, in both branches, by
/// [`sanitize_url_or`](onrush_view::sanitize_url_or): `javascript:`, `data:`, `js:` and any
/// scheme but `http`, `https`, `mailto` and `tel` redirect to `/` instead. htmx assigns an
/// `HX-Redirect` value to `location.href`, so an unfiltered `?next=javascript:...` would be
/// script execution. This is a **scheme filter, not open-redirect protection**:
/// `https://evil.example` and `//evil.example` still pass, so check a user-supplied
/// destination against your own origin or an allowlist. For a deliberate custom-scheme
/// target, use the raw [`redirect`].
pub fn redirect_for(session: &Session, location: &str) -> Response {
    let location = onrush_view::sanitize_url_or(location, "/");
    if session.is_htmx() {
        // 200, not a 3xx: htmx reads `HX-Redirect` off a response it would
        // otherwise swap, and a 3xx would be followed by `fetch` before htmx
        // ever saw the header.
        return (
            StatusCode::OK,
            [(
                axum::http::HeaderName::from_static("hx-redirect"),
                location.to_string(),
            )],
        )
            .into_response();
    }
    redirect(&location)
}

/// Redirect to `location` after setting a flash message — the canonical "created!"
/// / "deleted." flow.
///
/// `kind` takes the typed [`Flash`](crate::session::Flash) variants (preferred) or
/// a plain string kind:
///
/// ```
/// # use onrush_web::response::redirect_with_flash;
/// # use onrush_web::session::{Flash, Session};
/// # let session = Session::empty();
/// redirect_with_flash(&session, "/posts", Flash::Success, "Post created!");
/// ```
///
/// Redirects via [`redirect_for`], so an htmx-originated post navigates instead
/// of swapping the destination page into a fragment slot. The flash is set
/// either way and shows on the page htmx lands on.
pub fn redirect_with_flash(
    session: &Session,
    location: &str,
    kind: impl Into<crate::session::FlashKind>,
    message: &str,
) -> Response {
    session.flash(kind, message);
    redirect_for(session, location)
}

/// A strong `ETag` for `bytes`: the first 8 bytes of their SHA-256 as 16 lowercase
/// hex chars, quoted (the same content-hash family as asset fingerprinting).
///
/// Safe as a *strong* validator today because nothing in onrush compresses
/// response bodies; if a compression layer is ever added, responses whose bytes it
/// rewrites need weak ETags or must hash post-compression.
pub fn etag_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let hash = Sha256::digest(bytes);
    let mut tag = String::with_capacity(18);
    tag.push('"');
    for b in &hash[..8] {
        let _ = write!(tag, "{b:02x}");
    }
    tag.push('"');
    tag
}

/// The request's `If-None-Match` header, parsed. An extractor:
///
/// ```ignore
/// async fn show(inm: IfNoneMatch) -> Result<Response> {
///     let body = render()?;
///     Ok(conditional(&inm, &etag_of(body.as_bytes()), || Html(body).into_response()))
/// }
/// ```
///
/// Comparison is *weak* (a `W/` prefix on either side is ignored), which is the
/// correct comparison for `If-None-Match` per RFC 9110 §13.1.2. `Vary` is not
/// modeled — don't put per-user validators on shared URLs.
#[derive(Debug, Clone, Default)]
pub struct IfNoneMatch {
    tags: Vec<String>,
    star: bool,
}

impl IfNoneMatch {
    /// Parse from request headers (absent header → matches nothing). RFC 9110 §5.3
    /// treats repeated field lines as one comma-joined list, so every
    /// `If-None-Match` line contributes tags — and a `*` on any line matches
    /// everything.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let mut tags = Vec::new();
        let mut star = false;
        for raw in headers
            .get_all(header::IF_NONE_MATCH)
            .iter()
            .filter_map(|v| v.to_str().ok())
        {
            if raw.trim() == "*" {
                star = true;
                continue;
            }
            tags.extend(
                split_etag_list(raw)
                    .into_iter()
                    .map(normalize_etag)
                    .filter(|t| !t.is_empty()),
            );
        }
        IfNoneMatch { tags, star }
    }

    /// Whether `etag` (quoted, optionally `W/`-prefixed) matches this header.
    pub fn matches(&self, etag: &str) -> bool {
        if self.star {
            return true;
        }
        let needle = normalize_etag(etag);
        !needle.is_empty() && self.tags.contains(&needle)
    }
}

/// An opaque tag: whitespace, any `W/` prefix, and the surrounding quotes removed.
fn normalize_etag(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("W/")
        .trim_matches('"')
        .to_string()
}

/// Split an ETag list on commas that sit outside double quotes (RFC 9110 allows
/// `,` inside a quoted opaque-tag).
fn split_etag_list(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    for (i, c) in raw.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts
}

impl<S: Send + Sync> FromRequestParts<S> for IfNoneMatch {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Infallible> {
        Ok(Self::from_headers(&parts.headers))
    }
}

/// `304 Not Modified` when the client's validator matches `etag`, else the built
/// response — the `ETag` header is stamped on both. The 304 is a plain [`Response`]
/// (a revalidation success, not an error).
pub fn conditional(inm: &IfNoneMatch, etag: &str, build: impl FnOnce() -> Response) -> Response {
    let value = HeaderValue::from_str(etag).ok();
    if inm.matches(etag) {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        if let Some(v) = value {
            res.headers_mut().insert(header::ETAG, v);
        }
        return res;
    }
    let mut res = build();
    if let Some(v) = value {
        res.headers_mut().insert(header::ETAG, v);
    }
    res
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::HeaderValue;

    /// The one template directory this crate's unit tests render through.
    ///
    /// `templating::configure_dir` installs a **process-global** engine and the
    /// first call wins, and every `#[cfg(test)]` module in this crate shares one
    /// test binary — so there is exactly one of these, here, rather than a
    /// per-module helper that would silently lose the race.
    pub(crate) fn test_templates() -> &'static std::path::PathBuf {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let dir = onrush_test::ScratchDir::new("web-unit-tpl").remove_at_exit();
            std::fs::create_dir_all(dir.join("notes")).unwrap();
            // A page: extends the shell and fills its content block.
            std::fs::write(
                dir.join("page.html"),
                r#"{% extends "onrush:layout" %}{% block content %}<p>{{ body }}</p>{% endblock %}"#,
            )
            .unwrap();
            // The two pages the crate-root controller tests render.
            std::fs::write(
                dir.join("notes/new.html"),
                r#"{% extends "onrush:layout" %}{% block content %}{{ form }}{% endblock %}"#,
            )
            .unwrap();
            std::fs::write(
                dir.join("notes/show.html"),
                r#"{% extends "onrush:layout" %}{% block content %}<p>{{ body }}</p>{% endblock %}"#,
            )
            .unwrap();
            onrush_view::templating::configure_dir(&dir);
            dir
        })
    }

    /// `page_template` against the shared `page.html`, with `body` as its only data.
    fn render_page(session: &Session, title: &str, body: &str) -> Response {
        test_templates();
        page_template(
            session,
            "page.html",
            context! { title => title, body => body },
        )
    }

    #[tokio::test]
    async fn html_sets_content_type() {
        let resp = Html("<p>hi</p>".to_string()).into_response();
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(ct.starts_with("text/html"));
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("hi"));
    }

    #[test]
    fn redirect_is_see_other_with_location() {
        let resp = redirect("/posts");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/posts");
    }

    #[test]
    fn fragment_naming_inserts_one_underscore_before_the_file_name() {
        assert_eq!(
            fragment_name("posts/index.html").as_deref(),
            Some("posts/_index.html")
        );
        // Nested dirs: only the file name is prefixed, never a path segment.
        assert_eq!(
            fragment_name("admin/posts/index.html").as_deref(),
            Some("admin/posts/_index.html")
        );
        // No directory at all.
        assert_eq!(fragment_name("index.html").as_deref(), Some("_index.html"));
        // Already a partial — asking again would look for `__index.html`.
        assert_eq!(fragment_name("posts/_index.html"), None);
        assert_eq!(fragment_name("_index.html"), None);
    }

    #[test]
    fn redirect_for_is_a_303_for_a_browser_and_hx_redirect_for_htmx() {
        let plain = Session::empty();
        let resp = redirect_for(&plain, "/posts");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/posts");
        // A 3xx would be followed by `fetch` before htmx ever saw a header, so
        // the htmx form must be a 2xx carrying HX-Redirect — and must *not*
        // carry a Location, which would make it ambiguous.
        let htmx = Session::empty();
        htmx.set_htmx(true);
        let resp = redirect_for(&htmx, "/posts");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("HX-Redirect").unwrap(), "/posts");
        assert!(resp.headers().get(header::LOCATION).is_none());
    }

    #[test]
    fn redirect_for_refuses_a_script_scheme_in_both_branches() {
        for bad in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "js:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            " \tjava\nscript:alert(1)",
        ] {
            let plain = Session::empty();
            let resp = redirect_for(&plain, bad);
            assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{bad:?}");
            assert_eq!(
                resp.headers().get(header::LOCATION).unwrap(),
                "/",
                "{bad:?}"
            );

            let htmx = Session::empty();
            htmx.set_htmx(true);
            let resp = redirect_for(&htmx, bad);
            assert_eq!(resp.headers().get("HX-Redirect").unwrap(), "/", "{bad:?}");
        }
        // It is a scheme filter, not an off-site filter (documented): these pass.
        let plain = Session::empty();
        let resp = redirect_for(&plain, "https://elsewhere.example/x");
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "https://elsewhere.example/x"
        );
        // The free `redirect` is the raw escape hatch, for a custom-scheme deep link.
        let resp = redirect("myapp://open/1");
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "myapp://open/1"
        );
    }

    #[test]
    fn redirect_with_flash_follows_the_same_rule_and_still_sets_the_flash() {
        let htmx = Session::empty();
        htmx.set_htmx(true);
        let resp = redirect_with_flash(&htmx, "/posts", crate::session::Flash::Success, "Created!");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("HX-Redirect").unwrap(), "/posts");
        // The flash must survive to be shown on the page htmx navigates to.
        let (_, message) = htmx.take_flash().expect("flash was set");
        assert_eq!(message, "Created!");

        let plain = Session::empty();
        let resp =
            redirect_with_flash(&plain, "/posts", crate::session::Flash::Success, "Created!");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(resp.headers().get("HX-Redirect").is_none());
        assert!(plain.take_flash().is_some());
    }

    #[test]
    fn redirect_with_flash_sets_session_flash() {
        let session = Session::empty();
        let resp = redirect_with_flash(&session, "/", "info", "Saved!");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(session.take_flash(), Some(("info".into(), "Saved!".into())));
    }

    #[tokio::test]
    async fn page_template_renders_the_layout_and_consumes_the_flash() {
        let session = Session::empty();
        session.flash("info", "Welcome");
        let resp = render_page(&session, "Home", "body").into_response();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("<title>Home</title>"));
        assert!(html.contains("Welcome"));
        // Flash consumed.
        assert_eq!(session.take_flash(), None);
    }

    #[tokio::test]
    async fn page_template_omits_the_nonce_attribute_when_no_csp_nonce_was_set() {
        let session = Session::empty();
        let resp = render_page(&session, "Home", "body").into_response();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(!html.contains("nonce="));
    }

    #[tokio::test]
    async fn page_template_marks_the_response_csp_nonce_applied_only_when_a_nonce_was_set() {
        let session = Session::empty();
        let resp = render_page(&session, "Home", "body");
        assert!(
            resp.extensions()
                .get::<crate::csp::CspNonceApplied>()
                .is_none(),
            "no nonce was set — the response must not claim to have applied one"
        );

        let with_nonce = Session::empty();
        with_nonce.set_csp_nonce("test-nonce-123".to_string());
        let resp = render_page(&with_nonce, "Home", "body");
        assert!(
            resp.extensions()
                .get::<crate::csp::CspNonceApplied>()
                .is_some(),
            "a nonce was set and rendered — the response must be marked applied"
        );
    }

    #[tokio::test]
    async fn page_template_stamps_the_session_csp_nonce_on_the_live_client_tags() {
        let session = Session::empty();
        session.set_csp_nonce("test-nonce-123".to_string());
        let resp = render_page(&session, "Home", "body").into_response();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(r#"<style nonce="test-nonce-123">"#));
        assert!(html.contains(r#"<script nonce="test-nonce-123">"#));
    }

    #[test]
    fn etag_of_is_a_stable_quoted_strong_tag() {
        let a = etag_of(b"hello");
        assert_eq!(a, etag_of(b"hello"));
        assert_ne!(a, etag_of(b"world"));
        assert!(a.starts_with('"') && a.ends_with('"'));
        assert_eq!(a.len(), 18); // 16 hex chars + 2 quotes
    }

    #[test]
    fn if_none_match_parses_absent_single_list_star_and_weak() {
        let mut h = axum::http::HeaderMap::new();
        assert!(!IfNoneMatch::from_headers(&h).matches("\"abc\""));

        h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"abc\""));
        assert!(IfNoneMatch::from_headers(&h).matches("\"abc\""));
        assert!(!IfNoneMatch::from_headers(&h).matches("\"xyz\""));

        h.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"a\", W/\"b\", \"c\""),
        );
        let inm = IfNoneMatch::from_headers(&h);
        assert!(inm.matches("\"b\"")); // weak compare: W/ stripped both sides
        assert!(inm.matches("W/\"c\""));
        assert!(!inm.matches("\"d\""));

        h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(IfNoneMatch::from_headers(&h).matches("\"anything\""));
    }

    #[test]
    fn if_none_match_joins_repeated_header_lines() {
        // RFC 9110 §5.3: repeated field lines are one comma-joined list.
        let mut h = axum::http::HeaderMap::new();
        h.append(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"a\", \"b\""),
        );
        h.append(header::IF_NONE_MATCH, HeaderValue::from_static("\"c\""));
        let inm = IfNoneMatch::from_headers(&h);
        assert!(inm.matches("\"a\""));
        assert!(inm.matches("\"b\""));
        assert!(inm.matches("\"c\"")); // second line was not ignored
        assert!(!inm.matches("\"d\""));

        // A `*` on any line — even a later one — matches everything.
        h.append(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(IfNoneMatch::from_headers(&h).matches("\"anything\""));
    }

    #[test]
    fn if_none_match_keeps_commas_inside_quoted_tags() {
        // RFC 9110 permits `,` inside a quoted opaque-tag — this is a 3-tag list.
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"a\", \"foo,bar\", \"c\""),
        );
        let inm = IfNoneMatch::from_headers(&h);
        assert!(inm.matches("\"foo,bar\""));
        assert!(inm.matches("\"a\""));
        assert!(inm.matches("\"c\""));
        assert!(!inm.matches("\"foo\""));
        assert!(!inm.matches("\"bar\""));
    }

    #[tokio::test]
    async fn conditional_returns_304_on_match_and_stamps_etag_on_both_paths() {
        let etag = etag_of(b"body");
        let mut h = axum::http::HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let inm = IfNoneMatch::from_headers(&h);
        let hit = conditional(&inm, &etag, || Html("body").into_response());
        assert_eq!(hit.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            hit.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            etag
        );
        let bytes = axum::body::to_bytes(hit.into_body(), 1024).await.unwrap();
        assert!(bytes.is_empty());

        let inm = IfNoneMatch::from_headers(&axum::http::HeaderMap::new());
        let full = conditional(&inm, &etag, || Html("body").into_response());
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(
            full.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            etag
        );
    }
}
