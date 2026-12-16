//! Cross-origin request protection — defense in depth alongside CSRF tokens.
//!
//! [`browser_pipeline`](crate::middleware::browser_pipeline) already rejects a
//! state-changing request that doesn't carry a valid CSRF token (see
//! [`middleware`](crate::middleware)). That closes the classic CSRF hole, but the
//! session cookie's `SameSite=Lax` still leaves one gap CSRF tokens alone don't
//! close: a request forged from a **sibling subdomain** of the same site (say,
//! `evil.app.example` against `app.example`) is same-*site* as far as `SameSite`
//! is concerned, so the cookie still rides along — and if that subdomain is ever
//! compromised (a stale subdomain takeover, a misconfigured preview deploy), it
//! can submit a same-site form carrying a stolen or replayed CSRF token just as
//! easily as the real app can. [`verify_origin`] closes that gap using signals a
//! CSRF token can't see at all: what the *browser itself* says about where the
//! request came from.
//!
//! For every request whose method is not `GET`, `HEAD`, or `OPTIONS`, the check
//! requires the browser-provided `Sec-Fetch-Site` header to be `same-origin` or
//! `none` (a direct navigation) — `same-site` is rejected on purpose, since a
//! sibling subdomain is exactly what it's meant to catch. Older browsers that
//! predate `Sec-Fetch-Site` send only `Origin`; for those, the `Origin` header's
//! host is compared against the request's own host instead. A request carrying
//! **neither** header passes: those are non-browser clients (`curl`,
//! server-to-server calls), which don't attach cookies ambiently and so can't be
//! forged through a victim's browser in the first place — there is nothing this
//! check could protect against for them, and rejecting them would only break
//! legitimate API/CLI/webhook traffic that was never at risk.
//!
//! [`browser_pipeline`](crate::middleware::browser_pipeline) runs this check on
//! every state-changing request, before the route runs (see [`middleware`
//! docs](crate::middleware) and the "Cross-origin request protection" section of
//! the sessions chapter). [`api_pipeline`](crate::middleware::api_pipeline) runs
//! it only when the request carries a session cookie — the same condition it
//! already uses for CSRF — so a Bearer-token API client making a legitimate
//! cross-origin call (no ambient cookie for a forged page to ride along on) is
//! never caught by it.
//!
//! If a page on another origin legitimately calls your app cross-origin, trust
//! that origin explicitly:
//!
//! ```
//! use onrush_web::origin::OriginConfig;
//!
//! let config = OriginConfig::new().trust_origin("https://widget.example.com");
//! ```
//!
//! `manage` it on [`Onrush`](crate::app::Onrush) so the pipelines see it:
//!
//! ```no_run
//! # use onrush_web::prelude::*;
//! # use onrush_web::origin::OriginConfig;
//! # use onrush_core::Config;
//! # use onrush_orm::Repo;
//! # async fn boot(config: Config, repo: Repo) {
//! let app = Onrush::new(config, repo)
//!     .manage(OriginConfig::new().trust_origin("https://widget.example.com"));
//! # }
//! ```
//!
//! **`trust_origin` only lifts *this* check — never CSRF.** `browser_pipeline`
//! enforces CSRF unconditionally (`Always`), so trusting an origin there still
//! leaves a cross-origin `POST` needing a valid onrush CSRF token, which a page
//! this app didn't render (an external form, a third-party redirect) can never
//! carry. `trust_origin` earns its keep in two situations instead: a request
//! whose *own* protocol already proves it isn't forged (a webhook verified by
//! its own signature, routed outside either pipeline via the standalone
//! [`origin_verification`] layer below — CSRF never applies there either, since
//! nothing wired it in); or an [`api_pipeline`](crate::middleware::api_pipeline)
//! endpoint called cross-site by a client that *does* carry the session cookie
//! (e.g. `SameSite=None`, an authenticated widget your own JS embeds on a
//! partner's page) and so *can* read `session.csrf_token()` and send it back in
//! the `X-CSRF-Token` header — the origin check is what `trust_origin` clears
//! there, and CSRF is satisfied normally, the way any header-token client
//! satisfies it. See the "Cross-origin request protection" section of the
//! sessions chapter for a full worked example, including why onrush's own OAuth
//! support (`onrush_auth::oauth`) needs none of this at all: its callback is a
//! plain `GET` (`?code=&state=`), and `GET` is exempt from both this check and
//! CSRF outright.
//!
//! The check is also available as the standalone [`origin_verification`] layer,
//! for a router (or part of one) that doesn't go through either pipeline but still
//! wants this protection — wire it with `from_fn_with_state` like any other
//! onrush-web middleware.
//!
//! Without an [`OriginConfig`] managed, the defaults apply: no trusted origins,
//! the check on. [`OriginConfig::dangerously_disable_origin_verification`] turns
//! it off entirely — only reach for that if the application enforces its own
//! defense against cross-site request forgery, since without it (and without
//! CSRF tokens, which this is *in addition to*, not a replacement for) nothing
//! stops a state-changing cross-origin request.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use onrush_core::Error;

use crate::state::AppState;

/// App-managed configuration for cross-origin request protection — see the
/// [module docs](crate::origin). `manage` one on
/// [`Onrush`](crate::app::Onrush) to trust extra origins or turn the check off;
/// without one, the pipelines use [`OriginConfig::default`] (no trusted origins,
/// the check on).
#[derive(Clone, Debug, Default)]
pub struct OriginConfig {
    trusted_origins: Vec<String>,
    disabled: bool,
    server_origin: Option<String>,
}

impl OriginConfig {
    /// The all-defaults configuration: no trusted origins, the check on.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the externally visible application origin (including scheme).
    pub fn with_server_origin(mut self, origin: &str) -> Self {
        self.server_origin = Some(origin.trim_end_matches('/').to_owned());
        self
    }

    /// Trusts `origin` to send state-changing cross-origin requests, exempting it
    /// from [`verify_origin`] regardless of what `Sec-Fetch-Site` says.
    ///
    /// Compared against the request's `Origin` header, so pass the full
    /// serialized origin: scheme, host, and any non-default port
    /// (`"https://accounts.example.com"`), with no trailing slash and no path.
    /// Chainable — call it once per origin to trust several.
    #[must_use]
    pub fn trust_origin(mut self, origin: impl Into<String>) -> Self {
        self.trusted_origins.push(origin.into());
        self
    }

    /// Turns cross-origin request protection off entirely.
    ///
    /// Named loudly on purpose: without this check, the session cookie's
    /// `SameSite=Lax` no longer stops a state-changing request forged from a
    /// sibling subdomain (see the [module docs](crate::origin)) — onrush's CSRF
    /// tokens are the *only* remaining defense, not a second layer alongside
    /// this one. Only call this if you have a specific, understood reason CSRF
    /// tokens alone are enough for your app.
    #[must_use]
    pub fn dangerously_disable_origin_verification(mut self) -> Self {
        self.disabled = true;
        self
    }

    /// Whether [`OriginConfig::dangerously_disable_origin_verification`] was called.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// The trusted origins added with [`trust_origin`](Self::trust_origin).
    #[must_use]
    pub fn trusted_origins(&self) -> &[String] {
        &self.trusted_origins
    }
}

/// Verifies that a request is not a state-changing cross-origin request — see the
/// [module docs](crate::origin) for the full reasoning. Safe methods (`GET`,
/// `HEAD`, `OPTIONS`) always pass; an origin trusted via
/// [`OriginConfig::trust_origin`] always passes; a request with neither
/// `Sec-Fetch-Site` nor `Origin` always passes (non-browser client).
///
/// Exposed as a plain function for flows outside the [`origin_verification`]
/// layer and the pipelines — a hand-rolled route, a custom middleware stack, or
/// a WebSocket upgrade handler that wants the same check.
///
/// # Errors
///
/// Returns [`Error::Forbidden`] (renders `403`) when the request is a
/// state-changing cross-origin request.
pub fn verify_origin(
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    config: &OriginConfig,
) -> Result<(), Error> {
    // Safe methods must not change state, so they need no protection.
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }

    let (sec_fetch_site, origin, host) = signals(headers, uri);
    match rejection_cause(sec_fetch_site, origin, host, config) {
        None => Ok(()),
        Some(cause) => Err(Error::forbidden(rejection_message(
            cause,
            sec_fetch_site,
            origin,
            host,
        ))),
    }
}

/// The three signals [`allowed`] decides from, read off a request. Shared by
/// [`verify_origin`] and [`reject_cross_origin`] so there's exactly one place
/// that reads them.
fn signals<'a>(
    headers: &'a HeaderMap,
    uri: &'a Uri,
) -> (Option<&'a str>, Option<&'a str>, Option<&'a str>) {
    let sec_fetch_site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    // Requests reach axum in origin-form (just the path), so `uri.authority()` is
    // normally `None`; `Host` is the real source of truth for HTTP/1.1 and axum
    // synthesizes it from the `:authority` pseudo-header on HTTP/2. The
    // `uri.authority()` fallback only matters for a hand-built absolute-form
    // request (a test, a raw `tower::Service` caller).
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()));
    (sec_fetch_site, origin, host)
}

/// Which signal a cross-origin rejection failed on. Computed once, from the
/// already-extracted `Sec-Fetch-Site`/`Origin`/`Host` values, so
/// [`rejection_message`] and [`reject_cross_origin`]'s log line can never name
/// different causes for the same request — the same story as
/// [`middleware::CsrfFailureCause`](crate::middleware), which this mirrors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginRejectionCause {
    /// The browser sent `Sec-Fetch-Site`, and it was neither `same-origin` nor `none`.
    CrossSite,
    /// No usable `Sec-Fetch-Site`; the `Origin` header's host didn't match the
    /// request's own host.
    OriginMismatch,
    /// Neither signal gave a usable answer: an opaque `Origin: null`, or no
    /// request host could be determined.
    Undetermined,
}

impl std::fmt::Display for OriginRejectionCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            OriginRejectionCause::CrossSite => "cross_site",
            OriginRejectionCause::OriginMismatch => "origin_mismatch",
            OriginRejectionCause::Undetermined => "undetermined",
        })
    }
}

/// `None` when the request passes; `Some(cause)` naming which signal failed —
/// the same branches [`allowed`] itself decides on, minus the trusted-origin
/// case (which always passes).
fn rejection_cause(
    sec_fetch_site: Option<&str>,
    origin: Option<&str>,
    host: Option<&str>,
    config: &OriginConfig,
) -> Option<OriginRejectionCause> {
    if allowed(sec_fetch_site, origin, host, config) {
        None
    } else if sec_fetch_site.is_some() {
        Some(OriginRejectionCause::CrossSite)
    } else if origin.is_some() && host.is_some() {
        Some(OriginRejectionCause::OriginMismatch)
    } else {
        Some(OriginRejectionCause::Undetermined)
    }
}

/// The decision behind [`verify_origin`], over a request's already-safe-method-
/// filtered relevant parts. Split out so the branches are unit-testable without
/// building real headers.
fn allowed(
    sec_fetch_site: Option<&str>,
    origin: Option<&str>,
    host: Option<&str>,
    config: &OriginConfig,
) -> bool {
    // An explicitly trusted origin passes regardless of how the browser
    // classified the request.
    if origin.is_some_and(|origin| {
        config
            .trusted_origins()
            .iter()
            .any(|trusted| trusted.eq_ignore_ascii_case(origin))
    }) {
        return true;
    }
    // A modern browser declares how the request's initiator relates to its
    // target. `same-site` is rejected deliberately: a sibling subdomain must not
    // be able to forge a request just because it shares a registrable domain.
    if let Some(site) = sec_fetch_site {
        return matches!(site, "same-origin" | "none");
    }
    // Older browsers send only `Origin`; compare its host against the request's
    // own. `Origin: null` (an opaque origin — a sandboxed iframe, a `file://`
    // page) has no host and so never matches.
    if let Some(origin) = origin {
        if let Some(server) = &config.server_origin {
            return origin.eq_ignore_ascii_case(server);
        }
        if !origin.starts_with("http://") && !origin.starts_with("https://") {
            return false;
        }
        return origin_host(origin)
            .zip(host)
            .is_some_and(|(origin_host, host)| origin_host.eq_ignore_ascii_case(host));
    }
    // Neither header: not a browser, so no ambient cookie for a forged page to
    // ride along on — nothing here to protect against.
    true
}

/// Normalises a serialized origin for comparison: trims whitespace and trailing slashes,
/// lowercases, and drops the scheme's default port (`:80` for http, `:443` for https), so
/// `HTTPS://App.Example.com:443/` equals `https://app.example.com`. `None` for anything that
/// is not a bare `http(s)://authority` (a path, query, userinfo, another scheme, `null`).
fn normalize_origin(origin: &str) -> Option<String> {
    let lowered = origin.trim().trim_end_matches('/').to_ascii_lowercase();
    let (scheme, authority) = lowered.split_once("://")?;
    let default_port = match scheme {
        "http" => ":80",
        "https" => ":443",
        _ => return None,
    };
    if authority.is_empty() || authority.contains(['/', '?', '#', '@']) {
        return None;
    }
    let authority = authority.strip_suffix(default_port).unwrap_or(authority);
    Some(format!("{scheme}://{authority}"))
}

/// Whether a request's `Host` names the same authority as the configured `server_origin`
/// (`RUSH_HOST`): case-insensitive, with the scheme's default port optional on either side.
/// Used by the MCP transport's destination pin.
#[must_use]
pub fn host_matches_server_origin(host: &str, server_origin: &str) -> bool {
    let Some(server) = normalize_origin(server_origin) else {
        return false;
    };
    let scheme = server
        .split_once("://")
        .map_or("http", |(scheme, _)| scheme);
    normalize_origin(&format!("{scheme}://{host}")).is_some_and(|candidate| candidate == server)
}

/// Like [`host_matches_server_origin`], but for the MCP destination pin, which has always
/// accepted whatever `RUSH_HOST`/`PHX_HOST` forms parse as a URI authority: when the value is
/// not a bare `http(s)://authority` (`example.com`, `example.com:443`,
/// `https://example.com/app`), the authority is taken from it and compared to `Host`
/// case-insensitively and exactly (no default-port folding), as before. Never looser than that.
#[must_use]
pub fn host_matches_configured_host(host: &str, configured: &str) -> bool {
    if normalize_origin(configured).is_some() {
        return host_matches_server_origin(host, configured);
    }
    configured
        .trim()
        .parse::<axum::http::Uri>()
        .ok()
        .and_then(|uri| uri.authority().map(|a| a.as_str().to_owned()))
        .is_some_and(|authority| host.eq_ignore_ascii_case(&authority))
}

/// Whether a request `Host` names the configured server origin or a trusted origin; in
/// development, also any loopback alias (`localhost`, `127.0.0.1`, `[::1]`) on the same port.
fn host_is_ours(host: &str, server_origin: &str, trusted_origins: &[String], dev: bool) -> bool {
    if host_matches_server_origin(host, server_origin)
        || trusted_origins
            .iter()
            .any(|trusted| host_matches_server_origin(host, trusted))
    {
        return true;
    }
    if !dev {
        return false;
    }
    let (Some(server), Some(request)) = (
        normalize_origin(server_origin),
        normalize_origin(&format!(
            "{}://{host}",
            server_origin.split_once("://").map_or("http", |(s, _)| s)
        )),
    ) else {
        return false;
    };
    match (loopback_authority(&server), loopback_authority(&request)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// `Some(port)` (empty when none) when a normalised origin's host is a loopback name.
fn loopback_authority(origin: &str) -> Option<String> {
    let authority = origin.split_once("://")?.1;
    let (name, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (name, tail) = rest.split_once(']')?;
        (name, tail.strip_prefix(':').unwrap_or(""))
    } else {
        authority.split_once(':').unwrap_or((authority, ""))
    };
    matches!(name, "localhost" | "127.0.0.1" | "::1").then(|| port.to_owned())
}

/// The decision behind [`websocket_origin_allowed`], over already-extracted values so the
/// branches are unit-testable. `origin` is `None` when the header is absent; a present but
/// unreadable header is passed as `Some("")`, which never matches.
fn websocket_origin_decision(
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
    request_host: Option<&str>,
    server_origin: &str,
    trusted_origins: &[String],
    dev: bool,
) -> bool {
    // No `Origin` is a non-browser client: no ambient cookie to hijack (the per-frame CSRF
    // checks still gate mounting and publishing). Unchanged from the byte-for-byte check.
    let Some(origin) = origin else {
        return true;
    };
    // The browser vouches the page is same-origin with the host it connected to. That alone
    // is not enough: under DNS rebinding the attacker's own host is "same-origin" with
    // itself, so the connected `Host` must also be ours (or trusted).
    if sec_fetch_site == Some("same-origin")
        && request_host.is_some_and(|host| host_is_ours(host, server_origin, trusted_origins, dev))
    {
        return true;
    }
    let Some(origin) = normalize_origin(origin) else {
        return false;
    };
    if normalize_origin(server_origin).is_some_and(|server| server == origin) {
        return true;
    }
    // Chromium sends no `Sec-Fetch-*` on WebSocket handshakes, so in development the
    // loopback alias case is decided here: the page origin and the connected `Host` must both
    // be loopback names on the same scheme and port as `RUSH_HOST`.
    if dev
        && request_host.is_some_and(|host| host_is_ours(host, server_origin, trusted_origins, dev))
        && normalize_origin(server_origin).is_some_and(|server| {
            let scheme = |o: &str| o.split_once("://").map(|(s, _)| s.to_owned());
            scheme(&server) == scheme(&origin)
                && matches!(
                    (loopback_authority(&server), loopback_authority(&origin)),
                    (Some(a), Some(b)) if a == b
                )
        })
    {
        return true;
    }
    trusted_origins
        .iter()
        .any(|trusted| normalize_origin(trusted).is_some_and(|trusted| trusted == origin))
}

/// Whether a WebSocket upgrade's `Origin` is acceptable — shared by `onrush-live` and
/// `onrush-channels` so the sockets agree with the HTTP check. Passes when `Origin` is
/// absent (a non-browser client), the browser says `Sec-Fetch-Site: same-origin`, the origin
/// equals the app's configured host ([`AppState::host`], `RUSH_HOST`) after normalisation
/// (case, trailing slash, default ports), or it was trusted with
/// [`OriginConfig::trust_origin`]. A look-alike or sibling host (`www.` vs apex) is still
/// refused unless trusted. A rejection is logged with the origin received and the one
/// expected; `layer` names the caller in that line.
#[must_use]
pub fn websocket_origin_allowed(headers: &HeaderMap, state: &AppState, layer: &str) -> bool {
    let origin = headers
        .get(header::ORIGIN)
        .map(|value| value.to_str().unwrap_or_default());
    let sec_fetch_site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    let request_host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let trusted = state
        .get::<OriginConfig>()
        .map(|config| config.trusted_origins().to_vec())
        .unwrap_or_default();
    if websocket_origin_decision(
        origin,
        sec_fetch_site,
        request_host,
        state.host(),
        &trusted,
        state.is_dev(),
    ) {
        return true;
    }
    tracing::warn!(
        layer = %layer,
        origin = ?origin,
        host = ?request_host,
        expected = ?state.host(),
        "WebSocket upgrade rejected: Origin does not match RUSH_HOST (set RUSH_HOST to the \
         public origin users open, or trust another with OriginConfig::trust_origin)"
    );
    false
}

/// Extracts the `host[:port]` part of a serialized origin (`"https://host:port"`).
fn origin_host(origin: &str) -> Option<&str> {
    origin.split_once("://").map(|(_, host)| host)
}

/// The `403` body. Public (shown to the client either way — `Error::Forbidden` is
/// always public) but deliberately terse in production; development names the
/// exact signal that failed and how to fix a legitimate case, the same voice
/// [`middleware::csrf_failure_message`](crate::middleware) uses. Takes the
/// already-decided `cause` rather than re-deriving it, so this and
/// [`reject_cross_origin`]'s log line can't drift apart on *why* — see
/// [`rejection_cause`].
fn rejection_message(
    cause: OriginRejectionCause,
    sec_fetch_site: Option<&str>,
    origin: Option<&str>,
    host: Option<&str>,
) -> String {
    if !onrush_core::error::dev_mode() {
        return "cross-origin request rejected".to_string();
    }
    let detail = match cause {
        OriginRejectionCause::CrossSite => format!(
            "the browser's Sec-Fetch-Site header was \"{}\", not \"same-origin\" or \"none\"",
            sec_fetch_site.unwrap_or_default()
        ),
        OriginRejectionCause::OriginMismatch => format!(
            "the Origin header (\"{}\") does not match this request's host (\"{}\")",
            origin.unwrap_or_default(),
            host.unwrap_or_default()
        ),
        OriginRejectionCause::Undetermined => "the request's Origin header is \"null\" (an \
             opaque origin) or this request's own host could not be determined"
            .to_string(),
    };
    format!(
        "cross-origin request rejected: {detail}. If this is a legitimate cross-origin request, \
         trust its origin explicitly with `OriginConfig::trust_origin` — note that alone does \
         NOT satisfy CSRF, which `browser_pipeline` still enforces unconditionally, so this \
         only helps a caller that can supply its own equivalent proof (e.g. a webhook mounted \
         outside any pipeline, or an api_pipeline client that also sends a valid \
         X-CSRF-Token) — see the \"Cross-origin request protection\" section of the sessions \
         docs. [Development detail — in production this message is just \"cross-origin request \
         rejected\".]"
    )
}

/// Origin verification for the pipelines: the same decision as
/// [`verify_origin`], but also logs the cause before building the `403` —
/// the origin-check analogue of
/// [`middleware::csrf_reject`](crate::middleware), and #146's exact fix
/// applied to the check that runs just before CSRF and hits a cross-origin
/// request first. Without this, a production rejection here was as
/// undiagnosable as the CSRF one was: [`rejection_cause`] only ever ran for
/// the dev-only message, so a deployment's WARN-and-up logs never learned
/// why. `path` is the caller's already-decided path to log — pass
/// `middleware::request_log_path`'s result, never the raw path, for the same
/// reason CSRF's rejection does: a path segment can carry a secret. Never
/// logged: the query string or the raw `Origin`/`Host` values — the cause
/// name is enough. Returns `None` when the request passes.
///
/// Scoped to the pipelines on purpose — [`verify_origin`] and the standalone
/// [`origin_verification`] layer are unaffected, since neither is on the path
/// #146 was filed against.
pub(crate) fn reject_cross_origin(
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
    path: &str,
    config: &OriginConfig,
) -> Option<Response> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    let (sec_fetch_site, origin, host) = signals(headers, uri);
    let cause = rejection_cause(sec_fetch_site, origin, host, config)?;
    tracing::warn!(
        cause = %cause,
        method = %method,
        path = %path,
        "cross-origin request rejected"
    );
    Some(crate::middleware::kind_rejection(
        onrush_core::error::ErrorKind::Origin,
        "origin_rejected",
        rejection_message(cause, sec_fetch_site, origin, host),
    ))
}

/// A standalone layer applying [`verify_origin`] to every request, using the
/// [`OriginConfig`] `manage`d on [`AppState`] (or the all-defaults configuration
/// if none was). See the [module docs](crate::origin) — the pipelines already
/// apply this check internally; reach for this layer only for a route (or
/// sub-router) that doesn't go through either pipeline but still wants the
/// protection.
///
/// Wire it like any other onrush-web middleware:
///
/// ```no_run
/// # use onrush_web::prelude::*;
/// # use onrush_web::origin::origin_verification;
/// # fn wire(router: Router<AppState>, state: AppState) -> Router<AppState> {
/// router.layer(from_fn_with_state(state, origin_verification))
/// # }
/// ```
pub async fn origin_verification(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let config = state
        .get::<OriginConfig>()
        .cloned()
        .unwrap_or_default()
        .with_server_origin(state.host());
    if config.is_disabled() {
        return next.run(req).await;
    }
    match verify_origin(req.method(), req.headers(), req.uri(), &config) {
        Ok(()) => next.run(req).await,
        Err(err) => {
            debug_assert_eq!(err.status_code(), StatusCode::FORBIDDEN.as_u16());
            err.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(origin: Option<&str>, site: Option<&str>, server: &str, trusted: &[&str]) -> bool {
        let trusted: Vec<String> = trusted.iter().map(|t| (*t).to_owned()).collect();
        websocket_origin_decision(origin, site, None, server, &trusted, false)
    }

    fn ws_same(origin: &str, host: &str, server: &str, trusted: &[&str], dev: bool) -> bool {
        let trusted: Vec<String> = trusted.iter().map(|t| (*t).to_owned()).collect();
        websocket_origin_decision(
            Some(origin),
            Some("same-origin"),
            Some(host),
            server,
            &trusted,
            dev,
        )
    }

    #[test]
    fn dev_loopback_alias_without_sec_fetch_site_is_accepted() {
        let d = |origin: &str, host: &str, dev: bool| {
            websocket_origin_decision(
                Some(origin),
                None,
                Some(host),
                "http://localhost:4321",
                &[],
                dev,
            )
        };
        assert!(d("http://127.0.0.1:4321", "127.0.0.1:4321", true));
        assert!(d("http://[::1]:4321", "[::1]:4321", true));
        assert!(!d("http://127.0.0.1:4321", "127.0.0.1:4321", false));
        assert!(!d("http://127.0.0.1:9999", "127.0.0.1:9999", true));
        assert!(!d("http://127.0.0.1:4321", "evil.example:4321", true));
        assert!(!d("http://evil.example:4321", "127.0.0.1:4321", true));
        assert!(!d("https://127.0.0.1:4321", "127.0.0.1:4321", true));
    }

    #[test]
    fn websocket_origin_normalises_case_slash_and_default_ports() {
        let server = "https://app.example.com";
        assert!(ws(Some("https://app.example.com"), None, server, &[]));
        assert!(ws(Some("HTTPS://App.Example.com"), None, server, &[]));
        assert!(ws(Some("https://app.example.com:443"), None, server, &[]));
        assert!(ws(
            Some("https://app.example.com"),
            None,
            "https://App.Example.com/",
            &[]
        ));
        assert!(ws(
            Some("https://app.example.com"),
            None,
            "https://app.example.com:443/",
            &[]
        ));
        assert!(ws(
            Some("http://localhost:4321"),
            None,
            "http://localhost:4321/",
            &[]
        ));
    }

    #[test]
    fn websocket_origin_still_rejects_other_origins() {
        let server = "https://example.com";
        // www vs apex, look-alikes, other schemes and ports, opaque origins.
        assert!(!ws(Some("https://www.example.com"), None, server, &[]));
        assert!(!ws(Some("https://example.com.evil.com"), None, server, &[]));
        assert!(!ws(Some("http://example.com"), None, server, &[]));
        assert!(!ws(Some("https://example.com:8443"), None, server, &[]));
        assert!(!ws(Some("null"), None, server, &[]));
        assert!(!ws(Some(""), None, server, &[]));
        assert!(!ws(Some("https://example.com/path"), None, server, &[]));
        // 127.0.0.1 is not localhost.
        assert!(!ws(
            Some("http://127.0.0.1:4321"),
            None,
            "http://localhost:4321",
            &[]
        ));
        // Cross-site fetch metadata never helps.
        assert!(!ws(
            Some("https://evil.com"),
            Some("cross-site"),
            server,
            &[]
        ));
        assert!(!ws(
            Some("https://evil.com"),
            Some("same-site"),
            server,
            &[]
        ));
    }

    #[test]
    fn same_origin_fetch_metadata_needs_a_host_that_is_ours() {
        let server = "http://localhost:4321";
        // Our own host, any spelling.
        assert!(ws_same(
            "http://localhost:4321",
            "LOCALHOST:4321",
            server,
            &[],
            false
        ));
        // DNS rebinding: the attacker's host is "same-origin" with itself, but not ours.
        assert!(!ws_same(
            "http://attacker.example:4321",
            "attacker.example:4321",
            server,
            &[],
            false
        ));
        assert!(!ws_same(
            "http://attacker.example:4321",
            "attacker.example:4321",
            server,
            &[],
            true
        ));
        // www vs apex, even with fetch metadata, unless trusted.
        assert!(!ws_same(
            "https://www.example.com",
            "www.example.com",
            "https://example.com",
            &[],
            false
        ));
        assert!(ws_same(
            "https://www.example.com",
            "www.example.com",
            "https://example.com",
            &["https://www.example.com"],
            false
        ));
        // A missing Host never vouches.
        assert!(!websocket_origin_decision(
            Some("http://attacker.example"),
            Some("same-origin"),
            None,
            server,
            &[],
            true
        ));
        // Loopback aliases on the same port only in development.
        assert!(ws_same(
            "http://127.0.0.1:4321",
            "127.0.0.1:4321",
            server,
            &[],
            true
        ));
        assert!(ws_same(
            "http://[::1]:4321",
            "[::1]:4321",
            server,
            &[],
            true
        ));
        assert!(!ws_same(
            "http://127.0.0.1:4321",
            "127.0.0.1:4321",
            server,
            &[],
            false
        ));
        assert!(!ws_same(
            "http://127.0.0.1:9999",
            "127.0.0.1:9999",
            server,
            &[],
            true
        ));
    }

    #[test]
    fn websocket_origin_honours_trusted_origins() {
        assert!(ws(
            Some("https://www.example.com"),
            None,
            "https://example.com",
            &["https://WWW.example.com/"]
        ));
        assert!(!ws(
            Some("https://other.example.com"),
            None,
            "https://example.com",
            &["https://www.example.com"]
        ));
    }

    #[test]
    fn websocket_missing_origin_is_still_allowed_as_before() {
        assert!(ws(None, None, "https://example.com", &[]));
    }

    #[test]
    fn configured_host_keeps_authority_forms_working() {
        assert!(host_matches_configured_host("example.com", "example.com"));
        assert!(host_matches_configured_host("Example.com", "example.com"));
        assert!(host_matches_configured_host(
            "example.com:443",
            "example.com:443"
        ));
        assert!(!host_matches_configured_host(
            "example.com",
            "example.com:443"
        ));
        assert!(host_matches_configured_host(
            "example.com",
            "https://example.com/app"
        ));
        assert!(!host_matches_configured_host(
            "evil.com",
            "https://example.com/app"
        ));
        assert!(!host_matches_configured_host("evil.com", "example.com"));
        assert!(host_matches_configured_host(
            "example.com:443",
            "https://example.com"
        ));
        assert!(!host_matches_configured_host("example.com", "not a url"));
    }

    #[test]
    fn host_matches_server_origin_ignores_case_and_default_ports() {
        assert!(host_matches_server_origin(
            "example.com",
            "https://example.com"
        ));
        assert!(host_matches_server_origin(
            "Example.COM:443",
            "https://example.com/"
        ));
        assert!(host_matches_server_origin(
            "localhost:4321",
            "http://localhost:4321"
        ));
        assert!(host_matches_server_origin(
            "example.com",
            "http://example.com:80"
        ));
        assert!(!host_matches_server_origin(
            "www.example.com",
            "https://example.com"
        ));
        assert!(!host_matches_server_origin(
            "127.0.0.1:4321",
            "http://localhost:4321"
        ));
        assert!(!host_matches_server_origin(
            "example.com:8443",
            "https://example.com"
        ));
        assert!(!host_matches_server_origin("example.com", "not a url"));
    }

    fn no_trust() -> OriginConfig {
        OriginConfig::new()
    }

    fn post_allowed(
        sec_fetch_site: Option<&str>,
        origin: Option<&str>,
        host: Option<&str>,
    ) -> bool {
        allowed(sec_fetch_site, origin, host, &no_trust())
    }

    #[test]
    fn legacy_origin_uses_configured_scheme_and_authority() {
        let config = OriginConfig::new().with_server_origin("https://app.example");
        assert!(allowed(
            None,
            Some("https://app.example"),
            Some("app.example"),
            &config
        ));
        for origin in [
            "http://app.example",
            "ftp://app.example",
            "https://other.example",
        ] {
            assert!(!allowed(None, Some(origin), Some("app.example"), &config));
        }
    }

    #[test]
    fn safe_methods_pass_even_cross_site() {
        let config = no_trust();
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            let mut headers = HeaderMap::new();
            headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
            headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
            headers.insert(header::HOST, "app.example".parse().unwrap());
            assert!(
                verify_origin(&method, &headers, &Uri::from_static("/"), &config).is_ok(),
                "{method} should bypass the check"
            );
        }
    }

    #[test]
    fn same_origin_and_direct_navigation_pass() {
        assert!(post_allowed(Some("same-origin"), None, Some("app.example")));
        assert!(post_allowed(Some("none"), None, Some("app.example")));
    }

    #[test]
    fn same_site_and_cross_site_are_rejected() {
        // `same-site` is rejected deliberately: a sibling subdomain must not be
        // able to forge requests.
        assert!(!post_allowed(
            Some("same-site"),
            Some("https://evil.app.example"),
            Some("app.example"),
        ));
        assert!(!post_allowed(
            Some("cross-site"),
            Some("https://evil.example"),
            Some("app.example"),
        ));
    }

    #[test]
    fn trusted_origins_pass_even_cross_site() {
        let trusted = OriginConfig::new().trust_origin("https://accounts.example");
        assert!(allowed(
            Some("cross-site"),
            Some("https://accounts.example"),
            Some("app.example"),
            &trusted,
        ));
        // Trust is keyed on the `Origin` header; without one the request is
        // still classified by `Sec-Fetch-Site` alone.
        assert!(!allowed(
            Some("cross-site"),
            None,
            Some("app.example"),
            &trusted,
        ));
    }

    #[test]
    fn origin_fallback_compares_hosts() {
        assert!(post_allowed(
            None,
            Some("https://app.example"),
            Some("app.example")
        ));
        // Hosts are case-insensitive, and any explicit port must match.
        assert!(post_allowed(
            None,
            Some("https://App.Example:8443"),
            Some("app.example:8443"),
        ));
        assert!(!post_allowed(
            None,
            Some("https://evil.example"),
            Some("app.example")
        ));
        assert!(!post_allowed(
            None,
            Some("https://app.example:8443"),
            Some("app.example"),
        ));
    }

    #[test]
    fn opaque_origin_is_rejected() {
        assert!(!post_allowed(None, Some("null"), Some("app.example")));
    }

    #[test]
    fn origin_without_a_request_host_is_rejected() {
        assert!(!post_allowed(None, Some("https://app.example"), None));
    }

    #[test]
    fn neither_header_passes() {
        // Non-browser clients (curl, server-to-server) don't attach cookies
        // ambiently, so there's nothing to forge and nothing to protect.
        assert!(post_allowed(None, None, Some("app.example")));
        assert!(post_allowed(None, None, None));
    }

    #[test]
    fn config_disable_and_trust_are_readable() {
        let config = OriginConfig::new()
            .trust_origin("https://a.example")
            .trust_origin("https://b.example")
            .dangerously_disable_origin_verification();
        assert!(config.is_disabled());
        assert_eq!(
            config.trusted_origins(),
            &[
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn layer_rejects_cross_origin_post_with_403() {
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::post;
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use tower::ServiceExt;

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let app = axum::Router::new()
            .route("/", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                origin_verification,
            ))
            .with_state(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::HOST, "app.example")
                    .header("sec-fetch-site", "cross-site")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn layer_passes_same_origin_post() {
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::post;
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use tower::ServiceExt;

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        let app = axum::Router::new()
            .route("/", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                origin_verification,
            ))
            .with_state(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::HOST, "app.example")
                    .header("sec-fetch-site", "same-origin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dangerously_disabled_config_lets_everything_through() {
        use axum::body::Body;
        use axum::http::Request;
        use axum::routing::post;
        use onrush_core::Config;
        use onrush_orm::Repo;
        use onrush_pubsub::PubSub;
        use tower::ServiceExt;

        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new())
            .manage(OriginConfig::new().dangerously_disable_origin_verification());
        let app = axum::Router::new()
            .route("/", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                origin_verification,
            ))
            .with_state(state);

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .header(header::HOST, "app.example")
                    .header("sec-fetch-site", "cross-site")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
