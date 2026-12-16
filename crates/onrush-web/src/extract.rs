//! Request extractors tuned for rush handlers.
//!
//! - [`Conn`] is the one a [`Controller`](crate::Controller) action takes: the
//!   state, the session, the path segments, the params and any uploaded files,
//!   already extracted, with the render/redirect helpers hanging off it.
//! - [`Session`] pulls the request's signed session out of the extensions the
//!   [`middleware`](crate::middleware) put there.
//! - [`Params`] parses a form body into a plain `BTreeMap<String, String>` — the
//!   exact shape [`onrush_orm::Changeset::cast`] wants, so a create action is a
//!   two-liner. (For forms with file inputs, see
//!   [`FormData`](crate::upload::FormData), which yields the same map *plus* the
//!   uploaded files.)
//!
//! `Session`, `Params` and `State<AppState>` remain ordinary axum extractors —
//! [`Conn`] is what a *controller* takes, not a replacement for them: a
//! hand-wired route composes whichever extractors it wants, exactly as before.

use std::collections::BTreeMap;

use axum::extract::rejection::RawPathParamsRejection;
use axum::extract::{FromRef, FromRequest, FromRequestParts, RawPathParams, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::state::AppState;
use crate::upload::UploadedFile;
use onrush_core::Error;
use onrush_core::error::{ErrorKind, PendingErrorPage};

pub use crate::memoize::MemoCache;
pub use crate::session::Session;

impl<S: Send + Sync> FromRequestParts<S> for Session {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // The pipelines always insert a Session; if it's missing we're being used
        // outside any pipeline, so hand back a fresh empty one rather than failing
        // the request — but say so in development, because "the session silently
        // doesn't persist" is the single most confusing way to misconfigure an app.
        if let Some(session) = parts.extensions.get::<Session>() {
            return Ok(session.clone());
        }
        if parts
            .extensions
            .get::<crate::middleware::Pipelined>()
            .is_none()
        {
            crate::middleware::warn_unpipelined_session(parts.uri.path());
        }
        Ok(Session::empty())
    }
}

impl<S: Send + Sync> FromRequestParts<S> for MemoCache {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Mirrors the `Session` extractor above exactly: the pipelines always insert a
        // `MemoCache`, so a missing one means this route runs outside any pipeline. A
        // fresh cache here would look like memoization is working (calls still return
        // the right value) while silently *never sharing* across the controller,
        // template, and live-view call sites the feature exists for — even more
        // deceptive than the session case, where at least reads/writes work within
        // that one handler. Warn with the same fix, in the same voice.
        if let Some(cache) = parts.extensions.get::<MemoCache>() {
            return Ok(cache.clone());
        }
        if parts
            .extensions
            .get::<crate::middleware::Pipelined>()
            .is_none()
        {
            crate::middleware::warn_unpipelined_memoize_cache(parts.uri.path());
        }
        Ok(MemoCache::new())
    }
}

/// The request's parameters — **query string and form body merged** into string
/// key/value pairs, ready to feed a [`Changeset`](onrush_orm::Changeset).
///
/// Phoenix hands every action one `params` map; so does rush. On a `GET` (no
/// body) the map holds the query-string pairs, so `?page=2&q=rust` in an
/// `index` action is `params.get("page")` / `params.get("q")`. On a `POST`/
/// `PUT` the form fields land in the same map; a key present in **both** takes
/// the body's value (the submitted form wins over the URL it was posted to).
///
/// **Repeated keys are not lost.** A multi-select or checkbox group submits the
/// same name several times (`tags=a&tags=b`, or the `tags[]=a&tags[]=b`
/// convention — the `[]` suffix is stripped). The *bare* key keeps the last
/// value (so scalar reads never change meaning), and every value is additionally
/// stored under indexed keys (`tags[0]`, `tags[1]`, …) that
/// [`get_all`](Self::get_all) reads back in submission order.
///
/// A handler takes `Params(params): Params` and gets a `BTreeMap<String, String>`,
/// which is exactly what `repo.create::<MyResource>(&params)` expects:
///
/// ```ignore
/// async fn create(State(state): State<AppState>, Params(params): Params) -> Result<Response> {
///     let post: Post = state.repo().create::<Post>(&params).await?;
///     Ok(redirect(&format!("/posts/{}", post.id)))
/// }
/// ```
///
/// `Params` also derefs to the map, so an un-destructured `params: Params` can be
/// read directly: `params.get("title")` (an `Option<&str>`), `params.len()`,
/// `&*params` where a `&BTreeMap` is wanted — no `params.0` required.
///
/// `Params` also accepts `multipart/form-data` bodies transparently — the text
/// fields land in the same map (so a form that *gains* a file input doesn't break
/// the handlers that only read its text fields, and the `_method` override keeps
/// working for multipart forms). Uploaded **files are not available** through
/// `Params`, though: a handler that wants them takes a [`Conn`] (in a
/// controller) or extracts [`FormData`](crate::upload::FormData) instead. In
/// development, `Params` warns when it drops files so the mismatch can't go
/// unnoticed.
#[derive(Debug, Clone)]
pub struct Params(pub BTreeMap<String, String>);

impl Params {
    /// Build form inputs from decoded pairs in a seed or test. Repeated names keep
    /// their submission order, just as they do in a browser request.
    ///
    /// ```
    /// use onrush_web::Params;
    /// let input = Params::from_pairs([("score", "4"), ("score", "7")]);
    /// assert_eq!(input.get_all("score"), ["4", "7"]);
    /// assert_eq!(input.get("score"), Some("7"));
    /// ```
    pub fn from_pairs<K: Into<String>, V: Into<String>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self(collect_params(
            pairs.into_iter().map(|(k, v)| (k.into(), v.into())),
        ))
    }

    /// The value submitted for `name`, if any (a convenience over the map's
    /// `get`, returning `Option<&str>` instead of `Option<&String>`). For a
    /// repeated key this is the **last** value; use [`get_all`](Self::get_all)
    /// for the whole list.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Every value submitted for `name`, in submission order — the multi-select /
    /// checkbox-group reader. Reads the indexed keys (`name[0]`, `name[1]`, …)
    /// the parser stores for repeated submissions; a key sent once yields a
    /// one-element list, an absent key an empty one.
    ///
    /// ```ignore
    /// // <select name="tags" multiple> submitting tags=rust&tags=web:
    /// let tags: Vec<&str> = params.get_all("tags"); // ["rust", "web"]
    /// ```
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        get_all_in(&self.0, name)
    }

    /// One optional scalar. Reject repeated or indexed values instead of silently
    /// choosing a balance, revision or other value that must be unambiguous.
    pub fn single(&self, name: &str) -> onrush_core::Result<Option<&str>> {
        let prefix = format!("{name}[");
        if self
            .0
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(key, _)| key.starts_with(&prefix))
        {
            return Err(Error::invalid_builtin(
                "form_single",
                "Expected a single form value.",
            ));
        }
        Ok(self.get(name))
    }

    /// Group `lines[2][price]` and `lines[2][quantity]` into row 2. Indices
    /// are canonical unsigned integers. Gaps are preserved and rows sort by
    /// number. A large index never allocates the rows before it.
    ///
    /// Repeated fields (including checkbox pairs) keep their usual last value
    /// and [`get_all`](Self::get_all) behavior. Malformed row names give a 400.
    /// Use `conn.input().rows("lines")?` for a write. Row indices are form
    /// positions, never authorization to access the corresponding database id.
    pub fn rows(&self, name: &str) -> onrush_core::Result<BTreeMap<usize, Params>> {
        fn index(text: &str) -> Option<usize> {
            let value = text.parse::<usize>().ok()?;
            (value.to_string() == text).then_some(value)
        }
        let invalid = || Error::bad_request("Expected a form field like lines[0][price].");
        if name.is_empty() || name.contains(['[', ']']) || self.0.contains_key(name) {
            return Err(invalid());
        }
        let prefix = format!("{name}[");
        let mut rows = BTreeMap::new();
        let mut repeats = BTreeMap::new();
        for (key, value) in self.0.range(prefix.clone()..) {
            let Some(rest) = key.strip_prefix(&prefix) else {
                break;
            };
            let (position, rest) = rest.split_once("][").ok_or_else(invalid)?;
            let position = index(position).ok_or_else(invalid)?;
            let (field, suffix) = rest.split_once(']').ok_or_else(invalid)?;
            if field.is_empty() || field.contains('[') {
                return Err(invalid());
            }
            // collect_params adds [0], [1], ... for repeated names.
            if !suffix.is_empty() {
                suffix
                    .strip_prefix('[')
                    .and_then(|v| v.strip_suffix(']'))
                    .and_then(index)
                    .ok_or_else(invalid)?;
                *repeats.entry((position, field)).or_insert(0usize) += 1;
            }
            let row = rows
                .entry(position)
                .or_insert_with(|| Params(BTreeMap::new()));
            row.0.insert(format!("{field}{suffix}"), value.clone());
        }
        // Only accept the representation collect_params emits. A dangling
        // or sparse third index would make get and get_all disagree.
        for ((position, field), count) in repeats {
            let row = &rows[&position];
            let values = row.get_all(field);
            if count < 2 || values.len() != count || values.last().copied() != row.get(field) {
                return Err(invalid());
            }
        }
        Ok(rows)
    }

    /// Index for a new form row after the highest submitted index, or zero
    /// for an empty group. Removing a middle row must never reuse a later row's
    /// control names. Validates the same keys as [`Self::rows`].
    ///
    /// The index is local to this form. Never use it as a database id.
    pub fn next_row_index(&self, name: &str) -> onrush_core::Result<usize> {
        match self.rows(name)?.last_key_value() {
            None => Ok(0),
            Some((last, _)) => last.checked_add(1).ok_or_else(|| {
                Error::invalid_builtin("form_row_index", "Form row index is too large.")
            }),
        }
    }

    /// The underlying map.
    pub fn into_inner(self) -> BTreeMap<String, String> {
        self.0
    }
}

/// [`Params::get_all`] over a raw map — shared with
/// [`FormData`](crate::upload::FormData), whose multipart fields follow the same
/// indexed-key convention.
pub(crate) fn get_all_in<'m>(map: &'m BTreeMap<String, String>, name: &str) -> Vec<&'m str> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while let Some(v) = map.get(&format!("{name}[{i}]")) {
        out.push(v.as_str());
        i += 1;
    }
    if out.is_empty()
        && let Some(v) = map.get(name)
    {
        out.push(v.as_str());
    }
    out
}

/// Maximum decoded pairs in either a query string or urlencoded body.
pub const MAX_PARAMS: usize = 1024;
/// Bound cardinality before serde allocates any key/value strings.
#[allow(clippy::result_large_err)] // Matches the extractor rejection type.
pub(crate) fn check_param_count(input: &[u8]) -> Result<(), Response> {
    if input
        .split(|b| *b == b'&')
        .filter(|part| !part.is_empty())
        .take(MAX_PARAMS + 1)
        .count()
        > MAX_PARAMS
    {
        Err(crate::error::pending_response(PendingErrorPage::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorKind::PayloadTooLarge,
            "too_many_parameters",
            "Too many parameters.",
        )))
    } else {
        Ok(())
    }
}

/// Fold raw `(key, value)` pairs into the params map, preserving repeated keys.
///
/// The rules (shared by the query-string, urlencoded-body, and multipart parsers):
/// a trailing `[]` on a key is stripped (the HTML multi-value convention); the
/// bare key always holds the **last** value (scalar reads stay stable); and from
/// the second occurrence on, every value is *also* stored under `key[0]`,
/// `key[1]`, … so nothing is silently dropped ([`Params::get_all`] reads those).
pub(crate) fn collect_params(
    pairs: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (key, value) in pairs {
        let base = key.strip_suffix("[]").unwrap_or(&key).to_string();
        let count = seen.entry(base.clone()).or_insert(0);
        if *count == 1 {
            // Second occurrence: retroactively index the first value too.
            if let Some(first) = map.get(&base).cloned() {
                map.insert(format!("{base}[0]"), first);
            }
        }
        if *count >= 1 {
            map.insert(format!("{base}[{count}]"), value.clone());
        }
        map.insert(base, value);
        *count += 1;
    }
    map
}

/// The base name of a possibly-indexed key: `tags[3]`/`tags[]` → `tags`.
fn base_name(key: &str) -> &str {
    match (key.rfind('['), key.ends_with(']')) {
        (Some(i), true) => &key[..i],
        _ => key,
    }
}

/// Merge `over` (the form body) onto `base` (the query string): for every base
/// name the body touches, the query's value *and its indexed entries* are
/// replaced wholesale — so a body's scalar cleanly supersedes a repeated query
/// key instead of leaving stale `key[N]` entries behind.
pub(crate) fn merge_params(
    mut base: BTreeMap<String, String>,
    over: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    for key in over.keys() {
        let name = base_name(key);
        let prefix = format!("{name}[");
        let stale: Vec<String> = base
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            base.remove(&k);
        }
        base.remove(name);
    }
    base.extend(over);
    base
}

impl std::ops::Deref for Params {
    type Target = BTreeMap<String, String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Parse a request into the params map (query string ∪ body) **and** whatever
/// files a multipart body carried — the one body-reading routine [`Params`] and
/// [`Conn`] share, so the two can never drift on what a form body means.
///
/// `Params` throws the files away (loudly, in development); `Conn` keeps them,
/// which is what lets an upload live on a controller action.
pub(crate) async fn parse_request_params<S: Send + Sync>(
    req: Request,
    state: &S,
) -> Result<(BTreeMap<String, String>, Vec<UploadedFile>), Response> {
    // Query-string pairs first; body pairs are merged on top below, so on a
    // key collision the submitted form wins over the URL it was posted to.
    if let Some(query) = req.uri().query() {
        check_param_count(query.as_bytes())?;
    }
    let query = req.uri().query().map(parse_query).unwrap_or_default();

    // A multipart body (a form with a file input) is parsed by the same engine
    // as `FormData`, so the text fields come back in the same map shape and the
    // configured `UploadLimits` apply here exactly as they do there.
    let is_multipart = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().starts_with("multipart/form-data"))
        .unwrap_or(false);
    if is_multipart {
        let form = crate::upload::FormData::from_request(req, state).await?;
        return Ok((merge_params(query, form.params), form.files));
    }

    // Preserve axum's status on the rejection — notably `413 Payload Too Large` when
    // the body exceeds `DefaultBodyLimit` — instead of flattening everything to 400.
    let body = String::from_request(req, state)
        .await
        .map_err(|e| crate::error::body_rejection(e.status()))?;
    check_param_count(body.as_bytes())?;
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(&body).map_err(|_| crate::error::malformed_form())?;
    Ok((merge_params(query, collect_params(pairs)), Vec::new()))
}

impl<S: Send + Sync> FromRequest<S> for Params {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (params, files) = parse_request_params(req, state).await?;
        // Files are dropped here — loudly, in development — because only
        // `FormData` (or a controller's `Conn`) hands them to the handler.
        if !files.is_empty() && onrush_core::error::dev_mode() {
            let dropped: Vec<&str> = files.iter().map(|f| f.name()).collect();
            tracing::warn!(
                fields = ?dropped,
                "multipart file fields were ignored by the `Params` extractor — \
                 take `Conn` (in a controller) or extract `FormData` to receive \
                 uploaded files (development-only warning)"
            );
        }
        Ok(Params(params))
    }
}

/// Parse a query string into the same `BTreeMap` shape (for GET filters), with
/// the same repeated-key handling as [`Params`]: the bare key holds the last
/// value, and repeated / `name[]` keys additionally land under `name[0]`,
/// `name[1]`, ….
pub fn parse_query(query: &str) -> BTreeMap<String, String> {
    if check_param_count(query.as_bytes()).is_err() {
        return BTreeMap::new();
    }
    serde_urlencoded::from_str::<Vec<(String, String)>>(query)
        .map(collect_params)
        .unwrap_or_default()
}

/// The request, already unpacked — the single parameter every
/// [`Controller`](crate::Controller) action takes.
///
/// Phoenix hands each action a `conn`; so does rush. Instead of the four-line
/// extractor preamble an action used to open with
/// (`State(state): State<AppState>, session: Session, Path(id): Path<Uuid>,
/// Params(params): Params`), a `Conn` carries all of it — plus the uploaded
/// files, which the fixed old signature could not carry at all — and the render
/// and redirect helpers close over the session so it stops being threaded
/// through every call:
///
/// ```ignore
/// async fn create(conn: Conn) -> Result<Response> {
///     let post: Post = conn.repo().create::<Post>(conn.params()).await?;
///     Ok(conn.redirect_flash(&format!("/posts/{}", post.id), Flash::Success, "Created!"))
/// }
/// ```
///
/// # What's in it
///
/// | Accessor | What it gives you |
/// |---|---|
/// | [`state`](Self::state) / [`repo`](Self::repo) / [`pubsub`](Self::pubsub) | the [`AppState`] and its two most-used handles |
/// | [`session`](Self::session) | the signed session (CSRF token, flash, current user) |
/// | [`params`](Self::params) | query string ∪ form body, exactly what [`Params`] would hold |
/// | [`route_param`](Self::route_param) / [`id`](Self::id) | the **path** segments: `{id}`, `{post_id}`, … |
/// | [`files`](Self::files) / [`file`](Self::file) | uploaded files from a multipart body (empty otherwise) |
/// | [`service`](Self::service) / [`expect_service`](Self::expect_service) | an app value attached with [`AppState::manage`] |
///
/// **`params()` and `route_param()` are different maps on purpose.** `params()` is the
/// submitted data (`?page=2`, the form fields) — the map a
/// [`Changeset`](onrush_orm::Changeset) casts. `route_param()` reads the *route's* path
/// segments, which are matched by the router rather than submitted by the client,
/// so nothing a form posts can shadow the id a URL identifies.
///
/// # Body extractor
///
/// `Conn` reads the body (it has to — the params are in there), so it is a
/// [`FromRequest`], and in a hand-wired route it must be the **last**
/// parameter. It is not a replacement for [`Session`]/[`Params`]/`State`: those
/// stay, and a standalone handler that wants two of them, or a typed
/// [`Query`](axum::extract::Query), composes extractors exactly as before.
pub struct Conn {
    state: AppState,
    session: Session,
    /// The route's path segments (`{id}` → `"7"`), from `RawPathParams`.
    path: BTreeMap<String, String>,
    params: Params,
    files: Vec<UploadedFile>,
    /// Whether the request can carry a form body (not `GET`/`HEAD`): on a `GET` the params
    /// are the URL's query string, which `form_for_record` must not lay over a record.
    pub(crate) submitted: bool,
    /// Where the derived pages send this request when it needs a signed-in user: the app's
    /// managed [`LoginPage`](crate::crud::LoginPage), for a browser navigation (not an htmx
    /// fragment request, and `Accept` does not prefer JSON) to any other path. `None` otherwise.
    pub(crate) login_to: Option<String>,
    /// Set by [`RouterExt::derived_resources`](crate::router::RouterExt::derived_resources)
    /// for the routes it mounts: what the [`crud`](crate::crud) engine needs to know about
    /// where it is mounted.
    pub(crate) mount: Option<crate::crud::Mount>,
    /// The refusal that the page being rendered shows again (see [`Conn::page_failure`]).
    pub(crate) failure: Option<crate::crud::PageFailure>,
    /// The edge [`Policy`](crate::authz::Policy) installed as an `Extension`, if any.
    pub(crate) policy: Option<crate::authz::SharedPolicy>,
    /// Set only on an `onrush-admin` route: the actor every call runs as, and the page chrome.
    pub(crate) seat: Option<crate::admin_seat::AdminSeat>,
    /// The request line and headers, as the outermost layer saw them (see [`Conn::header`]).
    head: std::sync::Arc<crate::error_pages::RequestHead>,
    /// The locale of the request, resolved on first use (see [`Conn::locale`]).
    locale: std::sync::OnceLock<std::sync::Arc<crate::error::ErrorLocale>>,
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No `AppState` (it holds the signing secret) and no `Session` (it holds
        // whatever the app put in it) — the request-shaped parts only.
        f.debug_struct("Conn")
            .field("path", &self.path)
            .field("params", &self.params)
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

/// The path segment a nested route names its parent's id with: the parent type's name in
/// snake case plus `_id` (`Post` → `post_id`, `BlogPost` → `blog_post_id`).
fn parent_segment<P: onrush_orm::Resource>() -> String {
    let mut out = String::new();
    for (i, c) in P::resource_schema().name.chars().enumerate() {
        if c.is_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out.push_str("_id");
    out
}

/// A literal flash or a keyed message translated before it enters the session.
pub trait FlashText {
    fn for_request(self, conn: &Conn) -> String;
}
impl<T: AsRef<str> + ?Sized> FlashText for &T {
    fn for_request(self, _: &Conn) -> String {
        self.as_ref().to_owned()
    }
}
impl FlashText for onrush_core::error::MessageKey {
    fn for_request(self, conn: &Conn) -> String {
        let args: Vec<_> = self
            .args()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        conn.locale()
            .message(self.key(), &args)
            .unwrap_or_else(|| self.default_text().to_owned())
    }
}

impl Conn {
    /// The admin seat (`onrush-admin` routes only): who the request really is and who it acts
    /// as. Not for applications.
    #[doc(hidden)]
    pub fn admin_seat(&self) -> Option<&crate::admin_seat::AdminSeat> {
        self.seat.as_ref()
    }

    /// A request header by name (case does not matter), as text. `None` when the request has
    /// no such header, or when its value is not visible ASCII text. With a repeated header, it is
    /// the first value: use [`headers`](Self::headers) for all of them.
    ///
    /// ```ignore
    /// // `ignore`: needs a request.
    /// let wants_json = conn.header("accept").is_some_and(|a| a.contains("application/json"));
    /// ```
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.headers.get(name)?.to_str().ok()
    }

    /// Every request header. Read-only: the headers are those of the request as it arrived.
    pub fn headers(&self) -> &axum::http::HeaderMap {
        &self.head.headers
    }

    /// The raw `Accept-Language` header, if the request has one.
    /// [`locale`](Self::locale) already negotiates it when an i18n catalogue is installed.
    pub fn accept_language(&self) -> Option<&str> {
        self.header("accept-language")
    }

    /// The request line and headers as the outermost layer saw them (the URI before any `nest`
    /// rewrote it). It is what the locale resolver of the app gets.
    pub fn request_head(&self) -> &crate::error_pages::RequestHead {
        &self.head
    }

    pub(crate) fn locale_cell(
        &self,
    ) -> &std::sync::OnceLock<std::sync::Arc<crate::error::ErrorLocale>> {
        &self.locale
    }

    /// The application state.
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// The database repository — `conn.repo()` is `conn.state().repo()`.
    pub fn repo(&self) -> &onrush_orm::Repo {
        self.state.repo()
    }

    /// The zone of the app — `conn.time_zone()` is `conn.state().time_zone()`.
    pub fn time_zone(&self) -> onrush_core::time::TimeZone {
        self.state.time_zone()
    }

    /// The clock of the app — `conn.clock()` is `conn.state().clock()`. Tests can set it.
    pub fn clock(&self) -> onrush_core::Clock {
        self.state.clock()
    }

    /// Now, as Unix seconds, by the clock of the app — `conn.now()` is `conn.state().now()`.
    pub fn now(&self) -> i64 {
        self.state.now()
    }

    /// The local day that holds now, by the clock of the app — `conn.today()` is
    /// `conn.state().today()`.
    pub fn today(&self) -> onrush_core::time::LocalDay {
        self.state.today()
    }

    /// The pub/sub hub — `conn.pubsub()` is `conn.state().pubsub()`.
    pub fn pubsub(&self) -> &onrush_pubsub::PubSub {
        self.state.pubsub()
    }

    /// The request's signed session.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Zero the secret input values of `spec` in this request's params (see
    /// [`ActionSpec::scrub_secrets`](onrush_orm::ActionSpec::scrub_secrets)).
    pub(crate) fn scrub_secrets(&mut self, spec: &onrush_orm::ActionSpec) -> usize {
        spec.scrub_secrets(&mut self.params.0)
    }

    /// The request's [`Params`]: query string ∪ form body. Derefs to
    /// `&BTreeMap<String, String>`, so `conn.repo().create::<Post>(conn.params())`
    /// works without unwrapping anything.
    pub fn params(&self) -> &Params {
        &self.params
    }

    /// The raw path segment `name`, or `None`. Internal: app code reads a segment with
    /// [`route_param`](Self::route_param), which is typed and fails loudly.
    pub(crate) fn raw_segment(&self, name: &str) -> Option<&str> {
        self.path.get(name).map(String::as_str)
    }

    /// The `{id}` path segment, parsed as an `i64` — what a member action opens
    /// with. A missing or unparseable segment is a `404`, which is the right
    /// answer for `/posts/banana`: there is no such resource.
    pub fn id(&self) -> Result<i64, Error> {
        self.segment_as("id")
    }

    /// The `{id}` path segment parsed as resource `R`'s key type: `Uuid` for the default
    /// key (`conn.id_for::<Post>()?`), `i64` for an i64-keyed one. A uuid segment
    /// may be in any form `Uuid::from_str` accepts; a missing or unparseable segment is
    /// a `404`, like [`id`](Self::id). [`id`](Self::id) stays `i64`.
    pub fn id_for<R: onrush_orm::Resource>(&self) -> Result<R::Id, Error> {
        self.segment_as::<R::Id>("id")
    }

    /// The uuid a row got when the app moved from integer ids (U3), for an old URL such as
    /// `/posts/17`: reads the `{id}` segment as an `i64` and looks it up in
    /// `onrush_id_map` (see [`onrush_orm::migrate_ids::legacy_id`]).
    ///
    /// `None` when the segment is not a canonical positive integer (`7`, not `+7` or `007`),
    /// when the database was never migrated, and when the map has no such row; answer those
    /// with the usual 404. Call it only after the segment failed to parse as the new key type:
    ///
    /// ```ignore
    /// async fn show(conn: Conn) -> Result<Response> {
    ///     let Ok(id) = conn.id_for::<Post>() else {
    ///         return match conn.legacy_id_for::<Post>().await? {
    ///             Some(new) => Ok((
    ///                 StatusCode::MOVED_PERMANENTLY,
    ///                 [(header::LOCATION, path!("/posts/{id}", new).to_string())],
    ///             )
    ///                 .into_response()),
    ///             None => Err(Error::not_found("no such post")),
    ///         };
    ///     };
    ///     // ...
    /// }
    /// ```
    ///
    /// JSON and MCP routes get no such redirect: an integer id there is a `400`.
    pub async fn legacy_id_for<R>(&self) -> Result<Option<R::Id>, Error>
    where
        R: onrush_orm::Resource<Id = onrush_orm::uuid::Uuid>,
    {
        // Only the form the app itself printed: one URL per old id, no sign or leading zeros.
        let canonical = |raw: &str| {
            !raw.starts_with('0') && !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit())
        };
        let Some(old) = self
            .raw_segment("id")
            .filter(|raw| canonical(raw))
            .and_then(|raw| raw.parse::<i64>().ok())
        else {
            return Ok(None);
        };
        onrush_orm::migrate_ids::legacy_id::<R>(self.repo(), old).await
    }

    /// Any path segment parsed with `T`'s `FromStr`, with a 404 for a missing or garbage value.
    /// Internal: it does not guard against a mistyped segment name. App code calls
    /// [`route_param`](Self::route_param).
    pub(crate) fn segment_as<T: std::str::FromStr>(&self, name: &str) -> Result<T, Error> {
        self.raw_segment(name)
            .and_then(|raw| raw.parse().ok())
            .ok_or_else(|| Error::not_found(format!("no such resource: missing `{name}`")))
    }

    /// The **route's** path segment `name`, parsed with `T`'s `FromStr`
    /// (`conn.route_param::<i64>("post_id")?`).
    ///
    /// An unparseable value is a `404` (there is no such resource). A `name`
    /// the matched route does not declare is a `500` naming the route's segments: the router
    /// fills every declared segment, so an absent one is a typo in the handler, not a missing
    /// row. Submitted values are [`input`](Self::input), never read here.
    pub fn route_param<T: std::str::FromStr>(&self, name: &str) -> Result<T, Error> {
        let raw = self.declared_segment(name, &format!("conn.route_param({name:?})"))?;
        raw.parse().map_err(|_| {
            Error::not_found(format!("no such resource: `{name}` is not a valid value"))
        })
    }

    /// The value of path segment `name`, or a `500` naming the route's own segments when the
    /// matched route does not declare it. Shared by `route_param` and `record_at`; `call` is
    /// how the message spells the offending call.
    fn declared_segment(&self, name: &str, call: &str) -> Result<&str, Error> {
        self.raw_segment(name).ok_or_else(|| {
            let declared: Vec<&str> = self.path.keys().map(String::as_str).collect();
            Error::internal(format!(
                "`{call}`: the matched route has no `{{{name}}}` segment (it declares \
                 {declared:?}); name one of the route's own segments",
            ))
        })
    }

    /// The submitted data (query string ∪ form body) — an alias of [`params`](Self::params)
    /// that reads as the opposite of [`route_param`](Self::route_param).
    pub fn input(&self) -> &Params {
        &self.params
    }

    /// Submitted value `name` parsed as `T`, or `default` when it is absent, blank, or does
    /// not parse. `conn.input_or("page", 1)` replaces
    /// `params().get("page").and_then(|p| p.parse().ok()).unwrap_or(1)`.
    ///
    /// **The default's type drives the parsing**: `input_or("page", 1)` parses an `i32`,
    /// `input_or("page", 1u32)` a `u32` (so `-2` falls back), and `input_or("q", String::new())`
    /// takes the text as is. Pick the type through the default, or write `input_or::<u32>("page", 1)`.
    ///
    /// A malformed value (`?page=abc`) **falls back to the default** rather than failing
    /// the request: this is for optional, cosmetic inputs such as paging. For a value that
    /// must be valid, cast it through a changeset (which reports a field error) or parse it
    /// yourself.
    pub fn input_or<T: std::str::FromStr>(&self, name: &str, default: T) -> T {
        self.params
            .get(name)
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(default)
    }

    /// Who is making this request: [`actor_from_session_checked`](crate::authz::actor_from_session_checked)
    /// for this request's session, so a revoked session resolves to [`Actor::Anonymous`](onrush_core::Actor::Anonymous).
    ///
    /// **Not memoized on purpose.** `log_in`/`log_out` cycle the session mid-request, and a
    /// cached actor would outlive them; each call resolves again.
    ///
    /// On an `onrush-admin` route it is the **acting** actor the operator chose (never
    /// `System`), so every helper built on it (`as_actor`, `record`, `scoped_query`) follows.
    pub async fn actor(&self) -> onrush_core::Actor {
        if let Some(seat) = &self.seat {
            return seat.acting();
        }
        crate::authz::actor_from_session_checked(&self.session, &self.state).await
    }

    /// `row` as JSON, as the viewer of this request may read it: no `private` column and no
    /// `#[rush(read_if = ..)]` column that the viewer is refused (an absent key, never `null`).
    /// Put this in a template context instead of the model: a plain `Serialize` of the model
    /// ignores `read_if` and prints the column to everyone (ADR 0061).
    ///
    /// ```ignore
    /// conn.render("till.html", context! { order => conn.view(&order).await })
    /// ```
    pub async fn view<R: onrush_orm::Resource + Serialize>(&self, row: &R) -> serde_json::Value {
        onrush_orm::project_for(row, &self.actor().await)
    }

    /// [`view`](Self::view) for a list of rows: a JSON array.
    pub async fn view_all<R: onrush_orm::Resource + Serialize>(
        &self,
        rows: &[R],
    ) -> serde_json::Value {
        onrush_orm::project_all_for(rows, &self.actor().await)
    }

    /// The repo scoped to [`actor`](Self::actor) — `conn.repo().as_actor(conn.actor().await)`.
    /// Scoping stays an explicit word: `conn.repo()` is never silently scoped.
    pub async fn as_actor(&self) -> onrush_orm::ActorRepo<'_> {
        self.repo().as_actor(self.actor().await)
    }

    /// The record `{id}` names: binds the segment as `R`'s key type (uuid or `i64`), reads it
    /// through [`as_actor`](Self::as_actor) when `R` is actor-aware (a record the actor does not own
    /// is hidden), and otherwise does a trusted read. A miss, a hidden record and a malformed
    /// id are all the same `404`; a route with no `{id}` segment at all is a `500` (see
    /// [`record_at`](Self::record_at)).
    ///
    /// `record` reads **only** the `{id}` segment. On a nested route
    /// (`/posts/{post_id}/comments/{id}`) that is the child's id: `record::<Comment>()` does
    /// not check the comment belongs to `{post_id}`, and `record::<Post>()` would look up the
    /// *comment's* id. Read the parent with [`record_at`](Self::record_at)`("post_id")`, and
    /// check the child's foreign key against it.
    ///
    /// A resource is actor-aware when it declares `#[rush(actor)]` or a `#[policy]`. `record`
    /// scopes by owner for those only.
    ///
    /// A plain resource that **eagerly** loads an actor-aware one (a non-`Deferred`
    /// relation, see [`Resource::eager_actor_exposure`](onrush_orm::Resource::eager_actor_exposure))
    /// is refused with a `500` instead of read: a trusted read would carry every owner's
    /// related rows. Make the relation `toasty::Deferred<…>`, or call
    /// `conn.repo().fetch_or_404` when every owner's rows are meant to be visible.
    pub async fn record<R: onrush_orm::Resource>(&self) -> Result<R, Error> {
        self.record_at::<R>("id").await
    }

    /// [`record`](Self::record) for a page that edits the record: the record `{id}` names when
    /// this actor may update it, checked up front and without writing anything. A missing
    /// record, one the actor cannot read and a malformed id are the `404` `record` gives; a
    /// record the actor can read but the update rule refuses (a declared `#[policy(update)]`, or
    /// the derived owner rule) is a `403`, so the edit page does not render a form whose save
    /// would be refused.
    ///
    /// This is UX, not security: it runs on a plain read, with no lock held, and the answer can
    /// change before the form is submitted. The `update` the form posts to decides again inside
    /// its own transaction and stays the real guard. A resource that is not actor-aware has no
    /// actor rule to check, so this reads it exactly as [`record`](Self::record) does.
    pub async fn record_updatable<R: onrush_orm::Resource>(&self) -> Result<R, Error> {
        if !R::rush_actor_aware() {
            return self.record::<R>().await;
        }
        let model = std::any::type_name::<R>()
            .rsplit("::")
            .next()
            .unwrap_or("the resource");
        self.declared_segment("id", &format!("conn.record_updatable::<{model}>()"))?;
        let id = self.segment_as::<R::Id>("id")?;
        self.as_actor().await.fetch_updatable::<R>(id).await
    }

    /// [`record`](Self::record) for the path segment named `segment` instead of `{id}`, for
    /// nested routes: on `/posts/{post_id}/comments/{id}`, `conn.record_at::<Post>("post_id")`
    /// is the parent and `conn.record::<Comment>()` the child.
    ///
    /// Same rules as `record`: the segment is bound as `R`'s key type, an actor-aware `R` is
    /// read through [`as_actor`](Self::as_actor) (a record the actor does not own is hidden),
    /// a plain `R` that eagerly loads actor-aware rows is refused, and a malformed id, a miss
    /// and a hidden record are all the same `404`. A `segment` the matched route does not
    /// declare is a `500` naming the route's segments: the router fills every declared
    /// segment, so an absent one is a typo in the handler, not a missing row. It does not
    /// relate the two levels to each other: a comment that belongs to a different post still
    /// loads; compare its foreign key with the parent's id.
    ///
    /// The value comes from the matched route only: a query-string or form field with the
    /// same name (`?post_id=…`) is [`input`](Self::input) and never read here.
    pub async fn record_at<R: onrush_orm::Resource>(&self, segment: &str) -> Result<R, Error> {
        let model = std::any::type_name::<R>()
            .rsplit("::")
            .next()
            .unwrap_or("the resource");
        let call = if segment == "id" {
            format!("conn.record::<{model}>()")
        } else {
            format!("conn.record_at::<{model}>({segment:?})")
        };
        self.declared_segment(segment, &call)?;
        if let Some(link) = R::RUSH_PARENT {
            // Actor-aware or not: a child read by its own id alone is a read without its parent.
            return Err(Error::internal(format!(
                "`{call}` refused: `{model}` is parent-scoped (`#[rush(parent)] {field}`) and is \
                 read through its parent: `conn.child_record(..)`, or \
                 `conn.under::<{parent}>().await?` then `.fetch_or_404::<{model}>(id)`",
                field = link.field,
                parent = link.parent,
            )));
        }
        let id = self.segment_as::<R::Id>(segment)?;
        if R::rush_actor_aware() {
            return self.as_actor().await.fetch_or_404::<R>(id).await;
        }
        if let Some(path) = R::eager_actor_exposure() {
            return Err(Error::internal(format!(
                "`{call}` refused: `{model}` is not actor-aware but `{path}` \
                 eagerly loads actor-aware rows, so a trusted read would return every owner's. \
                 Make that relation a `toasty::Deferred<…>`, or read it with \
                 `conn.repo().fetch_or_404` if every owner's rows are meant to be visible",
            )));
        }
        self.repo().fetch_or_404::<R>(id).await
    }

    /// The **parent** of a nested route: on `/posts/{post_id}/comments/…`, `conn.parent::<Post>()`
    /// loads the post, **through the actor's read scope**.
    ///
    /// Open every action of a nested child controller with it. The segment read is named after
    /// the parent's type (`Post` → `{post_id}`, `BlogPost` → `{blog_post_id}`), which is also
    /// what `routes!` derives for `resources "/posts" => PostsController { … }`; a parent whose
    /// path does not singularise that way (`resources "/people" … as person_id`) is read with
    /// [`record_at`](Self::record_at)`("person_id")`, which is this method with the name spelled.
    ///
    /// The read is [`record_at`](Self::record_at)'s: an actor-aware parent (an owner column or
    /// declared policies) is read through [`as_actor`](Self::as_actor), so a parent the actor
    /// cannot see, one that does not exist and a malformed id are all the same `404`, before the
    /// child controller touches a child. A child created, listed or read under a hidden parent
    /// is therefore impossible, not merely forgotten. A route with no such segment is a `500`
    /// naming the route's segments (a handler written for a different route).
    ///
    /// ```ignore
    /// // `ignore`: needs a routed app. `/posts/{post_id}/comments`, `CommentsController::index`:
    /// async fn index(conn: Conn) -> Result<Response> {
    ///     let post: Post = conn.parent().await?;
    ///     let comments = conn.child_query(Comment::POST_ID, &post).await?.all().await?;
    ///     /* … */
    /// }
    /// ```
    pub async fn parent<P: onrush_orm::Resource>(&self) -> Result<P, Error> {
        let segment = parent_segment::<P>();
        let model = std::any::type_name::<P>()
            .rsplit("::")
            .next()
            .unwrap_or("the parent");
        self.declared_segment(&segment, &format!("conn.parent::<{model}>()"))?;
        // A parent that is itself parent-scoped (`#[rush(parent)]`) is readable only under its
        // own parent: the data layer follows the chain under the same actor (hidden anywhere up
        // = `404`).
        let id = self.segment_as::<P::Id>(&segment)?;
        let actor = self.actor().await;
        onrush_orm::load_parent_row::<P>(self.repo(), &actor, id, 0).await
    }

    /// The actor's data handle **narrowed to the parent** of a nested route:
    /// `conn.under::<Post>()` on `/posts/{post_id}/comments/…` reads the post through the
    /// actor's scope (a hidden, missing or malformed one is a `404`) and returns the
    /// [`ActorRepo`](onrush_orm::ActorRepo) from [`under`](onrush_orm::ActorRepo::under): on it
    /// `Comment` (`#[rush(parent)] post_id`) is read, listed, written and run with the parent
    /// key matched in the data layer and stamped on create. The segment is named as in
    /// [`parent`](Self::parent).
    ///
    /// Open every action of a controller for a parent-scoped child with it; the child is
    /// unreachable through `conn.as_actor()` and `conn.record()` (a `500` naming this call).
    ///
    /// ```ignore
    /// // `ignore`: needs a routed app. `/posts/{post_id}/comments/{id}`:
    /// async fn update(conn: Conn) -> Result<Response> {
    ///     let comments = conn.under::<Post>().await?;
    ///     comments.update::<Comment>(conn.id_for::<Comment>()?, conn.input()).await?;
    ///     /* … */
    /// }
    /// ```
    pub async fn under<P: onrush_orm::Resource>(&self) -> Result<onrush_orm::ActorRepo<'_>, Error> {
        let segment = parent_segment::<P>();
        let model = std::any::type_name::<P>()
            .rsplit("::")
            .next()
            .unwrap_or("the parent");
        self.declared_segment(&segment, &format!("conn.under::<{model}>()"))?;
        let id = self.segment_as::<P::Id>(&segment)?;
        self.as_actor().await.under::<P>(id).await
    }

    /// The children of `parent` the actor can read, as a query: `Comment`'s own read scope
    /// (the owner rule or declared `#[policy(read)]` of an actor-aware child, else a trusted
    /// read) with `fk = parent.id` ANDed in. `fk` is the child's foreign-key handle
    /// (`Comment::POST_ID`). Both levels apply: `parent` came from [`parent`](Self::parent),
    /// which already applied the parent's scope, and the query applies the child's.
    ///
    /// The scope is the same un-droppable one `ActorRepo::query` carries; filter, order and
    /// paginate on top of it:
    /// `conn.child_query(Comment::POST_ID, &post).await?.order_by(Comment::ID, SortDir::Desc).paginate(1, 25).await?`.
    ///
    /// A `parent` that is not the row `fk` references is a type error where the key types
    /// differ and the caller's mistake where they do not; pass the one `conn.parent()` loaded.
    pub async fn child_query<R, T, W, P>(
        &self,
        fk: onrush_orm::FieldRef<R, T, W>,
        parent: &P,
    ) -> Result<onrush_orm::Query<'_, R>, Error>
    where
        R: onrush_orm::Resource,
        P: onrush_orm::Resource,
        P::Id: onrush_orm::IntoFieldValue<T>,
    {
        let id = parent.rush_key().ok_or_else(|| {
            Error::internal(
                "`conn.child_query`: the parent has no readable key (a hand-written `Resource` \
                 impl); derive `Resource` on it",
            )
        })?;
        if R::RUSH_PARENT.is_some() {
            // A parent-scoped child: the data layer's own narrowing (`fk` is its `#[rush(parent)]`
            // column by construction).
            return self.as_actor().await.under::<P>(id).await?.query::<R>();
        }
        let query = self.scoped_query::<R>("conn.child_query").await?;
        Ok(query.filter(fk.eq(id)))
    }

    /// `R`'s query under the actor's read scope: an actor-aware `R` through
    /// [`as_actor`](Self::as_actor) (the owner rule or declared `#[policy(read)]`, un-droppable),
    /// otherwise a trusted `repo().query()` — refused with a `500` naming `caller` when `R`
    /// eagerly loads an actor-aware relation, which a trusted read would return unscoped. The one
    /// place [`child_query`](Self::child_query) and the derived `index` page get their scope.
    pub(crate) async fn scoped_query<R: onrush_orm::Resource>(
        &self,
        caller: &str,
    ) -> Result<onrush_orm::Query<'_, R>, Error> {
        if R::rush_actor_aware() {
            return self.as_actor().await.query::<R>();
        }
        let model = std::any::type_name::<R>()
            .rsplit("::")
            .next()
            .unwrap_or("the resource");
        if let Some(path) = R::eager_actor_exposure() {
            return Err(Error::internal(format!(
                "`{caller}` refused: `{model}` is not actor-aware but `{path}` \
                 eagerly loads actor-aware rows, so a trusted read would return every \
                 owner's. Make that relation a `toasty::Deferred<…>`",
            )));
        }
        Ok(self.repo().query::<R>())
    }

    /// The child `{id}` names **under** `parent`: `conn.child_record(Comment::POST_ID, &post)`
    /// on `/posts/{post_id}/comments/{id}`. It is [`record`](Self::record) plus the check
    /// `record` cannot make: the comment's foreign key must equal the parent's id, so
    /// `/posts/A/comments/<a comment of B>` is a `404`, never a read, edit or delete across
    /// parents. A malformed id, a miss, a child the child's own read scope hides and a child of
    /// another parent are all the same `404`.
    ///
    /// Read through [`child_query`](Self::child_query), so the child's policy applies exactly as
    /// it does to a flat route. Do the write through the child's own repo as usual
    /// (`conn.as_actor().await.update::<Comment>(id, …)`), after this check.
    pub async fn child_record<R, T, W, P>(
        &self,
        fk: onrush_orm::FieldRef<R, T, W>,
        parent: &P,
    ) -> Result<R, Error>
    where
        R: onrush_orm::Resource,
        P: onrush_orm::Resource,
        P::Id: onrush_orm::IntoFieldValue<T>,
    {
        let id = self.segment_as::<R::Id>("id")?;
        if R::RUSH_PARENT.is_some() {
            let pid = parent.rush_key().ok_or_else(|| {
                Error::internal("`conn.child_record`: the parent has no readable key")
            })?;
            return self
                .as_actor()
                .await
                .under::<P>(pid)
                .await?
                .fetch_or_404::<R>(id)
                .await;
        }
        let key = onrush_orm::FieldRef::<R, R::Id>::new("id");
        self.child_query(fk, parent)
            .await?
            .filter(key.eq(id))
            .first()
            .await?
            .ok_or_else(|| Error::not_found("no such resource"))
    }

    /// Queue a flash message for the next rendered page and return `&self`, so it chains
    /// into the response: `conn.flash(Flash::Success, "Saved").redirect("/posts")`. The
    /// flash lives in the session, which the pipeline saves with the response.
    ///
    /// **Set the flash last.** It is written to the session the moment it is called, not when
    /// the response is built, so a flash set before a fallible `?` is still shown on the next
    /// page when the request then fails:
    ///
    /// ```ignore
    /// // `ignore`: handler fragments (no `Conn`, repo or `id` to build here), shown for their order.
    /// // Wrong: "Saved" shows even when the update below fails.
    /// conn.flash(Flash::Success, "Saved");
    /// repo.update::<Post>(id, conn.params()).await?;
    ///
    /// // Right: nothing fallible runs after the flash.
    /// repo.update::<Post>(id, conn.params()).await?;
    /// // Use a literal, or pass t!("report-saved", "Saved") to translate it for this request.
    /// conn.flash(Flash::Success, "Saved").redirect("/posts")
    /// ```
    pub fn flash(
        &self,
        kind: impl Into<crate::session::FlashKind>,
        message: impl FlashText,
    ) -> &Self {
        self.session.flash(kind, message.for_request(self));
        self
    }

    /// A [`Form`](onrush_view::form::Form) posting to `action` with this request's CSRF token
    /// already in it.
    pub fn form(&self, action: &str) -> onrush_view::form::Form {
        onrush_view::form::Form::new(action)
            .csrf(self.session.csrf_token())
            .own_origin(self.state.host())
    }

    /// Every file uploaded with a multipart body, in submission order. Empty for
    /// an ordinary url-encoded form — a controller action that never expects an
    /// upload can ignore this and pay nothing.
    pub fn files(&self) -> &[UploadedFile] {
        &self.files
    }

    /// The first file submitted under form field `name`, if the user picked one.
    pub fn file(&self, name: &str) -> Option<&UploadedFile> {
        self.files.iter().find(|f| f.name() == name)
    }

    /// An app-owned value attached at boot with [`AppState::manage`], or `None`
    /// if no value of that type was managed — the typed replacement for
    /// `state.get::<T>().expect(…)` sprinkled through handlers.
    ///
    /// Returns an `Option` rather than panicking because "was this managed?" is a
    /// question an action can legitimately answer (an optional integration, a
    /// feature that degrades). When it *is* a wiring invariant — the usual case —
    /// use [`expect_service`](Self::expect_service), whose panic message says what
    /// to do about it.
    pub fn service<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.state.get::<T>()
    }

    /// [`service`](Self::service), panicking when the value was never managed.
    ///
    /// # Panics
    ///
    /// With a message naming the missing type and the fix (`.manage(…)` it at
    /// boot). This is for values whose absence is a bug in `main`, not a runtime
    /// condition — the same contract as `state.get::<T>().expect("managed in
    /// main")`, minus the hand-written message at every call site.
    pub fn expect_service<T: Send + Sync + 'static>(&self) -> &T {
        self.service::<T>().unwrap_or_else(|| {
            panic!(
                "no `{}` on the AppState — did you `.manage()` it at boot \
                 (right after Onrush::new / AppState::new)?",
                std::any::type_name::<T>()
            )
        })
    }

    /// Render a page template inside the layout — [`page_template`](crate::response::page_template)
    /// with this request's session already supplied.
    pub fn render<S: Serialize>(&self, name: &str, ctx: S) -> Response {
        crate::response::page_template(&self.session, name, ctx)
    }

    /// Render with an explicit status (validation forms normally use 422).
    /// Template failures retain their server-error status. htmx clients should
    /// enable swapping validation responses (bundled htmx 4 swaps 422 by default).
    pub fn render_status<S: Serialize>(
        &self,
        status: axum::http::StatusCode,
        name: &str,
        ctx: S,
    ) -> Response {
        crate::response::page_template_status(&self.session, status, name, ctx)
    }

    /// Render a validation failure: [`render`](Self::render) with status `422`.
    pub fn render_invalid<S: Serialize>(&self, name: &str, ctx: S) -> Response {
        self.render_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY, name, ctx)
    }

    /// Render a chrome-less htmx partial — [`fragment`](crate::response::fragment)
    /// with this request's session already supplied.
    pub fn fragment<S: Serialize>(&self, name: &str, ctx: S) -> Response {
        crate::response::fragment(&self.session, name, ctx)
    }

    /// Render a validation message for an existing region without replacing the form.
    /// On success, send 422 and tell htmx to replace the contents of `target`.
    /// A template error keeps its original status and error handling.
    ///
    /// Use a selector you control. Check [`Session::wants_fragment`] first
    /// and return [`Self::render_invalid`] for a full-page submission.
    pub fn invalid_fragment<S: Serialize>(&self, target: &str, name: &str, ctx: S) -> Response {
        use crate::HxResponseExt;
        let mut response = self.fragment(name, ctx);
        if !response.status().is_success() {
            return response;
        }
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        response
            .hx()
            .retarget(target)
            .reswap("innerHTML")
            .into_response()
    }

    /// Redirect to `location`, correctly for htmx and plain browsers alike —
    /// [`redirect_for`](crate::response::redirect_for) with this request's session.
    pub fn redirect(&self, location: &str) -> Response {
        crate::response::redirect_for(&self.session, location)
    }

    /// Redirect with a flash message — [`redirect_with_flash`](crate::response::redirect_with_flash)
    /// with this request's session.
    pub fn redirect_flash(
        &self,
        location: &str,
        kind: impl Into<crate::session::FlashKind>,
        message: &str,
    ) -> Response {
        crate::response::redirect_with_flash(&self.session, location, kind, message)
    }

    /// Take the pieces apart — the escape hatch for code that wants owned
    /// params (or the files) rather than borrows.
    pub fn into_parts(self) -> (AppState, Session, Params, Vec<UploadedFile>) {
        (self.state, self.session, self.params, self.files)
    }
}

impl<S> FromRequest<S> for Conn
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        // Split once: the state/session/path come off the parts, then the body is
        // reassembled and read by the very routine `Params` uses.
        let (mut parts, body) = req.into_parts();
        let submitted = !matches!(
            parts.method,
            axum::http::Method::GET | axum::http::Method::HEAD
        );

        let State(app_state) = State::<AppState>::from_request_parts(&mut parts, state)
            .await
            .map_err(|e| e.into_response())?;
        // The login page is per app (a managed value), never process-wide. The login page
        // itself is never redirected to itself, so a misconfigured app cannot loop.
        let login_to = app_state
            .get::<crate::crud::LoginPage>()
            .filter(|page| page.path() != parts.uri.path())
            .filter(|_| {
                let accept = parts
                    .headers
                    .get(axum::http::header::ACCEPT)
                    .and_then(|v| v.to_str().ok());
                !crate::error::prefers_json(accept, false)
                    && (!crate::htmx::sent_by_htmx(&parts.headers)
                        || crate::htmx::wants_whole_document(&parts.headers))
            })
            .map(|page| page.path().to_string());
        let session = Session::from_request_parts(&mut parts, state).await?;
        // The outer layer captured the head before any `nest` rewrote the URI. A `Conn` built
        // outside that layer takes its own copy.
        let head = parts
            .extensions
            .get::<std::sync::Arc<crate::error_pages::RequestHead>>()
            .cloned()
            .unwrap_or_else(|| {
                std::sync::Arc::new(crate::error_pages::RequestHead::new(
                    parts.method.clone(),
                    parts.uri.clone(),
                    parts.headers.clone(),
                ))
            });
        let policy = parts
            .extensions
            .get::<crate::authz::SharedPolicy>()
            .cloned();
        let seat = match parts
            .extensions
            .get::<crate::admin_seat::AdminMarker>()
            .cloned()
        {
            Some(marker) => Some(marker.0.admit(&mut parts, &app_state, &session).await?),
            None => None,
        };
        let path = match RawPathParams::from_request_parts(&mut parts, state).await {
            Ok(raw) => raw
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            // No router match recorded any params (a `Conn` built by hand in a
            // test, or a service mounted outside axum's router): that's an empty
            // path set, not a 500 — same forgiving read as `Session` above.
            Err(RawPathParamsRejection::MissingPathParams(_)) => BTreeMap::new(),
            Err(rejection) => return Err(rejection.into_response()),
        };

        let req = Request::from_parts(parts, body);
        let (params, files) = parse_request_params(req, state).await?;

        Ok(Conn {
            state: app_state,
            session,
            path,
            params: Params(params),
            files,
            submitted,
            login_to,
            mount: None,
            failure: None,
            policy,
            seat,
            head,
            locale: std::sync::OnceLock::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_refuses_repeats_and_index_spoofing() {
        let p = Params(parse_query("amount=1&amount=2&open=0&other[4]=3"));
        assert!(p.single("amount").is_err());
        assert!(p.single("other").is_err());
        assert_eq!(p.single("open").unwrap(), Some("0"));
        assert_eq!(p.single("absent").unwrap(), None);
        assert_eq!(p.get_all("amount"), ["1", "2"]);
    }

    #[test]
    fn indexed_rows_keep_sparse_numeric_order_and_repeated_values() {
        let input = Params(parse_query(
            "costs[10][label]=Tea&costs%5B2%5D%5Bamount%5D=2%2C50&costs[2][paid]=false&costs[2][paid]=true&costs_extra[2][amount]=9",
        ));
        let rows = input.rows("costs").unwrap();
        assert_eq!(rows.keys().copied().collect::<Vec<_>>(), [2, 10]);
        assert_eq!(rows[&2].get("amount"), Some("2,50"));
        assert_eq!(rows[&2].get("paid"), Some("true"));
        assert_eq!(rows[&2].get_all("paid"), ["false", "true"]);
        assert_eq!(rows[&10].get("amount"), None);
        assert!(input.rows("other").unwrap().is_empty());
    }

    #[test]
    fn malformed_row_keys_fail_the_whole_group() {
        for key in [
            "costs",
            "costs[]",
            "costs[01][v]",
            "costs[-1][v]",
            "costs[1]",
            "costs[1][]",
            "costs[1][x]oops",
            "costs[1][x][bad]",
            "costs[1][x][0]",
            "costs[0][x][0]=a&costs[0][x][2]",
            "costs[0][x][0]=a&costs[0][x][1]",
            "costs[9999999999999999999999999][x]",
        ] {
            let input = Params(parse_query(&format!("costs[0][x]=ok&{key}=bad")));
            assert_eq!(input.rows("costs").unwrap_err().status_code(), 400, "{key}");
        }
    }

    #[test]
    fn form_cardinality_is_bounded_before_decoding() {
        assert!(check_param_count("a=&".repeat(MAX_PARAMS).as_bytes()).is_ok());
        assert!(check_param_count("a=&".repeat(MAX_PARAMS + 1).as_bytes()).is_err());
        assert!(parse_query(&"a=&".repeat(MAX_PARAMS + 1)).is_empty());
    }

    #[test]
    fn parse_query_collects_pairs() {
        let map = parse_query("a=1&b=two&a=override");
        assert_eq!(map.get("a"), Some(&"override".to_string()));
        assert_eq!(map.get("b"), Some(&"two".to_string()));
    }

    #[test]
    fn parse_query_empty() {
        assert!(parse_query("").is_empty());
    }

    #[test]
    fn repeated_keys_are_preserved_and_readable_in_order() {
        // Plain repeated keys and the `name[]` convention both accumulate.
        let map = parse_query("tags=a&tags=b&tags=c&color[]=red&color[]=blue&single=x");
        let params = Params(map);
        // Scalar reads keep their old meaning: last value wins.
        assert_eq!(params.get("tags"), Some("c"));
        assert_eq!(params.get("color"), Some("blue"));
        // …but nothing was dropped.
        assert_eq!(params.get_all("tags"), vec!["a", "b", "c"]);
        assert_eq!(params.get_all("color"), vec!["red", "blue"]);
        // A once-sent key is a one-element list; an absent one is empty.
        assert_eq!(params.get_all("single"), vec!["x"]);
        assert!(params.get_all("missing").is_empty());
    }

    #[test]
    fn merge_replaces_a_repeated_query_key_wholesale() {
        // A body scalar must supersede a repeated query key with no stale
        // indexed leftovers.
        let query = parse_query("tag=a&tag=b&keep=q");
        let body = collect_params(vec![("tag".to_string(), "c".to_string())]);
        let merged = Params(merge_params(query, body));
        assert_eq!(merged.get("tag"), Some("c"));
        assert_eq!(merged.get_all("tag"), vec!["c"]);
        assert_eq!(merged.get("keep"), Some("q"));
    }

    #[test]
    fn params_deref_and_get_avoid_tuple_noise() {
        let params = Params(
            [("title".to_string(), "hello".to_string())]
                .into_iter()
                .collect(),
        );
        // Inherent `get` returns Option<&str>…
        assert_eq!(params.get("title"), Some("hello"));
        assert_eq!(params.get("missing"), None);
        // …and Deref exposes the whole map API without `.0`.
        assert_eq!(params.len(), 1);
        assert!(params.contains_key("title"));
        let map: &BTreeMap<String, String> = &params;
        assert_eq!(map.get("title").map(String::as_str), Some("hello"));
    }
}

/// End-to-end tests for [`Conn`], driven through the real router so what they
/// prove is what a controller actually gets: the params, the path id, a managed
/// service, and — the thing the old fixed signature could not express at all — an
/// uploaded file on a controller action.
#[cfg(test)]
mod conn_tests {
    use super::*;
    use crate::controller::Controller;
    use crate::router::RouterExt;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use onrush_core::Config;
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;
    use tower::ServiceExt;

    /// An app-owned value, attached at boot with `.manage(…)`.
    struct Greeting(&'static str);

    struct DemoController;

    impl Controller for DemoController {
        fn base_path() -> &'static str {
            "/demo"
        }

        /// Query params off the conn, plus a managed service by type.
        async fn index(conn: Conn) -> Result<Response, Error> {
            let q = conn.params().get("q").unwrap_or("-");
            let greeting = conn.expect_service::<Greeting>().0;
            // An unmanaged type is `None`, not a panic.
            assert!(conn.service::<u8>().is_none());
            // A collection route has no path params at all.
            assert!(conn.raw_segment("id").is_none());
            Ok(format!(
                "index q={q} greeting={greeting} files={}",
                conn.files().len()
            )
            .into_response())
        }

        /// The `{id}` path segment, parsed.
        async fn show(conn: Conn) -> Result<Response, Error> {
            Ok(format!(
                "show id={} raw={}",
                conn.id()?,
                conn.raw_segment("id").unwrap()
            )
            .into_response())
        }

        /// A multipart upload **on a controller action** — impossible before
        /// `Conn`, because the trait's fixed signature couldn't carry `FormData`.
        async fn create(conn: Conn) -> Result<Response, Error> {
            let title = conn.params().get("title").unwrap_or("-").to_string();
            let Some(file) = conn.file("cover") else {
                return Ok(format!("create title={title} no-file").into_response());
            };
            let bytes = file.read().await?;
            Ok(format!(
                "create title={title} name={} size={} body={}",
                file.filename(),
                file.size(),
                String::from_utf8_lossy(&bytes)
            )
            .into_response())
        }
    }

    /// A standalone (non-controller) route, to prove the plain extractors still
    /// work — and that `Params` still drops files from the same body `Conn` keeps.
    async fn plain(params: Params) -> Response {
        format!("plain title={}", params.get("title").unwrap_or("-")).into_response()
    }

    async fn app() -> axum::Router {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state =
            AppState::new(&Config::for_test(), repo, PubSub::new()).manage(Greeting("hello"));
        axum::Router::new()
            .resources::<DemoController>()
            .route("/plain", axum::routing::post(plain))
            .with_state(state)
    }

    async fn body_of(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The multipart body both upload tests post: one text field, one file.
    fn multipart_body() -> (&'static str, Vec<u8>) {
        let boundary = "RUSHBOUNDARY";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"title\"\r\n\r\n\
             hi\r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"cover\"; filename=\"cover.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             hello\r\n\
             --{boundary}--\r\n"
        );
        (
            "multipart/form-data; boundary=RUSHBOUNDARY",
            body.into_bytes(),
        )
    }

    #[tokio::test]
    async fn conn_reads_params_and_a_managed_service() {
        let resp = app()
            .await
            .oneshot(
                Request::builder()
                    .uri("/demo?q=rust")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_of(resp).await, "index q=rust greeting=hello files=0");
    }

    #[tokio::test]
    async fn conn_id_parses_the_path_segment_and_404s_on_garbage() {
        let app = app().await;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/demo/7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_of(resp).await, "show id=7 raw=7");

        // `/demo/banana` names no resource — a 404, not a 500 and not a panic.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/demo/banana")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_controller_action_receives_uploaded_files() {
        let (content_type, body) = multipart_body();
        let resp = app()
            .await
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/demo")
                    .header(axum::http::header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // The text field lands in `params` exactly as it would for a url-encoded
        // form, and the file is right there next to it.
        assert_eq!(
            body_of(resp).await,
            "create title=hi name=cover.txt size=5 body=hello"
        );
    }

    #[tokio::test]
    async fn params_still_drops_the_files_conn_keeps() {
        // Same body, a standalone `Params` route: the text field survives, the file
        // is dropped. Proof the shared parser didn't change `Params`'s contract.
        let (content_type, body) = multipart_body();
        let resp = app()
            .await
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/plain")
                    .header(axum::http::header::CONTENT_TYPE, content_type)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_of(resp).await, "plain title=hi");
    }

    #[tokio::test]
    async fn expect_service_panics_with_the_manage_hint() {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let app = axum::Router::new()
            .resources::<DemoController>()
            .with_state(state);
        // `Greeting` was never managed: the panic names the type and the fix.
        let err = std::panic::AssertUnwindSafe(
            app.oneshot(Request::builder().uri("/demo").body(Body::empty()).unwrap()),
        );
        let joined = tokio::spawn(err.0)
            .await
            .expect_err("the action must panic");
        let msg = joined
            .into_panic()
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(msg.contains("did you `.manage()` it"), "{msg}");
    }
}
