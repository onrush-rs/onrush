//! The browser pipeline: session loading, cross-origin request protection, and
//! CSRF protection.
//!
//! This is rush's analogue of Phoenix's `:browser` pipeline. Apply it to your HTML
//! routes and three things happen automatically, in the right order, for free:
//!
//! 1. **Session** — the signed cookie is verified and a [`Session`] handle is made
//!    available to handlers (and written back, re-signed, only if it changed).
//! 2. **Origin verification** — for every method [`crate::origin::verify_origin`]
//!    itself treats as state-changing (anything but `GET`/`HEAD`/`OPTIONS` — a
//!    *wider* net than CSRF's own `POST`/`PUT`/`PATCH`/`DELETE` allowlist below,
//!    deliberately: an exotic verb reached via `axum::routing::any` still needs
//!    origin protection even though CSRF, by convention, only ever guards the
//!    four verbs HTML forms and typical JSON clients use), [`crate::origin::verify_origin`]
//!    rejects a request the browser itself says is cross-origin, *before* the CSRF
//!    check even reads the body. This is defense in depth **alongside** CSRF
//!    tokens, not a replacement — it closes a gap CSRF tokens alone don't (a
//!    request forged from a sibling subdomain, which `SameSite=Lax` still lets
//!    through) — see [`crate::origin`].
//! 3. **CSRF** — state-changing requests (`POST`/`PUT`/`PATCH`/`DELETE`) must carry
//!    a valid token, in the `_csrf_token` form field or the `X-CSRF-Token` header.
//!    Unprotected ones get a clean `403` instead of mutating data. Both form
//!    encodings are covered: url-encoded bodies are buffered once (they're small
//!    text, capped at `MAX_FORM_BYTES`), while `multipart/form-data` (uploads)
//!    is **scanned incrementally** — the body streams through the same multipart
//!    engine the extractor uses only until the hidden `_csrf_token` field has
//!    been read (framework forms emit it first), the consumed prefix is retained
//!    (in memory up to a small threshold, then a self-deleting spool temp file),
//!    and the handler receives the byte-identical body: retained prefix chained
//!    with the untouched remainder. A multipart `POST` is never silently exempt,
//!    and memory stays flat no matter how large the upload is. (A multipart
//!    request may also send the token in the `X-CSRF-Token` header — e.g. htmx —
//!    which skips the body inspection entirely.)
//!
//! Method override — letting an HTML form (which can only `GET`/`POST`) reach
//! `PUT`/`PATCH`/`DELETE` via a `_method` field — is handled at the route level by
//! [`RouterExt::resources`](crate::router::RouterExt::resources), not here, because
//! `Router::layer` middleware runs *after* routing and so can't change which route
//! is matched.
//!
//! JSON APIs use [`api_pipeline`] instead: it loads the session and skips form parsing,
//! and enforces both CSRF and origin verification **only when the request carries a
//! session cookie** (so cookie auth is protected but token clients aren't burdened —
//! see [`crate::origin`] for why an unconditional check would wrongly reject a
//! legitimate cross-origin Bearer-token call).
//!
//! Both pipelines also:
//!
//! - insert a [`Pipelined`] request-extension marker, which lets the [`Session`]
//!   extractor warn (in development) when a route was accidentally left outside the
//!   pipeline — the failure mode is otherwise completely silent;
//! - insert a [`PipelineCovered`] **response**-extension marker, which the
//!   app-wide [`pipeline_coverage_guard`] (installed by
//!   [`Onrush::harden`](crate::Onrush::harden), so `serve()` always runs it)
//!   checks on every state-changing response — a `POST`/`PUT`/`PATCH`/`DELETE`
//!   route wired outside any pipeline is warned about in development, error-logged
//!   in production. This is a response-time diagnostic. `RUSH_STRICT_PIPELINE=1`
//!   instead requires a certified `PolicyRouter` before application startup;
//! - re-render `?`-bubbled [`Error`](onrush_core::Error)s on the way out, as the
//!   styled HTML error page or a JSON envelope chosen from the request's `Accept`
//!   header (browser pipeline defaults to HTML, API pipeline to JSON).

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use onrush_core::error::{ErrorKind, PendingErrorPage};

use crate::memoize::MemoCache;
use crate::session::Session;
use crate::state::AppState;

/// Maximum **url-encoded** body size rush will buffer for CSRF inspection (2 MiB) —
/// far beyond any legitimate text-only form. Multipart bodies (uploads) are bounded
/// by the request's `DefaultBodyLimit` instead (the app-wide `MAX_BODY_BYTES` cap
/// applied by [`Onrush::harden`](crate::Onrush::harden)), so a large-but-legal
/// upload isn't rejected here only to be allowed by the extractor's own limits.
const MAX_FORM_BYTES: usize = 2 * 1024 * 1024;

/// Bytes of a scanned multipart body retained **in memory** for replay before
/// the retained prefix spills to a RAII spool temp file (the same spool
/// machinery the upload extractor uses — see [`crate::spool`]). 256 KiB, a
/// quarter of [`UploadLimits::DEFAULT_SPOOL_THRESHOLD_BYTES`](crate::UploadLimits::DEFAULT_SPOOL_THRESHOLD_BYTES):
/// framework forms emit the hidden `_csrf_token` field first, so the scan
/// normally ends within the first frames and never approaches this; only a
/// token-late (or token-less) form crosses it, and then disk — not RAM —
/// absorbs the body. Peak memory during a scan is bounded by this constant
/// plus the scan channel's few in-flight frames, **regardless of body size**,
/// so raising `MAX_BODY_BYTES` for large uploads does not raise the
/// middleware's memory use.
const CSRF_SCAN_SPILL_BYTES: usize = 256 * 1024;

/// Frames buffered between the body pump and the CSRF scanner task. Small on
/// purpose: backpressure — not buffering — is what bounds memory; the scanner
/// either consumes promptly or has already finished, so capacity only smooths
/// the handoff.
const CSRF_SCAN_CHANNEL_FRAMES: usize = 4;

/// Hard cap on the `_csrf_token` field's size (4 KiB — real tokens are ~43
/// bytes, so this is generous headroom for any legitimate encoding). The
/// scanner reads the field chunk-by-chunk under this cap instead of calling
/// `field.text()`, which would buffer the whole field bounded only by
/// `DefaultBodyLimit` — on a raised-cap deployment that would hand a hostile
/// client a whole-body-sized RAM buffer, the exact hole the streaming scan
/// exists to close. Crossing the cap fails **closed**: accumulation stops
/// immediately (and the pump stops with the scanner) and the request is
/// rejected as malformed multipart (`400`) — an oversized "token" is never
/// verified and the handler never runs.
const CSRF_TOKEN_MAX_BYTES: usize = 4 * 1024;

/// The full browser pipeline. Wire it on with
/// `axum::middleware::from_fn_with_state(state.clone(), browser_pipeline)`.
pub async fn browser_pipeline(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    onrush_core::error::with_environment(
        state.is_dev(),
        state.is_test(),
        pipeline(state, req, next, CsrfPolicy::Always),
    )
    .await
}

/// A lighter pipeline for JSON endpoints: loads/persists the session and performs no form
/// buffering. CSRF is enforced **only when the request carries a session cookie** — i.e.
/// for ambient cookie authentication, the case CSRF actually protects. Pure token/Bearer
/// clients (no session cookie) are unaffected, so the API stays convenient while a
/// cookie-authed JSON endpoint is no longer CSRF-exposed. A cookie-authed unsafe request
/// must send the token in the `X-CSRF-Token` header.
pub async fn api_pipeline(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    onrush_core::error::with_environment(
        state.is_dev(),
        state.is_test(),
        pipeline(state, req, next, CsrfPolicy::WhenSessionCookie),
    )
    .await
}

/// When the CSRF check applies to a state-changing request.
#[derive(Clone, Copy)]
enum CsrfPolicy {
    /// Always (the browser pipeline).
    Always,
    /// Only when the request carries a session cookie (the API pipeline) — so cookie
    /// authentication is protected but token clients aren't burdened.
    WhenSessionCookie,
}

impl CsrfPolicy {
    /// The error format this pipeline defaults to when the request's `Accept`
    /// header doesn't say (browser pipeline → HTML, API pipeline → JSON).
    fn defaults_to_json(self) -> bool {
        matches!(self, CsrfPolicy::WhenSessionCookie)
    }
}

/// Request-extension marker inserted by [`browser_pipeline`] / [`api_pipeline`]
/// (alongside the [`Session`]) proving a pipeline processed this request.
///
/// The [`Session`] extractor checks for it: extracting a session on a route
/// *outside* any pipeline is almost always the "forgot the
/// `.layer(from_fn_with_state(state, browser_pipeline))`" mistake — sessions
/// silently don't persist and CSRF is off — so in development that triggers a
/// once-per-path `tracing::warn!` naming the route and the fix. If you write your
/// own session-managing middleware, insert this marker to certify the route is
/// covered.
#[derive(Clone, Copy, Debug)]
pub struct Pipelined;

/// Request-extension marker inserted by [`browser_pipeline`] only: the request had
/// its CSRF and origin checks whether or not a session cookie came with it.
/// [`api_pipeline`] checks them only for a cookie-bearing request, so it does not insert
/// this marker. `onrush-admin` refuses a write without it. Not for applications.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct BrowserPipelined;

/// Response-extension marker inserted by [`browser_pipeline`] / [`api_pipeline`]
/// on every response they produce (including their own CSRF rejections),
/// certifying that a pipeline processed the request.
///
/// [`pipeline_coverage_guard`] — installed app-wide by
/// [`Onrush::harden`](crate::Onrush::harden) — looks for it on unsafe-method
/// (`POST`/`PUT`/`PATCH`/`DELETE`) responses: a state-changing response without
/// the marker means the route was wired outside any pipeline, i.e. the session is
/// never persisted and **CSRF is not enforced**. A route that is pipeline-free on
/// purpose (a webhook with its own authentication, custom session-managing
/// middleware) certifies itself by inserting this marker into its responses — the
/// [`mark_pipeline_covered`] layer does exactly that.
#[derive(Clone, Copy, Debug)]
pub struct PipelineCovered;

/// Certify a deliberately pipeline-free route to [`pipeline_coverage_guard`]:
/// wrap the route (or sub-router) with `.layer(from_fn(mark_pipeline_covered))`
/// (both names are in the prelude) and its responses carry [`PipelineCovered`],
/// so a webhook that does its own authentication isn't flagged (or, under strict
/// coverage, rejected) as a forgotten `browser_pipeline`/`api_pipeline`.
pub async fn mark_pipeline_covered(req: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    response.extensions_mut().insert(PipelineCovered);
    response
}

/// Process-wide strict pipeline-coverage flag (see [`pipeline_coverage_guard`]).
/// Stashed globally, like the dev-mode flag, because the guard can't see app state.
static STRICT_PIPELINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Legacy harden-only response diagnostic: replace uncovered responses with 500.
/// This cannot prevent side effects. It does not affect finalized applications;
/// use Config::strict_pipeline with PolicyRouter for construction-time enforcement.
pub fn set_strict_pipeline(strict: bool) {
    STRICT_PIPELINE.store(strict, std::sync::atomic::Ordering::Relaxed);
}

/// Whether strict pipeline coverage is on (see [`set_strict_pipeline`]).
pub fn strict_pipeline() -> bool {
    STRICT_PIPELINE.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone)]
pub(crate) struct FinalizedApp;

/// Response-time coverage diagnostic, installed by `Onrush::harden`. This cannot
/// prove a handler did not run or undo side effects. Finalized strict apps enforce
/// policy through `PolicyRouter` before boot. The legacy setter affects only
/// custom harden-only servers; 404/405 remain legacy diagnostic exemptions.
pub async fn pipeline_coverage_guard(req: axum::extract::Request, next: Next) -> Response {
    let legacy_strict = strict_pipeline() && req.extensions().get::<FinalizedApp>().is_none();
    let is_unsafe = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if !is_unsafe {
        return next.run(req).await;
    }
    let method = req.method().clone();
    // The matched route template (`/posts/{id}`) — a finite set, so the
    // once-per-route log dedup can't be grown unboundedly by probing paths.
    // Absent only when the fallback answered. Cloning is an Arc bump; the
    // `String` is built only on the cold (uncovered) paths below, so covered
    // traffic pays no per-request allocation.
    let matched = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .cloned();

    let response = next.run(req).await;

    if response.extensions().get::<PipelineCovered>().is_some()
        || matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        )
    {
        return response;
    }
    let route: String = matched
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "(fallback)".to_string());

    if legacy_strict {
        // `Error::internal` logs the full message and keeps it out of production
        // response bodies (dev shows it as the usual development detail).
        return crate::error::status_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "legacy response-only pipeline diagnostic flagged a {method} to \
                 {route}: no browser_pipeline/api_pipeline processed the request, so the \
                 session was never loaded and CSRF was NOT enforced. Fix: \
                 PolicyRouter::browser(router, app.state().clone()) for the \
                 router that serves this route (PolicyRouter::api for JSON endpoints), or \
                 certify a deliberately pipeline-free route (e.g. a webhook with its own \
                 authentication) with .layer(from_fn(mark_pipeline_covered)) — all of \
                 these are in the prelude"
            ),
        )
        .into_response();
    }

    if first_uncovered_hit(&route) {
        if onrush_core::error::dev_mode() {
            tracing::warn!(
                method = %method,
                route,
                "state-changing response served outside browser_pipeline/api_pipeline — \
                 the session is never persisted and CSRF is NOT enforced on this route. \
                 Fix: PolicyRouter::browser(router, app.state().clone()) \
                 for the router that serves this route (PolicyRouter::api for JSON endpoints); \
                 a deliberately pipeline-free route (e.g. a webhook with its own \
                 authentication) can certify itself with \
                 .layer(from_fn(mark_pipeline_covered)) — all of these are in the \
                 prelude (warned once per route)"
            );
        } else {
            tracing::error!(
                method = %method,
                route,
                "state-changing response served outside browser_pipeline/api_pipeline — \
                 CSRF is NOT enforced on this route. Fix: \
                 PolicyRouter::browser(router, state) (or PolicyRouter::api) for \
                 the router that serves this route; certify a deliberately pipeline-free \
                 route (e.g. a webhook with its own authentication) with \
                 .layer(from_fn(mark_pipeline_covered)); or set \
                 RUSH_STRICT_PIPELINE=1 to fail such requests closed (logged once per route)"
            );
        }
    }
    response
}

/// `true` the first time `key` lands in `set` — the shared once-per-key dedup the
/// misconfiguration warnings below use, so a hot misbehaving route can't flood the
/// logs. Each warning keeps its own static set (they key differently: route
/// template vs raw path).
fn first_seen(
    set: &'static std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>>,
    key: &str,
) -> bool {
    let set = set.get_or_init(Default::default);
    let mut set = set
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set.insert(key.to_string())
}

/// Record an uncovered route, returning `true` the first time it's seen — the
/// guard logs once per route. Keyed by the matched route template (finite),
/// never the raw path.
fn first_uncovered_hit(route: &str) -> bool {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    first_seen(&SEEN, route)
}

/// Emit the development-only "this route is outside the pipeline" warning, at most
/// once per path so a hot route can't flood the logs. No-op in production.
pub(crate) fn warn_unpipelined_session(path: &str) {
    static WARNED_PATHS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();

    if !onrush_core::error::dev_mode() {
        return;
    }
    if first_seen(&WARNED_PATHS, path) {
        tracing::warn!(
            path,
            "`Session` extracted on a route outside browser_pipeline/api_pipeline — session \
             changes will not persist (no cookie is ever written), flash and login silently \
             vanish, and CSRF is NOT enforced. Fix: \
             PolicyRouter::browser(router, app.state().clone()) for the router \
             that serves this route (warned once per path, development only)"
        );
    }
}

/// Emit the development-only "this route is outside the pipeline" warning for
/// [`MemoCache`], at most once per path. No-op in production. Mirrors
/// [`warn_unpipelined_session`] exactly — same cause (no `browser_pipeline`/
/// `api_pipeline` on the route), same fix.
pub(crate) fn warn_unpipelined_memoize_cache(path: &str) {
    static WARNED_PATHS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();

    if !onrush_core::error::dev_mode() {
        return;
    }
    if first_seen(&WARNED_PATHS, path) {
        tracing::warn!(
            path,
            "`MemoCache` extracted on a route outside browser_pipeline/api_pipeline — \
             #[memoize] calls still return the right value, but every extraction gets its \
             own fresh, unshared cache, so nothing is actually deduplicated across the \
             controller/template/live-view call sites the feature is for. Fix: \
             PolicyRouter::browser(router, app.state().clone()) for the router \
             that serves this route (warned once per path, development only)"
        );
    }
}

/// Add conservative security response headers to every response (applied app-wide by
/// [`Onrush::serve`](crate::Onrush::serve)):
///
/// * `X-Content-Type-Options: nosniff` — don't MIME-sniff responses.
/// * `X-Frame-Options: DENY` — disallow framing (clickjacking).
/// * `Referrer-Policy: strict-origin-when-cross-origin` — don't leak full URLs cross-site.
///
/// Existing values are left untouched, so a handler can override per-route. A
/// `Content-Security-Policy` is intentionally *not* set here — a useful CSP is
/// app-specific (and the live layer currently uses an inline script), so it's left to the
/// app to add.
pub async fn security_headers(req: axum::extract::Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("strict-origin-when-cross-origin"));
    resp
}

async fn pipeline(
    state: AppState,
    req: axum::extract::Request,
    next: Next,
    csrf: CsrfPolicy,
) -> Response {
    let dev = state.is_dev();
    let work = pipeline_inner(state, req, next, csrf);
    if !dev {
        return work.await;
    }
    let (response, repeats) = onrush_orm::diagnose_reads(work).await;
    for read in repeats {
        tracing::warn!(model=read.model, operation=read.operation, column=?read.column, count=read.count,
            "Possible N+1 query. Consider preload, preload_many or a single is_in query.");
    }
    response
}

async fn pipeline_inner(
    state: AppState,
    mut req: axum::extract::Request,
    next: Next,
    csrf: CsrfPolicy,
) -> Response {
    // 1. Load the session from the (verified) cookie.
    let had_session_cookie = session_cookie_present(&req, &state);
    let session = load_session(&req, &state);
    // This session is pipeline-managed: its changes WILL be written back to the
    // cookie, and the marker lets the Session extractor tell covered routes apart
    // from forgotten ones (see `Pipelined`).
    session.mark_tracked();
    session.set_signing_secret(state.secret());
    session.set_app_origin(state.host());
    session.set_app_time_zone(state.time_zone().name());
    // `Onrush::serve`'s CSP nonce middleware always mints a nonce (see
    // `crate::csp`), but only hand it to the session — and so only render it onto
    // the live-client script/style tags — when the app actually `manage`d a
    // `CspPolicy`. Otherwise the nonce is inert (no header will ever reference
    // it) and stamping it into every page's HTML anyway would be a pointless,
    // undocumented behavior change for apps that never opted into CSP at all.
    if state.get::<crate::csp::CspPolicy>().is_some()
        && let Some(csp_nonce) = req.extensions().get::<crate::csp::CspNonce>()
    {
        session.set_csp_nonce(csp_nonce.0.clone());
    }
    // Record whether htmx sent this request, so the response helpers that already
    // take a `&Session` can adapt (an `HX-Redirect` instead of a 303 that htmx
    // would follow and swap; a fragment instead of a full page) — see
    // `Session::is_htmx`. Read from the same header the `HxRequest` extractor
    // uses, so the two can't disagree.
    session.set_htmx(crate::htmx::sent_by_htmx(req.headers()));
    session.set_whole_document(crate::htmx::wants_whole_document(req.headers()));
    req.extensions_mut().insert(session.clone());
    // The state, for layers inside the pipeline that have no router state of their own (the
    // `Idempotency-Key` layer reads it).
    req.extensions_mut().insert(state.clone());
    // A fresh, empty per-request memoization cache — see `crate::memoize::MemoCache`.
    // One instance per request, shared by every `#[memoize]`-annotated function called
    // while handling it (a controller, a template global, a live view's disconnected
    // SSR mount — anywhere the `MemoCache` extractor or an explicit `&cache` reaches),
    // and dropped (never persisted) once the response is sent.
    req.extensions_mut().insert(MemoCache::new());
    req.extensions_mut().insert(Pipelined);
    if matches!(csrf, CsrfPolicy::Always) {
        req.extensions_mut().insert(BrowserPipelined);
    }

    // The locale for CSRF rejections and the error page below: the app's
    // `ErrorPages::locale`, else English. Resolved lazily, only when something
    // renders. The head is shared with the outer layer.
    let head: std::sync::Arc<crate::error_pages::RequestHead> = req
        .extensions()
        .get::<std::sync::Arc<crate::error_pages::RequestHead>>()
        .cloned()
        .unwrap_or_else(|| {
            std::sync::Arc::new(crate::error_pages::RequestHead::from_request(&req))
        });
    let locale = crate::error_pages::LazyLocale::new(head.clone(), &state);
    if state.get::<crate::error_pages::RequestLocale>().is_some() {
        session.set_locale(&locale);
    }

    // CSRF's own gate: only the four verbs HTML forms and typical JSON clients
    // actually use. Origin verification below deliberately does NOT reuse this —
    // see `is_state_changing`.
    let is_unsafe = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    // Origin verification's own, wider gate: everything [`crate::origin::verify_origin`]
    // itself treats as state-changing (anything but `GET`/`HEAD`/`OPTIONS`), so an
    // exotic verb reached via `axum::routing::any` (a `PROPFIND`, a bespoke verb a
    // client library sends) can't skip origin protection just because it isn't one
    // of CSRF's four allowlisted methods. `is_unsafe` above is a strict subset of
    // this, so wherever CSRF applies, origin verification does too.
    let is_state_changing = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);

    // Same cookie-gating policy for both checks (always for the browser pipeline,
    // only cookie-authenticated ones for the API pipeline — a Bearer-token
    // client's legitimate cross-origin call carries no ambient cookie for a
    // forged page to ride along on, so it needs neither check; see
    // `crate::origin`) — they just apply it over different method gates.
    let policy_applies = match csrf {
        CsrfPolicy::Always => true,
        // Only cookie-authenticated requests need either check; a token client
        // sending no session cookie is exempt.
        CsrfPolicy::WhenSessionCookie => had_session_cookie,
    };
    let origin_check_required = is_state_changing && policy_applies;
    let csrf_required = is_unsafe && policy_applies;

    let response = if origin_check_required {
        // Origin verification first — it's a header check, no body read, so a
        // cross-origin request is rejected before CSRF ever buffers/scans the
        // body.
        match enforce_origin(&req, &state) {
            Some(rejection) => rejection,
            None if csrf_required => {
                match enforce_csrf(&mut req, &session, had_session_cookie, &locale).await {
                    Some(rejection) => rejection,
                    None => next.run(req).await,
                }
            }
            None => next.run(req).await,
        }
    } else {
        // No `else if csrf_required` arm here: `is_unsafe` (CSRF's method gate)
        // is a strict subset of `is_state_changing` (origin verification's gate),
        // and both are ANDed with the same `policy_applies` — so `csrf_required`
        // is unreachable-by-construction whenever `origin_check_required` is
        // false, not just unreachable "in practice". A branch for it would be
        // dead code no test could exercise and no mutant could kill, so it was
        // removed rather than kept as an uncoverable fallback; see the
        // `is_state_changing` comment above for the subset proof this relies on.
        next.run(req).await
    };

    // 2. If the handler `?`-bubbled an `Error`, re-render it for this client:
    // the styled HTML page or the JSON envelope, negotiated from `Accept` with the
    // pipeline's format as the default.
    let cx = crate::error_pages::RenderCx {
        state: &state,
        head: &head,
        locale: &locale,
        session: Some(&session),
        in_pipeline: true,
        default_json: csrf.defaults_to_json(),
    };
    // Axum's own empty 404 (unmatched URL) / 405 (wrong method) never carry an
    // `Error`; they get the same negotiated page here, where the pipeline's
    // default format is known (JSON for `api_pipeline`).
    let response = crate::error_pages::render_error_response(&cx, response);

    // The one-line access log (method/path/status/latency + request id) is emitted
    // app-wide by `observe`, so the session pipeline no longer logs it here.
    let mut response = finalize(response, &session, &state);
    // Certify to `pipeline_coverage_guard` that a pipeline processed this request
    // (this covers the pipeline's own rejections too — a CSRF 403 *is* coverage).
    response.extensions_mut().insert(PipelineCovered);
    // Handed to the outer layer, so an app's `ErrorPages` sees the session.
    response.extensions_mut().insert(session.clone());
    response
}

/// The raw (unverified) rush session-cookie value from a request's headers, if present,
/// looked up under `name` — [`crate::session::COOKIE_NAME`] in development/test,
/// [`crate::session::COOKIE_NAME_PROD`] in production (see
/// [`AppState::hardened_cookies`]). Single source of truth for where the cookie lives,
/// shared by the helpers below so cookie parsing can't drift between them.
fn raw_session_cookie<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    crate::cookie::raw_cookie(headers, name)
}

/// Whether the request carries rush's session cookie at all (regardless of whether it
/// verifies). Used by the API pipeline to decide if CSRF applies — i.e. is this an
/// ambient cookie-authenticated request, or a cookie-less token client?
fn session_cookie_present(req: &axum::extract::Request, state: &AppState) -> bool {
    raw_session_cookie(
        req.headers(),
        crate::session::cookie_name(state.hardened_cookies()),
    )
    .is_some()
}

/// Read and verify the session cookie, falling back to an empty session. Uses the full
/// secret ring ([`AppState::secrets`]) so a cookie signed with a previous secret still
/// verifies during a rotation (and is then re-issued under the current secret).
fn load_session(req: &axum::extract::Request, state: &AppState) -> Session {
    session_from_state(req.headers(), state)
}

/// Load a session against this application's full current/previous signing-key ring.
/// Revocation verification remains the transport's responsibility.
pub fn session_from_state(headers: &axum::http::HeaderMap, state: &AppState) -> Session {
    match raw_session_cookie(
        headers,
        crate::session::cookie_name(state.hardened_cookies()),
    ) {
        Some(value) => Session::verify_any(value, &state.secrets()),
        None => Session::empty(),
    }
}

/// Load and verify the rush session from a request's headers (the `Cookie` header),
/// falling back to an empty session for a missing, malformed, expired, or forged cookie.
/// `hardened` selects which cookie name to look under — pass
/// [`AppState::hardened_cookies`] so this agrees with whatever `finalize` (this
/// module's own cookie-writing logic, private) issued.
///
/// Compatibility loader for a single signing key. Framework transports use
/// [`session_from_state`] so previous-key rotation is honored consistently.
/// Prefer that helper whenever AppState is available.
pub fn session_from_headers(
    headers: &axum::http::HeaderMap,
    secret: &str,
    hardened: bool,
) -> Session {
    match raw_session_cookie(headers, crate::session::cookie_name(hardened)) {
        Some(value) => Session::verify(value, secret),
        None => Session::empty(),
    }
}

/// Origin verification for an unsafe request — see [`crate::origin`]. Cheaper than
/// [`enforce_csrf`] (a header check, no body read), so [`pipeline`] runs it first.
/// Returns `Some(response)` to short-circuit with the `403` rejection, or `None` to
/// proceed. Uses the [`crate::origin::OriginConfig`] `manage`d on `state` (or the
/// all-defaults configuration if none was), and does nothing at all when that config
/// was built with
/// [`dangerously_disable_origin_verification`](crate::origin::OriginConfig::dangerously_disable_origin_verification).
///
/// Also logs a rejection server-side (see [`crate::origin::reject_cross_origin`]) —
/// this check runs before CSRF, so a cross-origin `403` hits it first; it needed
/// the same #146 fix CSRF got, or the first line of defense would still be the
/// one left undiagnosable in production.
fn enforce_origin(req: &axum::extract::Request, state: &AppState) -> Option<Response> {
    let config = state
        .get::<crate::origin::OriginConfig>()
        .cloned()
        .unwrap_or_default()
        .with_server_origin(state.host());
    if config.is_disabled() {
        return None;
    }
    let path = request_log_path(req.extensions());
    crate::origin::reject_cross_origin(req.method(), req.headers(), req.uri(), path, &config)
}

/// For an unsafe request: buffer a form body (if any) and validate the CSRF token.
/// The `_method` override is *not* applied here — `RouterExt::resources` dispatches
/// it at the route level, since `Router::layer` middleware runs after routing.
/// Returns `Some(response)` to short-circuit with a rejection, or `None` to proceed
/// (with `req`'s body re-attached).
async fn enforce_csrf(
    req: &mut axum::extract::Request,
    session: &Session,
    had_session_cookie: bool,
    locale: &crate::error_pages::LazyLocale,
) -> Option<Response> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase())
        .unwrap_or_default();
    let is_form = content_type.starts_with("application/x-www-form-urlencoded");
    let is_multipart = content_type.starts_with("multipart/form-data");

    if is_multipart {
        return enforce_csrf_multipart(req, session, had_session_cookie, locale).await;
    }

    if is_form {
        // Buffer the body once so we can read the token and re-inject it.
        let (parts, body) = std::mem::replace(req, dummy_request()).into_parts();
        let bytes = match axum::body::to_bytes(body, MAX_FORM_BYTES).await {
            Ok(b) => b,
            Err(_) => {
                return Some(reject(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    locale.t("form_body_too_large", "form body too large"),
                ));
            }
        };
        // urlencoded parsing is lossy and rarely fails for this target, but if it
        // ever does, surface it as a client error (400) rather than misreporting it
        // as a CSRF failure (403).
        if let Err(response) = crate::extract::check_param_count(&bytes) {
            return Some(response);
        }
        let pairs: Vec<(String, String)> = match serde_urlencoded::from_bytes(&bytes) {
            Ok(pairs) => pairs,
            Err(_) => {
                return Some(reject(
                    StatusCode::BAD_REQUEST,
                    locale.t("malformed_form_data", "malformed form data"),
                ));
            }
        };

        let token = pairs
            .iter()
            .find(|(k, _)| k == onrush_view::form::CSRF_FIELD)
            .map(|(_, v)| v.clone());
        let submitted_token = token.is_some();
        if !token.map(|t| session.verify_csrf(&t)).unwrap_or(false) {
            let cause = csrf_failure_cause(session, had_session_cookie, submitted_token);
            return Some(csrf_reject(
                &parts.method,
                &parts.extensions,
                cause,
                CsrfChannel::FormField,
                locale,
            ));
        }

        // Rebuild the request with the buffered body so handlers can read it again.
        // (We don't rewrite the method here — see the module docs and
        // `RouterExt::resources`, which dispatches `_method` at the route level.)
        *req = axum::extract::Request::from_parts(parts, Body::from(bytes));
        None
    } else {
        // Non-form unsafe request: require the token in a header.
        let header_token = req
            .headers()
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let submitted_token = header_token.is_some();
        if header_token
            .map(|t| session.verify_csrf(&t))
            .unwrap_or(false)
        {
            None
        } else {
            let cause = csrf_failure_cause(session, had_session_cookie, submitted_token);
            Some(csrf_reject(
                req.method(),
                req.extensions(),
                cause,
                CsrfChannel::Header,
                locale,
            ))
        }
    }
}

/// CSRF for a `multipart/form-data` request (a file-upload form). The token may
/// arrive in the `X-CSRF-Token` header (htmx/fetch — checked first, since it needs
/// no body inspection at all) or, the browser-form way, as the hidden
/// `_csrf_token` text field inside the multipart body.
///
/// For the field case the body is **streamed, never buffered whole**. A pump
/// reads frames from the body (bounded by the request's `DefaultBodyLimit`,
/// i.e. the app-wide `MAX_BODY_BYTES` cap) and, for each frame, first RETAINS
/// it for replay — in memory up to [`CSRF_SCAN_SPILL_BYTES`], past that in a
/// self-deleting spool temp file — and then feeds it over a bounded channel to
/// a scanner task driving axum's `Multipart` (the extractor's engine; no
/// hand-rolled MIME parsing). Pumping and scanning stop the moment the token
/// field has been read — framework forms emit it first, so normally only the
/// first small part is ever inspected. On success the handler receives a
/// byte-identical body: the retained prefix chained with the untouched
/// remainder of the original stream. Retention happens at the pump — when a
/// frame leaves the real body — so the replay is exact regardless of how much
/// the scanner consumed. CSRF is thus still verified before the handler runs,
/// while memory stays bounded by a constant no matter how large the upload is.
///
/// One consequence of stopping early: when a valid token is read before the
/// body ends, a body that *later* exceeds `DefaultBodyLimit` (or turns
/// malformed) is no longer caught here — the error surfaces while the handler
/// reads the replayed body instead. `FormData`/multer preserves the `413`/`400`
/// statuses, so framework handlers are unaffected; a handler consuming the raw
/// body sees the stream error mid-read rather than a middleware `413`.
async fn enforce_csrf_multipart(
    req: &mut axum::extract::Request,
    session: &Session,
    had_session_cookie: bool,
    locale: &crate::error_pages::LazyLocale,
) -> Option<Response> {
    use axum::RequestExt;
    use axum::body::Bytes;
    use tokio_stream::StreamExt;

    // Header first: a valid X-CSRF-Token means the body never needs to be touched.
    let header_token = req
        .headers()
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok());
    if let Some(token) = header_token
        && session.verify_csrf(token)
    {
        return None;
    }

    // Take ownership of the request; the frame stream below enforces the
    // request's own `DefaultBodyLimit` as it is read.
    let (parts, body) = std::mem::replace(req, dummy_request())
        .with_limited_body()
        .into_parts();

    // Retention: in memory up to the spill threshold, then a temp file that
    // unlinks on drop. The spool dir honors an `UploadLimits` extension when
    // one is visible here, so an app that pointed upload spooling at a
    // dedicated volume covers this spool too.
    let spool_dir = parts
        .extensions
        .get::<crate::upload::UploadLimits>()
        .map(crate::upload::UploadLimits::spool_dir)
        .unwrap_or_else(std::env::temp_dir);
    let mut retained = crate::spool::Spool::new(CSRF_SCAN_SPILL_BYTES, spool_dir);

    // The scanner: axum's `Multipart` driven over a channel-backed probe body,
    // running as its own task so the pump below can feed it with backpressure.
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(CSRF_SCAN_CHANNEL_FRAMES);
    let probe_body = Body::from_stream(
        tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>),
    );
    let mut scan = tokio::spawn(multipart_csrf_token(
        parts.headers.clone(),
        parts.extensions.clone(),
        probe_body,
    ));

    // The pump: retain each frame, then feed it to the scanner — stopping as
    // soon as the scanner has its answer (token read, clean end, or error).
    let mut stream = body.into_data_stream();
    let mut tx = Some(tx);
    let (verdict, body_eof) = loop {
        tokio::select! {
            // The scanner is done — stop reading; the unread remainder stays
            // in `stream` for replay.
            res = &mut scan => break (scan_verdict(res), false),
            frame = stream.next() => match frame {
                Some(Ok(chunk)) => {
                    // Retain FIRST (replay must be exact no matter how much
                    // the scanner consumed) …
                    if let Err(e) = retained.write(&chunk).await {
                        scan.abort();
                        return Some(spool_failure(&e, locale));
                    }
                    // … then feed the scanner. A closed channel means the
                    // scanner already finished; fetch its verdict.
                    if let Some(sender) = &tx
                        && sender.send(chunk).await.is_err()
                    {
                        break (scan_verdict((&mut scan).await), false);
                    }
                }
                Some(Err(_)) => {
                    // The limited body errored mid-stream: over
                    // `DefaultBodyLimit` (or the transport died) — the same
                    // rejection the buffered path used to produce.
                    scan.abort();
                    return Some(reject(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        locale.t("multipart_body_too_large", "multipart body too large"),
                    ));
                }
                None => {
                    // Body finished: close the probe so the scanner sees
                    // end-of-stream, then take its verdict.
                    drop(tx.take());
                    break (scan_verdict((&mut scan).await), true);
                }
            }
        }
    };

    let token = match verdict {
        Ok(token) => token,
        Err(()) => {
            return Some(reject(
                StatusCode::BAD_REQUEST,
                locale.t(
                    "malformed_multipart_form_data",
                    "malformed multipart form data",
                ),
            ));
        }
    };

    let submitted_token = token.is_some();
    if !token.map(|t| session.verify_csrf(&t)).unwrap_or(false) {
        let cause = csrf_failure_cause(session, had_session_cookie, submitted_token);
        return Some(csrf_reject(
            &parts.method,
            &parts.extensions,
            cause,
            CsrfChannel::FormField,
            locale,
        ));
    }

    // Token verified: rebuild the request as retained prefix + unconsumed
    // remainder — byte-identical to what the client sent. (When the pump saw
    // end-of-stream the retained payload already IS the whole body; the spent
    // stream isn't polled again.)
    let payload = match retained.finish().await {
        Ok(payload) => payload,
        Err(e) => return Some(spool_failure(&e, locale)),
    };
    let replay = match payload {
        crate::spool::Payload::Memory(bytes) => {
            if body_eof {
                Body::from(bytes)
            } else {
                Body::from_stream(tokio_stream::once(Ok::<_, axum::Error>(bytes)).chain(stream))
            }
        }
        crate::spool::Payload::Spooled { path, .. } => {
            let prefix = match crate::spool::SpoolStream::open(path).await {
                Ok(prefix) => prefix.map(|r| r.map_err(axum::Error::new)),
                Err(e) => return Some(spool_failure(&e, locale)),
            };
            if body_eof {
                Body::from_stream(prefix)
            } else {
                Body::from_stream(prefix.chain(stream))
            }
        }
    };
    *req = axum::extract::Request::from_parts(parts, replay);
    None
}

/// A spool I/O failure during the CSRF scan (disk full, unwritable temp dir):
/// log the detail server-side, answer with a terse `500` — an `io::Error` can
/// carry paths and OS detail that don't belong in a response body.
fn spool_failure(e: &std::io::Error, locale: &crate::error_pages::LazyLocale) -> Response {
    tracing::error!(error = %e, "CSRF scan spooling failed");
    reject(
        StatusCode::INTERNAL_SERVER_ERROR,
        locale.t("upload_processing_failed", "upload processing failed"),
    )
}

/// Unwrap the scanner task's join result; a panicked (or cancelled) scanner
/// counts as unparseable multipart, failing closed as a `400`.
fn scan_verdict(
    res: Result<Result<Option<String>, ()>, tokio::task::JoinError>,
) -> Result<Option<String>, ()> {
    res.unwrap_or(Err(()))
}

/// Find the hidden `_csrf_token` text field in a multipart `body` — the
/// channel-fed probe — using axum's `Multipart` (multer): no hand-rolled MIME
/// parsing. Returns the moment the token field has been read; parts after it
/// are never requested (that return is what stops the pump). The token field
/// itself is read incrementally under [`CSRF_TOKEN_MAX_BYTES`] — over the cap
/// is `Err(())`, failing closed. `headers` (for the boundary) and `extensions`
/// (so the same `DefaultBodyLimit` applies as everywhere else) are the real
/// request's. `Err(())` means the body isn't acceptable multipart at all.
async fn multipart_csrf_token(
    headers: axum::http::HeaderMap,
    extensions: axum::http::Extensions,
    body: Body,
) -> Result<Option<String>, ()> {
    use axum::extract::{FromRequest, Multipart};

    let mut probe = axum::extract::Request::new(body);
    *probe.headers_mut() = headers;
    probe.extensions_mut().extend(extensions);

    let mut multipart = Multipart::from_request(probe, &()).await.map_err(|_| ())?;
    while let Some(mut field) = multipart.next_field().await.map_err(|_| ())? {
        if field.file_name().is_none() && field.name() == Some(onrush_view::form::CSRF_FIELD) {
            // Read the token field incrementally under a hard cap — never
            // `field.text()`, which buffers the whole field bounded only by
            // `DefaultBodyLimit` and would re-open the unbounded-RAM hole for
            // a hostile multi-megabyte "token".
            let mut data: Vec<u8> = Vec::new();
            while let Some(chunk) = field.chunk().await.map_err(|_| ())? {
                if data.len().saturating_add(chunk.len()) > CSRF_TOKEN_MAX_BYTES {
                    // Fail closed: stop accumulating right here. `Err` maps to
                    // the malformed-multipart `400`, so verification never
                    // proceeds — see `CSRF_TOKEN_MAX_BYTES`.
                    return Err(());
                }
                data.extend_from_slice(&chunk);
            }
            // Lossy decode mirrors how the `FormData` extractor reads text
            // fields; a mangled token simply fails verification.
            return Ok(Some(String::from_utf8_lossy(&data).into_owned()));
        }
    }
    Ok(None)
}

/// Where the CSRF token was expected for this request shape.
#[derive(Clone, Copy)]
enum CsrfChannel {
    /// A form post: the hidden `_csrf_token` field.
    FormField,
    /// Anything else: the `X-CSRF-Token` header.
    Header,
}

/// Which precondition a CSRF check failed on. Computed once, at the point of
/// rejection, so the production log and the dev-only response body derive from
/// the same value and can never say different things about the same request —
/// see [`csrf_failure_cause`], [`csrf_failure_message`], and [`csrf_reject`],
/// which ties the two together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CsrfFailureCause {
    /// No token arrived at all: an empty/absent form field, or a missing header.
    NoTokenSubmitted,
    /// A token was submitted, but the request carried no session cookie, so
    /// there was nothing to verify it against.
    NoSessionCookie,
    /// The session cookie verified, but the session stores no CSRF token —
    /// stale, or signed under a different `SECRET_KEY_BASE`.
    NoCsrfTokenInSession,
    /// A session with a CSRF token exists, but it doesn't match what was
    /// submitted — typically a stale form (the session was cycled, e.g. by
    /// login, after the page rendered).
    TokenMismatch,
}

impl std::fmt::Display for CsrfFailureCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CsrfFailureCause::NoTokenSubmitted => "no_token_submitted",
            CsrfFailureCause::NoSessionCookie => "no_session_cookie",
            CsrfFailureCause::NoCsrfTokenInSession => "no_csrf_token_in_session",
            CsrfFailureCause::TokenMismatch => "token_mismatch",
        })
    }
}

/// The one place that decides *why* a CSRF check failed. Both the log line and
/// the (dev-only) response body call this — see [`csrf_reject`] — rather than
/// each re-deriving the cause from `session`/`had_session_cookie`/
/// `submitted_token`, which is exactly how the two used to drift: the message
/// computed this, and nothing else ever saw the answer.
fn csrf_failure_cause(
    session: &Session,
    had_session_cookie: bool,
    submitted_token: bool,
) -> CsrfFailureCause {
    if !submitted_token {
        CsrfFailureCause::NoTokenSubmitted
    } else if !had_session_cookie {
        CsrfFailureCause::NoSessionCookie
    } else if !session.has_csrf_token() {
        CsrfFailureCause::NoCsrfTokenInSession
    } else {
        CsrfFailureCause::TokenMismatch
    }
}

/// The body of a CSRF `403`. In production it stays deliberately terse. In
/// development it says exactly which precondition failed and what to do about
/// it, because "invalid or missing CSRF token" alone has sent many a developer
/// spelunking through the framework source.
fn csrf_failure_message(
    cause: CsrfFailureCause,
    channel: CsrfChannel,
    locale: &crate::error_pages::LazyLocale,
) -> String {
    if !onrush_core::error::dev_mode() {
        return locale.t("csrf_invalid_or_missing", "invalid or missing CSRF token");
    }

    let detail = match cause {
        CsrfFailureCause::NoTokenSubmitted => match channel {
            CsrfChannel::FormField => {
                "the form did not submit a `_csrf_token` field. Build forms with \
                 `Form::new(action).csrf(session.csrf_token())` so the hidden field is included"
            }
            CsrfChannel::Header => {
                "the request did not send an `X-CSRF-Token` header. Non-form requests \
                 (JSON, fetch, htmx) must put the value of `session.csrf_token()` in that header"
            }
        },
        CsrfFailureCause::NoSessionCookie => {
            "a token was submitted, but the request carried no session cookie, so there is \
             nothing to verify it against. The page with the form must be served by this app \
             (same origin) so the `_rush_session` cookie is set — and the route serving that \
             page must also run inside the pipeline"
        }
        CsrfFailureCause::NoCsrfTokenInSession => {
            "a token was submitted, but the session has no CSRF token stored. The session \
             cookie may be stale, expired, or signed with a different SECRET_KEY_BASE — \
             reload the form page to get a fresh session and token"
        }
        CsrfFailureCause::TokenMismatch => {
            "the submitted token does not match the session's token. The form is probably \
             stale (the session was cycled — e.g. by login — after the form was rendered); \
             reload the form page"
        }
    };

    format!(
        "CSRF check failed: {detail}. \
         [Development detail — in production this message is just \
         \"invalid or missing CSRF token\".]"
    )
}

/// Reject a CSRF-failing request: log `cause` server-side, then build the
/// `403` body for it. Both derive from the single [`CsrfFailureCause`] the
/// caller already computed (via [`csrf_failure_cause`]), so a production
/// deployment — where the body is deliberately terse — still gets the
/// diagnosis, just in the log instead of the response. This is the fix for
/// the "CSRF 403 is undiagnosable in production" gap: the cause used to be
/// computed only for the dev-only message and thrown away otherwise.
///
/// Logged: `cause`, the request method, and a path — see [`request_log_path`]
/// for why that's the matched route, never the literal one. Never logged: the
/// query string, the submitted token, the session's token, or the raw cookie —
/// the cause is enough to diagnose from, and none of those four belongs in a
/// log.
fn csrf_reject(
    method: &Method,
    extensions: &axum::http::Extensions,
    cause: CsrfFailureCause,
    channel: CsrfChannel,
    locale: &crate::error_pages::LazyLocale,
) -> Response {
    let path = request_log_path(extensions);
    tracing::warn!(
        cause = %cause,
        method = %method,
        path = %path,
        "CSRF check rejected a request"
    );
    // The message is already translated; the pending page carries it as the
    // fallback so the renderer can classify the rejection as `Csrf` (an error
    // page can then offer a reload link) without re-deriving the text.
    kind_rejection(
        ErrorKind::Csrf,
        "csrf_rejected",
        csrf_failure_message(cause, channel, locale),
    )
}

/// A `403` classed as `kind`, carrying an already-built public `message`.
pub(crate) fn kind_rejection(kind: ErrorKind, key: &'static str, message: String) -> Response {
    crate::error::pending_response(PendingErrorPage::new(
        StatusCode::FORBIDDEN,
        kind,
        key,
        message,
    ))
}

/// The path to log for a rejected request: axum's `MatchedPath` — the route
/// *template* (`/password/reset/{token}`) — never the literal path, because a
/// captured segment can carry a secret: `rush gen auth` generates exactly that
/// route (`onrush_cli::gen_auth`), and its token rides in the path (see
/// `onrush_auth::tokens`). These rejections log at WARN, which deployments
/// ship to alerting and retain longest — no place for a secret. The literal
/// path is not lost: `observe`'s INFO access line already holds it for every
/// request (an exposure this function cannot fix, but one confined to the
/// short-retention log), and the shared `request_id` span correlates the two
/// lines.
///
/// `MatchedPath` is present whenever a route matched (`Router::layer`
/// middleware runs after routing — see the module docs), which is the normal
/// case for a rejection. It is absent when no route matched — `Router::layer`
/// wraps the fallback too, and a mangled reset link still carries a live
/// token — and under `nest_service` mounts, where axum withholds it. Falling
/// back to the literal path would reintroduce the exact leak this function
/// exists to prevent, so those cases log the `"(fallback)"` marker
/// [`pipeline_coverage_guard`] already uses.
fn request_log_path(extensions: &axum::http::Extensions) -> &str {
    extensions
        .get::<axum::extract::MatchedPath>()
        .map(axum::extract::MatchedPath::as_str)
        .unwrap_or("(fallback)")
}

/// After the handler runs, persist the session if it changed.
fn finalize(mut response: Response, session: &Session, state: &AppState) -> Response {
    if session.is_dirty() {
        let value = session.sign(state.secret());
        // The one flag drives both the cookie's name and its `Secure` attribute —
        // see `AppState::hardened_cookies` and `session::cookie_name` for why they
        // must never be set independently: `__Host-` is a lie (and the browser
        // refuses the cookie outright) unless `Secure` — among `Path=/` and no
        // `Domain`, both already true below — actually holds.
        let hardened = state.hardened_cookies();
        let name = crate::session::cookie_name(hardened);
        let secure = if hardened { "; Secure" } else { "" };
        // `Max-Age` aligns the browser's cookie lifetime with the signed payload's expiry
        // (both `DEFAULT_TTL_SECS`), so the cookie isn't kept around after it can no longer
        // verify, and isn't a session-only cookie that the payload outlives.
        let max_age = crate::session::DEFAULT_TTL_SECS;
        let cookie =
            format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}");
        if let Ok(header_value) = HeaderValue::from_str(&cookie) {
            response
                .headers_mut()
                .append(header::SET_COOKIE, header_value);
        }
    }
    response
}

/// Render a rejection. Every **client-error** status this middleware produces (403
/// CSRF, 400 malformed, 413 body-too-large) goes through the same error rendering as
/// `?`-bubbled errors — the response carries an `ErrorContext`, so the pipeline
/// re-renders it as the styled HTML page or a JSON envelope per the request's
/// `Accept`, exactly like a handler's own error would. `spool_failure`'s rare `500`
/// deliberately stays a plain tuple instead: routing it through `status_error` would
/// classify it as `Error::Internal` (non-public), suppressing the terse, already-safe,
/// locale-translated message it built on purpose — see that function.
fn reject(status: StatusCode, message: impl Into<String>) -> Response {
    let message = message.into();
    match status {
        StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => {
            crate::error::status_error(status, message).into_response()
        }
        _ => (status, message).into_response(),
    }
}

/// A placeholder used only to swap out of `&mut req` while we take ownership of the
/// body; immediately overwritten.
fn dummy_request() -> axum::extract::Request {
    axum::extract::Request::new(Body::empty())
}
