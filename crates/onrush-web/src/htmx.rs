//! htmx request extractors and response headers, matching the htmx version
//! onrush actually pins ([`onrush_view::htmx::HTMX_VERSION`]).
//!
//! htmx talks to the server over a handful of `HX-*` headers: it *sends* some on
//! every request (which element triggered this? what's the current URL?), and it
//! *reads* some off the response (swap somewhere else, redirect, fire an event).
//! Nothing here is required to use htmx — an `hx-post` against an ordinary
//! handler works fine — these just save hand-rolling `headers.get("HX-Request")`
//! and getting the parsing subtly wrong.
//!
//! ```no_run
//! # use onrush_web::prelude::*;
//! # use onrush_web::htmx::{HxRequest, HxRetarget};
//! // Render just the fragment for an htmx request, the whole page otherwise.
//! async fn show(HxRequest(is_htmx): HxRequest) -> Response {
//!     if is_htmx {
//!         (HxRetarget::new("#results"), Html("<li>a fragment</li>")).into_response()
//!     } else {
//!         Html("<html>the whole page</html>").into_response()
//!     }
//! }
//! ```
//!
//! # This module tracks htmx 4, and htmx 4 changed these headers
//!
//! The header set here was read out of the pinned htmx build's own bytes, not
//! from a v2-era reference, because htmx 4 reshaped it:
//!
//! - **`HX-Trigger` is no longer a *request* header.** htmx 2 sent the triggering
//!   element's bare id; htmx 4 sends [`HxSource`] instead, formatted `tag#id`
//!   (`button#save`), falling back to just `tag` for an element with no id.
//!   [`HxTarget`] uses that same shape now. `HX-Trigger` survives only as a
//!   *response* header ([`HxTrigger`]), which is a different feature entirely
//!   (fire a client-side event).
//! - **`HX-Trigger-Name` and `HX-Prompt` are gone** from requests. There are
//!   deliberately no extractors for them: they would compile, and then always
//!   return `None`. (`hx-prompt` moved to an htmx extension.)
//! - **`HX-Request-Type` is new** — see [`HxRequestType`].
//!
//! This is also why onrush doesn't depend on a third-party htmx-header crate:
//! the ones that exist predate htmx 4 and still offer `HxPrompt`/`HxTriggerName`
//! extractors that are dead against this pin.
//!
//! # Response headers
//!
//! htmx 4's core maps *every* `HX-*` response header into an internal context
//! (lowercased, hyphens stripped), but only acts on seven of them. This module
//! provides exactly those seven and no more — a helper for a header htmx ignores
//! would be a silent no-op, which is worse than not having it.
//!
//! Two that a reader coming from htmx 2 will miss: **`HX-Push-Url` and
//! `HX-Replace-Url` are not honored by htmx 4's core.** They still parse into the
//! context, but nothing reads them; history is driven by the `hx-push-url` /
//! `hx-replace-url` *attributes* instead. No helpers are offered for them for the
//! same reason as `HxPrompt`.

use std::convert::Infallible;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use axum::response::{IntoResponse, IntoResponseParts, Response, ResponseParts};

// Request headers htmx 4 sends. `from_static` requires lowercase.
const HX_REQUEST: HeaderName = HeaderName::from_static("hx-request");
const HX_BOOSTED: HeaderName = HeaderName::from_static("hx-boosted");
const HX_CURRENT_URL: HeaderName = HeaderName::from_static("hx-current-url");
const HX_HISTORY_RESTORE: HeaderName = HeaderName::from_static("hx-history-restore-request");
const HX_SOURCE: HeaderName = HeaderName::from_static("hx-source");
const HX_TARGET: HeaderName = HeaderName::from_static("hx-target");
const HX_REQUEST_TYPE: HeaderName = HeaderName::from_static("hx-request-type");

// Response headers htmx 4's core acts on.
const HX_RETARGET: HeaderName = HeaderName::from_static("hx-retarget");

/// The request headers that decide between a whole page and a fragment: every
/// response that depends on them names them in `Vary`.
pub(crate) const HX_REQUEST_HEADERS: [&str; 4] = [
    "HX-Request",
    "HX-Request-Type",
    "HX-Boosted",
    "HX-History-Restore-Request",
];
const HX_RESWAP: HeaderName = HeaderName::from_static("hx-reswap");
const HX_RESELECT: HeaderName = HeaderName::from_static("hx-reselect");
const HX_REDIRECT: HeaderName = HeaderName::from_static("hx-redirect");
const HX_LOCATION: HeaderName = HeaderName::from_static("hx-location");
const HX_TRIGGER: HeaderName = HeaderName::from_static("hx-trigger");
const HX_REFRESH: HeaderName = HeaderName::from_static("hx-refresh");

/// Read a header as a `&str`, treating a non-ASCII value as absent.
fn header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// htmx sends `"true"` for its boolean headers; anything else (including the
/// header being absent) is false.
fn header_is_true(headers: &HeaderMap, name: &HeaderName) -> bool {
    header(headers, name) == Some("true")
}

/// Whether htmx sent this request. The one definition of that question:
/// [`HxRequest`], the pipeline's [`Session::is_htmx`](crate::session::Session::is_htmx)
/// flag, and [`htmx_only`] all route through here, so they cannot drift into
/// disagreeing about what counts as an htmx request.
pub(crate) fn sent_by_htmx(headers: &HeaderMap) -> bool {
    header_is_true(headers, &HX_REQUEST)
}

/// Whether htmx wants a whole document back rather than a piece: a boosted
/// navigation, a history restore, or `HX-Request-Type: full`. Such a response
/// replaces the `<body>`, so a layout-less fragment would strip the chrome.
pub(crate) fn wants_whole_document(headers: &HeaderMap) -> bool {
    header_is_true(headers, &HX_BOOSTED)
        || header_is_true(headers, &HX_HISTORY_RESTORE)
        || header(headers, &HX_REQUEST_TYPE) == Some("full")
}

/// An element htmx identified, in the `tag#id` form htmx 4 sends
/// ([`HxSource`], [`HxTarget`]).
///
/// htmx builds this as `` `${tagName.toLowerCase()}${id ? "#" + encodeURI(id) : ""}` ``,
/// so [`tag`](Self::tag) is always present and lowercase, while [`id`](Self::id)
/// is absent for an element that has none.
///
/// The id is **`encodeURI`-encoded by htmx and left that way here** — it is not
/// percent-decoded on your behalf, because a half-decoded id that silently
/// stopped matching would be harder to debug than an obviously-encoded one. Ids
/// needing encoding are rare (`encodeURI` leaves alphanumerics, `-`, `_` and
/// most punctuation alone), but decode it yourself if you allow exotic ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HxElement {
    tag: String,
    id: Option<String>,
}

impl HxElement {
    /// Parse htmx's `tag#id` (or bare `tag`) form. Returns `None` for an empty
    /// string, which is not something htmx produces.
    fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        Some(match raw.split_once('#') {
            // A `#` with nothing after it isn't a real id — htmx only appends
            // `#` when there *is* an id — so treat it as tag-only rather than
            // handing back `Some("")`.
            Some((tag, id)) if !id.is_empty() => Self {
                tag: tag.to_string(),
                id: Some(id.to_string()),
            },
            Some((tag, _)) => Self {
                tag: tag.to_string(),
                id: None,
            },
            None => Self {
                tag: raw.to_string(),
                id: None,
            },
        })
    }

    /// The element's lowercase tag name (`"button"`, `"div"`).
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The element's id, still `encodeURI`-encoded, or `None` if it has none.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

/// Whether this request came from htmx at all (`HX-Request: true`).
///
/// The usual reason to branch: return a bare fragment to htmx and a full page to
/// a normal navigation, from one route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HxRequest(pub bool);

/// Whether this request came from an element under `hx-boost` (`HX-Boosted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HxBoosted(pub bool);

/// Whether htmx is restoring this page from its history cache
/// (`HX-History-Restore-Request`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HxHistoryRestoreRequest(pub bool);

/// The browser's current URL (`HX-Current-URL`), `None` if absent or unparseable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HxCurrentUrl(pub Option<Uri>);

/// The element that triggered this request (`HX-Source`) — htmx 4's replacement
/// for htmx 2's `HX-Trigger` request header, in `tag#id` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HxSource(pub Option<HxElement>);

/// The element the response will be swapped into (`HX-Target`), in `tag#id` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HxTarget(pub Option<HxElement>);

/// What htmx intends to do with the response (`HX-Request-Type`) — new in htmx 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HxRequestKind {
    /// A fragment swapped into part of the page.
    Partial,
    /// A whole-document request (a boosted navigation, or history restoration).
    Full,
}

/// The request's [`HxRequestKind`], `None` when the header is absent or holds a
/// value this htmx version didn't define.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HxRequestType(pub Option<HxRequestKind>);

macro_rules! bool_extractor {
    ($ty:ident, $header:expr) => {
        impl<S: Send + Sync> FromRequestParts<S> for $ty {
            type Rejection = Infallible;

            async fn from_request_parts(
                parts: &mut Parts,
                _state: &S,
            ) -> Result<Self, Self::Rejection> {
                Ok(Self(header_is_true(&parts.headers, &$header)))
            }
        }
    };
}

bool_extractor!(HxRequest, HX_REQUEST);
bool_extractor!(HxBoosted, HX_BOOSTED);
bool_extractor!(HxHistoryRestoreRequest, HX_HISTORY_RESTORE);

impl<S: Send + Sync> FromRequestParts<S> for HxCurrentUrl {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            header(&parts.headers, &HX_CURRENT_URL).and_then(|raw| raw.parse().ok()),
        ))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for HxSource {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            header(&parts.headers, &HX_SOURCE).and_then(HxElement::parse),
        ))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for HxTarget {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            header(&parts.headers, &HX_TARGET).and_then(HxElement::parse),
        ))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for HxRequestType {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(header(&parts.headers, &HX_REQUEST_TYPE).and_then(
            |raw| match raw {
                "partial" => Some(HxRequestKind::Partial),
                "full" => Some(HxRequestKind::Full),
                // Unknown value: `None` rather than a guess, so a future htmx
                // adding a third kind degrades to "don't know" instead of lying.
                _ => None,
            },
        )))
    }
}

/// A response header value that isn't representable as an HTTP header (a
/// newline, a non-ASCII byte). Rendered as a 500 rather than dropped, so a bad
/// value can't silently turn into "htmx just didn't do the thing".
#[derive(Debug)]
pub struct InvalidHxHeader {
    header: HeaderName,
}

impl IntoResponse for InvalidHxHeader {
    fn into_response(self) -> Response {
        tracing::error!(
            header = %self.header,
            "htmx response header value is not a valid HTTP header value; sending 500",
        );
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "invalid htmx response header value",
        )
            .into_response()
    }
}

/// The `HX-Redirect` value for `url`: unchanged when its scheme is harmless, `/` otherwise.
///
/// htmx assigns this header's value to `location.href` (checked against the vendored
/// `htmx.min.js`), so a `javascript:` URL would run as script. A scheme filter
/// ([`sanitize_url_or`](onrush_view::sanitize_url_or)), not open-redirect protection.
pub fn hx_redirect_value(url: String) -> String {
    onrush_view::sanitize_url_or(&url, "/").into_owned()
}

/// The `HX-Location` value for `value`: a URL, or htmx's JSON form, with the scheme filter
/// applied to the URL (the JSON's `path`).
///
/// htmx hands the URL to its own request machinery, which *evaluates* an action starting
/// with `js:`/`javascript:`, so it must be filtered like `HX-Redirect`. A JSON value that
/// does not parse, or whose `path` is not a string, becomes `/`. A plain URL that contains
/// whitespace or a comma is sent in the JSON form (`{"path": ..}`): htmx reads a non-JSON
/// value with a loose `key: value` syntax, in which `/x path:js:alert(1)` would smuggle in a
/// `path` the filter never saw. Scheme filter only, not open-redirect protection.
pub fn hx_location_value(value: String) -> String {
    if value.starts_with('{') {
        return match serde_json::from_str::<serde_json::Value>(&value) {
            Ok(serde_json::Value::Object(mut map)) => {
                if let Some(path) = map.get("path") {
                    let clean = match path.as_str() {
                        Some(p) => onrush_view::sanitize_url_or(p, "/").into_owned(),
                        None => "/".to_string(),
                    };
                    map.insert("path".into(), serde_json::Value::String(clean));
                }
                serde_json::Value::Object(map).to_string()
            }
            _ => "/".to_string(),
        };
    }
    let clean = onrush_view::sanitize_url_or(&value, "/").into_owned();
    if clean.chars().any(|c| c.is_whitespace() || c == ',') {
        return serde_json::json!({ "path": clean }).to_string();
    }
    clean
}

macro_rules! string_response_header {
    ($(#[$meta:meta])* $ty:ident, $header:expr) => {
        string_response_header!($(#[$meta])* $ty, $header, |v: String| v, "");
    };
    ($(#[$meta:meta])* $ty:ident, $header:expr, $filter:expr, $filter_doc:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $ty(String);

        impl $ty {
            #[doc = concat!("Set this response's `", stringify!($ty), "` header value.", $filter_doc)]
            pub fn new(value: impl Into<String>) -> Self {
                let filter: fn(String) -> String = $filter;
                Self(filter(value.into()))
            }
        }

        impl IntoResponseParts for $ty {
            type Error = InvalidHxHeader;

            fn into_response_parts(
                self,
                mut res: ResponseParts,
            ) -> Result<ResponseParts, Self::Error> {
                let value = HeaderValue::from_str(&self.0)
                    .map_err(|_| InvalidHxHeader { header: $header })?;
                res.headers_mut().insert($header, value);
                Ok(res)
            }
        }
    };
}

string_response_header!(
    /// Swap this response into a different element than the one that asked
    /// (`HX-Retarget`) — a CSS selector.
    HxRetarget,
    HX_RETARGET
);
string_response_header!(
    /// Override the swap style for this response (`HX-Reswap`) — any value
    /// `hx-swap` accepts, e.g. `"outerHTML"` or `"none"`.
    HxReswap,
    HX_RESWAP
);
string_response_header!(
    /// Swap only the part of this response matching a CSS selector
    /// (`HX-Reselect`).
    HxReselect,
    HX_RESELECT
);
string_response_header!(
    /// Tell the browser to navigate to a URL (`HX-Redirect`) — a full page load,
    /// not a swap.
    ///
    /// This is the htmx-aware counterpart to an ordinary 3xx: a `302` to an htmx
    /// request is followed by `fetch` and the *redirect target* gets swapped in,
    /// which is rarely what a form post wants.
    ///
    /// The URL's scheme is filtered (see [`hx_redirect_value`]): htmx assigns the value to
    /// `location.href`, so `javascript:` would run as script. A refused URL becomes `/`.
    /// This is a scheme filter, not open-redirect protection.
    HxRedirect,
    HX_REDIRECT,
    hx_redirect_value,
    " The URL is scheme-filtered: a refused one becomes `/`."
);
string_response_header!(
    /// Navigate client-side without a full page load (`HX-Location`).
    ///
    /// The value is a URL, or htmx's JSON form (`{"path": "/x", "target": "#main"}`); the URL
    /// (or the JSON's `path`) is scheme-filtered, see [`hx_location_value`]. A refused URL
    /// becomes `/`. This is a scheme filter, not open-redirect protection.
    HxLocation,
    HX_LOCATION,
    hx_location_value,
    " The URL (or the JSON form's `path`) is scheme-filtered: a refused one becomes `/`."
);
string_response_header!(
    /// Fire a client-side event after the swap (`HX-Trigger`) — an event name,
    /// or a JSON object mapping event names to detail payloads.
    ///
    /// Unrelated to htmx 2's `HX-Trigger` *request* header, which htmx 4 replaced
    /// with [`HxSource`].
    HxTrigger,
    HX_TRIGGER
);

/// Tell the client to do a full page reload (`HX-Refresh: true`).
///
/// A unit struct rather than a `bool` wrapper: htmx acts on the header's mere
/// presence, so `HxRefresh(false)` would read like "don't refresh" while still
/// refreshing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HxRefresh;

impl IntoResponseParts for HxRefresh {
    type Error = Infallible;

    fn into_response_parts(self, mut res: ResponseParts) -> Result<ResponseParts, Self::Error> {
        res.headers_mut()
            .insert(HX_REFRESH, HeaderValue::from_static("true"));
        Ok(res)
    }
}

/// A response with htmx headers attached, built fluently.
///
/// The header types above compose as a tuple, which is fine for one or two and
/// unwieldy past that. [`HxResponseExt::hx`] starts a builder over anything that
/// is already a response:
///
/// ```no_run
/// # use onrush_web::prelude::*;
/// # fn example(body: String) -> Response {
/// Html(body)
///     .hx()
///     .retarget("#errors")
///     .reswap("innerHTML")
///     .trigger("validation-failed")
///     .into_response()
/// # }
/// ```
///
/// Identical in effect to the tuple form; it just reads better as the list
/// grows, and it works on a `Response` you already have (from `render_template`,
/// say) where a tuple would need destructuring.
pub struct HxResponse {
    resp: Response,
    /// The first header whose value couldn't be represented. Held rather than
    /// returned so the builder stays chainable, and turned into a 500 at
    /// [`into_response`](IntoResponse::into_response) — never dropped, for the
    /// same reason [`InvalidHxHeader`] exists.
    invalid: Option<HeaderName>,
}

impl HxResponse {
    /// Wrap an existing response so htmx headers can be chained onto it.
    pub fn new(inner: impl IntoResponse) -> Self {
        Self {
            resp: inner.into_response(),
            invalid: None,
        }
    }

    fn set(mut self, name: HeaderName, value: &str) -> Self {
        // A value that already failed wins: report the first problem, and don't
        // let a later good header make the response look fine.
        if self.invalid.is_some() {
            return self;
        }
        match HeaderValue::from_str(value) {
            Ok(v) => {
                self.resp.headers_mut().insert(name, v);
            }
            Err(_) => self.invalid = Some(name),
        }
        self
    }

    /// Swap into a different element than the one that asked (`HX-Retarget`).
    pub fn retarget(self, selector: impl AsRef<str>) -> Self {
        self.set(HX_RETARGET, selector.as_ref())
    }

    /// Override the swap style (`HX-Reswap`) — any value `hx-swap` accepts.
    pub fn reswap(self, swap: impl AsRef<str>) -> Self {
        self.set(HX_RESWAP, swap.as_ref())
    }

    /// Use only the part of this response matching a CSS selector (`HX-Reselect`).
    pub fn reselect(self, selector: impl AsRef<str>) -> Self {
        self.set(HX_RESELECT, selector.as_ref())
    }

    /// Navigate the browser to a URL (`HX-Redirect`) — a full page load.
    ///
    /// The URL is scheme-filtered ([`hx_redirect_value`]); a refused one becomes `/`.
    pub fn redirect(self, url: impl AsRef<str>) -> Self {
        self.set(HX_REDIRECT, &hx_redirect_value(url.as_ref().to_string()))
    }

    /// Navigate client-side, without a full page load (`HX-Location`).
    ///
    /// The URL, or the `path` of the JSON form, is scheme-filtered ([`hx_location_value`]);
    /// a refused one becomes `/`.
    pub fn location(self, url: impl AsRef<str>) -> Self {
        self.set(HX_LOCATION, &hx_location_value(url.as_ref().to_string()))
    }

    /// Fire a client-side event after the swap (`HX-Trigger`) — an event name, or
    /// a JSON object mapping event names to detail payloads.
    pub fn trigger(self, event: impl AsRef<str>) -> Self {
        self.set(HX_TRIGGER, event.as_ref())
    }

    /// Tell the client to do a full page reload (`HX-Refresh`).
    pub fn refresh(mut self) -> Self {
        self.resp
            .headers_mut()
            .insert(HX_REFRESH, HeaderValue::from_static("true"));
        self
    }
}

impl IntoResponse for HxResponse {
    fn into_response(self) -> Response {
        match self.invalid {
            Some(header) => InvalidHxHeader { header }.into_response(),
            None => self.resp,
        }
    }
}

/// Start an [`HxResponse`] from anything that is already a response.
pub trait HxResponseExt: IntoResponse + Sized {
    /// Attach htmx headers to this response, fluently.
    fn hx(self) -> HxResponse {
        HxResponse::new(self)
    }
}

impl<T: IntoResponse> HxResponseExt for T {}

/// Middleware rejecting any request htmx didn't send — for fragment endpoints.
///
/// A route that returns a bare partial renders as an unstyled, chrome-less scrap
/// if someone opens it directly in a browser (or a crawler indexes it). Layer
/// this on those routes:
///
/// ```no_run
/// # use onrush_web::prelude::*;
/// # use onrush_web::htmx::htmx_only;
/// # fn example(router: Router<AppState>) -> Router<AppState> {
/// router.layer(from_fn(htmx_only))
/// # }
/// ```
///
/// Non-htmx requests get a **404**, not a 403: the endpoint's existence isn't
/// something a direct visitor needs confirmed, and a 404 is what they'd see if
/// the fragment simply weren't routed. To send them to the full page instead,
/// write your own `from_fn` returning `redirect("/posts")` — the check itself is
/// one call to this module's `HxRequest`.
///
/// This guards against *stumbling in*, not against forgery: `HX-Request` is a
/// plain header any client can set. It is not an authorization control, and
/// nothing here should be the only thing standing between a user and data they
/// shouldn't see.
pub async fn htmx_only(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if sent_by_htmx(req.headers()) {
        next.run(req).await
    } else {
        // Empty 404: the pipeline restyles it like every other framework 404.
        axum::http::StatusCode::NOT_FOUND.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::Html;
    use axum::http::Request;
    use axum::response::IntoResponse;

    fn parts_with(headers: &[(&str, &str)]) -> Parts {
        let mut req = Request::builder();
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        req.body(()).unwrap().into_parts().0
    }

    async fn extract<T: FromRequestParts<()>>(headers: &[(&str, &str)]) -> T {
        let mut parts = parts_with(headers);
        match T::from_request_parts(&mut parts, &()).await {
            Ok(value) => value,
            Err(_) => unreachable!("these extractors are infallible"),
        }
    }

    #[tokio::test]
    async fn hx_request_is_true_only_for_the_literal_true() {
        assert!(extract::<HxRequest>(&[("HX-Request", "true")]).await.0);
        // htmx only ever sends "true"; anything else is not an htmx request.
        assert!(!extract::<HxRequest>(&[("HX-Request", "false")]).await.0);
        assert!(!extract::<HxRequest>(&[("HX-Request", "1")]).await.0);
        assert!(!extract::<HxRequest>(&[]).await.0);
    }

    #[tokio::test]
    async fn boolean_extractors_read_their_own_header() {
        // Each must read *its* header, not just any HX-* one — a copy-paste slip
        // in the macro would otherwise pass a single-header test.
        assert!(extract::<HxBoosted>(&[("HX-Boosted", "true")]).await.0);
        assert!(!extract::<HxBoosted>(&[("HX-Request", "true")]).await.0);
        assert!(
            extract::<HxHistoryRestoreRequest>(&[("HX-History-Restore-Request", "true")])
                .await
                .0
        );
        assert!(
            !extract::<HxHistoryRestoreRequest>(&[("HX-Boosted", "true")])
                .await
                .0
        );
    }

    #[tokio::test]
    async fn source_and_target_parse_htmx_4s_tag_hash_id_form() {
        let source = extract::<HxSource>(&[("HX-Source", "button#save")]).await.0;
        let source = source.expect("a well-formed HX-Source parses");
        assert_eq!(source.tag(), "button");
        assert_eq!(source.id(), Some("save"));

        // htmx omits the `#` entirely for an element with no id.
        let bare = extract::<HxTarget>(&[("HX-Target", "div")]).await.0;
        let bare = bare.expect("a bare tag parses");
        assert_eq!(bare.tag(), "div");
        assert_eq!(bare.id(), None);

        assert_eq!(extract::<HxSource>(&[]).await.0, None);
    }

    #[test]
    fn element_parsing_edge_cases() {
        assert_eq!(HxElement::parse(""), None);
        // A trailing `#` is not an id — don't hand back `Some("")`.
        assert_eq!(HxElement::parse("div#").unwrap().id(), None);
        // Ids may legitimately contain `#`-free encodeURI output; only the first
        // `#` separates tag from id.
        let el = HxElement::parse("li#item%20one").unwrap();
        assert_eq!(el.tag(), "li");
        assert_eq!(el.id(), Some("item%20one"));
    }

    #[tokio::test]
    async fn request_type_maps_htmx_4s_two_values_and_nothing_else() {
        assert_eq!(
            extract::<HxRequestType>(&[("HX-Request-Type", "partial")])
                .await
                .0,
            Some(HxRequestKind::Partial)
        );
        assert_eq!(
            extract::<HxRequestType>(&[("HX-Request-Type", "full")])
                .await
                .0,
            Some(HxRequestKind::Full)
        );
        // An unknown value is "don't know", never a defaulted guess.
        assert_eq!(
            extract::<HxRequestType>(&[("HX-Request-Type", "sometime-later")])
                .await
                .0,
            None
        );
        assert_eq!(extract::<HxRequestType>(&[]).await.0, None);
    }

    #[tokio::test]
    async fn current_url_parses_and_tolerates_garbage() {
        let url = extract::<HxCurrentUrl>(&[("HX-Current-URL", "https://example.test/a?b=c")])
            .await
            .0
            .expect("a valid URL parses");
        assert_eq!(url.path(), "/a");
        assert_eq!(url.query(), Some("b=c"));
        // An unparseable value degrades to None rather than failing the request.
        assert_eq!(
            extract::<HxCurrentUrl>(&[("HX-Current-URL", "")]).await.0,
            None
        );
    }

    #[test]
    fn response_headers_land_on_the_response_under_their_real_names() {
        let resp = (
            HxRetarget::new("#results"),
            HxReswap::new("outerHTML"),
            HxTrigger::new("saved"),
            HxRefresh,
            "body",
        )
            .into_response();
        let headers = resp.headers();
        assert_eq!(headers.get("HX-Retarget").unwrap(), "#results");
        assert_eq!(headers.get("HX-Reswap").unwrap(), "outerHTML");
        assert_eq!(headers.get("HX-Trigger").unwrap(), "saved");
        assert_eq!(headers.get("HX-Refresh").unwrap(), "true");
    }

    #[test]
    fn each_string_header_uses_its_own_name() {
        // Same reasoning as the boolean case: catch a macro invocation wired to
        // the wrong constant.
        for (resp, name, value) in [
            (
                (HxReselect::new("#a"), "body").into_response(),
                "HX-Reselect",
                "#a",
            ),
            (
                (HxRedirect::new("/login"), "body").into_response(),
                "HX-Redirect",
                "/login",
            ),
            (
                (HxLocation::new("/dash"), "body").into_response(),
                "HX-Location",
                "/dash",
            ),
        ] {
            assert_eq!(
                resp.headers().get(name).unwrap(),
                value,
                "{name} was not set by its own type"
            );
            // And it set exactly one HX-* header, not several.
            let hx_count = resp
                .headers()
                .keys()
                .filter(|k| k.as_str().starts_with("hx-"))
                .count();
            assert_eq!(hx_count, 1, "{name} set more than one HX-* header");
        }
    }

    #[test]
    fn hx_redirect_refuses_a_script_scheme_in_every_emitter() {
        for bad in [
            "javascript:alert(1)",
            "js:alert(1)",
            "data:text/html,x",
            " JavaScript:x",
        ] {
            let typed = (HxRedirect::new(bad), "body").into_response();
            assert_eq!(
                typed.headers().get("HX-Redirect").unwrap(),
                "/",
                "typed {bad:?}"
            );
            let built = Html("body").hx().redirect(bad).into_response();
            assert_eq!(
                built.headers().get("HX-Redirect").unwrap(),
                "/",
                "builder {bad:?}"
            );
        }
        // Harmless URLs pass untouched, and the raw tuple/typed form still carries them.
        let ok = (HxRedirect::new("/posts?a=1"), "body").into_response();
        assert_eq!(ok.headers().get("HX-Redirect").unwrap(), "/posts?a=1");
        let ok = Html("body")
            .hx()
            .redirect("https://example.com/x")
            .into_response();
        assert_eq!(
            ok.headers().get("HX-Redirect").unwrap(),
            "https://example.com/x"
        );
    }

    #[test]
    fn hx_location_filters_the_plain_url_and_the_json_path() {
        let loc = |resp: Response| -> String {
            resp.headers()
                .get("HX-Location")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };
        for bad in ["javascript:alert(1)", "js:alert(1)", "path:js:alert(1)"] {
            assert_eq!(
                loc((HxLocation::new(bad), "b").into_response()),
                "/",
                "typed {bad:?}"
            );
            assert_eq!(
                loc(Html("b").hx().location(bad).into_response()),
                "/",
                "builder {bad:?}"
            );
        }
        // The JSON form: `path` is filtered, the other keys survive.
        let json = r##"{"path":"javascript:alert(1)","target":"#main"}"##;
        for resp in [
            (HxLocation::new(json), "b").into_response(),
            Html("b").hx().location(json).into_response(),
        ] {
            let v: serde_json::Value = serde_json::from_str(&loc(resp)).unwrap();
            assert_eq!(v["path"], "/");
            assert_eq!(v["target"], "#main");
        }
        let ok: serde_json::Value = serde_json::from_str(&loc((
            HxLocation::new(r##"{"path":"/dash","target":"#main"}"##),
            "b",
        )
            .into_response()))
        .unwrap();
        assert_eq!(ok["path"], "/dash");
        // A non-string path, and JSON that does not parse, are refused outright.
        assert_eq!(
            loc((HxLocation::new(r#"{"path":["x"]}"#), "b").into_response()),
            r#"{"path":"/"}"#
        );
        assert_eq!(
            loc((HxLocation::new("{not json"), "b").into_response()),
            "/"
        );
        // htmx reads a non-JSON value as `key: value` pairs, so whitespace/comma is moved
        // into the JSON form rather than left for it to find a `path:` key in.
        let smuggled = loc((HxLocation::new("/x path:js:alert(1)"), "b").into_response());
        let v: serde_json::Value = serde_json::from_str(&smuggled).unwrap();
        assert_eq!(v["path"], "/x path:js:alert(1)");
        let smuggled = loc((HxLocation::new("/x,path:js:alert(1)"), "b").into_response());
        assert!(smuggled.starts_with('{'), "{smuggled}");
        // A plain harmless URL is unchanged.
        assert_eq!(
            loc((HxLocation::new("/dash?a=1"), "b").into_response()),
            "/dash?a=1"
        );
    }

    #[test]
    fn the_builder_sets_the_same_headers_as_the_tuple_form() {
        let built = Html("body")
            .hx()
            .retarget("#results")
            .reswap("innerHTML")
            .trigger("saved")
            .refresh()
            .into_response();
        let tupled = (
            HxRetarget::new("#results"),
            HxReswap::new("innerHTML"),
            HxTrigger::new("saved"),
            HxRefresh,
            Html("body"),
        )
            .into_response();
        for name in ["HX-Retarget", "HX-Reswap", "HX-Trigger", "HX-Refresh"] {
            assert_eq!(
                built.headers().get(name),
                tupled.headers().get(name),
                "{name} differs between the builder and the tuple form"
            );
        }
        assert_eq!(built.status(), tupled.status());
    }

    #[test]
    fn the_builder_covers_every_response_header() {
        let resp = Html("body")
            .hx()
            .reselect("#a")
            .redirect("/login")
            .location("/dash")
            .into_response();
        assert_eq!(resp.headers().get("HX-Reselect").unwrap(), "#a");
        assert_eq!(resp.headers().get("HX-Redirect").unwrap(), "/login");
        assert_eq!(resp.headers().get("HX-Location").unwrap(), "/dash");
    }

    #[test]
    fn the_builder_reports_a_bad_value_as_a_500_rather_than_skipping_it() {
        // Same contract as the standalone types: an unrepresentable value must
        // not leave a 200 whose header quietly went missing.
        let resp = Html("body")
            .hx()
            .retarget("bad\nvalue")
            .trigger("saved")
            .into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().get("HX-Retarget").is_none());
        // The later, valid header must not rescue the response either.
        assert!(resp.headers().get("HX-Trigger").is_none());
    }

    #[tokio::test]
    async fn htmx_only_passes_htmx_through_and_404s_everyone_else() {
        use axum::Router;
        use axum::body::Body;
        use axum::routing::get;
        use tower::ServiceExt;

        fn app() -> Router {
            Router::new()
                .route("/frag", get(|| async { "fragment" }))
                .layer(axum::middleware::from_fn(htmx_only))
        }

        let resp = app()
            .oneshot(
                Request::builder()
                    .uri("/frag")
                    .header("HX-Request", "true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        let resp = app()
            .oneshot(Request::builder().uri("/frag").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);

        // A non-"true" value is not an htmx request either — same rule as the
        // extractor, because both go through `sent_by_htmx`.
        let resp = app()
            .oneshot(
                Request::builder()
                    .uri("/frag")
                    .header("HX-Request", "false")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
    }

    #[test]
    fn an_unrepresentable_header_value_is_a_500_not_a_dropped_header() {
        // A newline can't go in a header value. The response must fail loudly
        // rather than come back 200 with the header quietly missing, which would
        // look to the client exactly like "htmx ignored it".
        let resp = (HxRetarget::new("bad\nvalue"), "body").into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().get("HX-Retarget").is_none());
    }
}
