//! Content-Security-Policy nonces.
//!
//! [`Onrush::serve`](crate::app::Onrush::serve) always mints a fresh, unpredictable
//! nonce for every request and threads it to two places that need to agree on the
//! *same* value: the response's `Content-Security-Policy` header, and the
//! live-client `<script>`/`<style>` tags the default layout renders (see
//! [`onrush_view::layout`]). Without a matching nonce, a `script-src`/`style-src`
//! policy strict enough to be worth having would also block onrush-live's own
//! inline client — which is exactly the "needs a live-client-script nonce story"
//! gap this module closes.
//!
//! Minting a nonce is unconditional and cheap (one CSPRNG call per request); it
//! costs nothing to apps that never look at it. **Sending a `Content-Security-Policy`
//! header is opt-in** — `manage` a [`CspPolicy`] to turn it on:
//!
//! ```no_run
//! # use onrush_web::prelude::*;
//! # use onrush_core::Config;
//! # use onrush_orm::Repo;
//! # async fn boot(config: Config, repo: Repo) {
//! let app = Onrush::new(config, repo).manage(CspPolicy::new(|nonce| {
//!     format!(
//!         "default-src 'self'; script-src 'self' 'nonce-{nonce}'; \
//!          style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'self'"
//!     )
//! }));
//! # }
//! ```
//!
//! **Why `style-src` is looser than `script-src` here.** With the default
//! [`Stylesheet::Builtin`](onrush_view::assets::Stylesheet::Builtin), the layout
//! emits rush's built-in CSS as a bare `<style>` tag carrying **no** nonce (only
//! the live client's own `<style>`/`<script>` are nonce-stamped). A nonce in
//! `style-src` makes the browser ignore `'unsafe-inline'` entirely, so
//! `style-src 'self' 'nonce-…'` would silently strip a default app's styling
//! while leaving `script-src` correctly locked down. Tighten `style-src` to
//! match `script-src` only once the app's CSS is nonce-able or allow-listed
//! some other way — a self-hosted sheet
//! (`Assets::stylesheet(Stylesheet::Href(…))`, a `<link>` covered by `'self'`),
//! or a precomputed `'sha256-…'` of the inline stylesheet's exact bytes.
//! `examples/blog` sets exactly this policy, for exactly this reason.
//!
//! With no `CspPolicy` managed, behavior is unchanged from before this module
//! existed: no `Content-Security-Policy` header is sent (matching
//! [`security_headers`](crate::middleware::security_headers)'s existing "a useful
//! CSP is app-specific, so it's left to the app to add" contract), and the layout
//! renders its `<script>`/`<style>` tags exactly as before, with no `nonce`
//! attribute.
//!
//! Even with a `CspPolicy` managed, the header is sent only on responses that
//! prove they actually embedded the nonce — see [`CspNonceApplied`].
//! `page_template` does this for you automatically; a cached
//! [`StaticPage`](crate::staticgen::StaticPage), a session-less
//! [`layout_template`](crate::response::layout_template) page, and the
//! framework's own built-in error page render with no nonce and correctly get no
//! header, exactly as if `CspPolicy` weren't installed for that response — a
//! `nonce-…` that doesn't match what's actually in the HTML would make the
//! browser block the very inline assets it exists to allow, which is worse than
//! sending no header at all.
//!
//! A handler that renders its own inline `<script>` (outside the default layout)
//! can read the same request's nonce with the `axum::Extension<CspNonce>`
//! extractor — no new extractor type is needed for that; [`CspNonce`] is a plain,
//! `Clone`, `Extension`-friendly struct. Insert [`CspNonceApplied`] on the
//! response to opt into the header the same way `page`/`page_template` do.
//!
//! This is deliberately *not* a full CSP builder: directives beyond `script-src`/
//! `style-src` (allow-listing an image CDN, a fonts host, htmx's own script
//! source…) are entirely app-specific, so [`CspPolicy`] hands you the nonce and
//! gets out of the way rather than guessing a "smart" default policy.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::state::AppState;

/// The current request's CSP nonce — inserted into request extensions by
/// [`Onrush::serve`](crate::app::Onrush::serve)'s nonce middleware. Read it in a
/// handler with `axum::Extension<CspNonce>`, or (for the default layout's own
/// inline assets) via [`Session::csp_nonce`](crate::session::Session::csp_nonce).
#[derive(Clone, Debug)]
pub struct CspNonce(pub String);

/// An app's `Content-Security-Policy`, built fresh per request from that request's
/// nonce. `manage` one on [`Onrush`](crate::app::Onrush) to have every response
/// that actually embedded the nonce — see [`CspNonceApplied`] — carry a
/// `Content-Security-Policy` header:
///
/// ```
/// # use onrush_web::csp::CspPolicy;
/// let policy = CspPolicy::new(|nonce| {
///     format!("script-src 'self' 'nonce-{nonce}'")
/// });
/// assert_eq!(policy.build("abc123"), "script-src 'self' 'nonce-abc123'");
/// ```
#[derive(Clone)]
pub struct CspPolicy {
    build: Arc<dyn Fn(&str) -> String + Send + Sync>,
}

impl CspPolicy {
    /// Build a policy from a closure mapping this request's nonce to the full
    /// header value. Called once per request (after the handler runs), so it's
    /// fine to `format!` a fresh string every time.
    pub fn new(build: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        CspPolicy {
            build: Arc::new(build),
        }
    }

    /// The header value for `nonce`.
    pub fn build(&self, nonce: &str) -> String {
        (self.build)(nonce)
    }
}

/// Marks a response as having actually embedded this request's CSP nonce —
/// [`page_template`](crate::response::page_template) inserts it whenever it renders
/// a `Some` nonce onto the layout. A handler that
/// renders its own inline nonce'd `<script>` (via the `axum::Extension<CspNonce>`
/// extractor, outside the default layout) should insert this too:
///
/// ```
/// # use axum::response::{IntoResponse, Response};
/// # use onrush_web::csp::{CspNonce, CspNonceApplied};
/// fn my_handler(nonce: axum::Extension<CspNonce>) -> Response {
///     let mut resp = format!(r#"<script nonce="{}">/* ... */</script>"#, nonce.0.0)
///         .into_response();
///     resp.extensions_mut().insert(CspNonceApplied);
///     resp
/// }
/// ```
///
/// See `csp_nonce_middleware` for why this gate exists.
#[derive(Clone, Copy, Debug)]
pub struct CspNonceApplied;

/// Mint this request's CSP nonce and stash it in request extensions. If the app
/// has `manage`d a [`CspPolicy`] **and** the response carries [`CspNonceApplied`],
/// stamp the built value onto the response's `Content-Security-Policy` header.
/// Wired into every request by [`Onrush::serve`](crate::app::Onrush::serve) — not
/// part of [`Onrush::harden`](crate::app::Onrush::harden), since it needs
/// [`AppState`] to look up an installed policy.
///
/// The [`CspNonceApplied`] gate matters: a `Content-Security-Policy` header whose
/// `nonce-…` doesn't match the nonce actually embedded in the response's HTML is
/// *worse* than no header at all — it makes the browser block the very inline
/// assets the header exists to allow. A cached [`StaticPage`](crate::staticgen::StaticPage),
/// a session-less [`layout_template`](crate::response::layout_template) page, and
/// the framework's own built-in error page all render onrush-live's inline
/// `<script>`/`<style>` (or their own inline `<style>`) with **no** nonce — either
/// because they're served from a cache too coarse to safely re-stamp per request,
/// or because they render outside a `Session`. Those responses simply don't get a
/// `Content-Security-Policy` header, exactly as if this module didn't exist; only
/// responses that prove they used the request's nonce get the header that
/// requires one.
///
/// A malformed policy string (one that isn't a valid header value — e.g. it
/// contains a bare newline) is dropped with a logged error rather than panicking
/// or 500ing an otherwise-fine response; [`CspPolicy::new`]'s `format!`-a-string
/// contract makes this exceedingly unlikely in practice; a nonce is always
/// URL-safe base64, so a hand-authored policy template is the only way to hit it.
pub(crate) async fn csp_nonce_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let nonce = crate::session::generate_token();
    req.extensions_mut().insert(CspNonce(nonce.clone()));

    let mut resp = next.run(req).await;

    if resp.extensions().get::<CspNonceApplied>().is_some()
        && let Some(policy) = state.get::<CspPolicy>()
    {
        let value = policy.build(&nonce);
        match HeaderValue::from_str(&value) {
            Ok(header_value) => {
                resp.headers_mut()
                    .insert(header::CONTENT_SECURITY_POLICY, header_value);
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "CspPolicy built a value that isn't a valid header — Content-Security-Policy \
                     was not sent for this response"
                );
            }
        }
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use onrush_core::Config;
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;
    use tower::ServiceExt;

    #[test]
    fn policy_build_applies_the_closure() {
        let policy = CspPolicy::new(|nonce| format!("script-src 'nonce-{nonce}'"));
        assert_eq!(policy.build("xyz"), "script-src 'nonce-xyz'");
    }

    #[test]
    fn csp_nonce_is_cloneable_and_carries_its_value() {
        let nonce = CspNonce("abc".to_string());
        let cloned = nonce.clone();
        assert_eq!(cloned.0, "abc");
    }

    async fn test_state() -> AppState {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        AppState::new(&Config::for_test(), repo, PubSub::new())
    }

    /// Echoes the nonce as the body, *without* marking the response
    /// [`CspNonceApplied`] — the "I didn't use it" case.
    async fn echo_nonce_unmarked(ext: axum::Extension<CspNonce>) -> String {
        ext.0.0
    }

    /// Echoes the nonce as the body and marks the response applied — the "I
    /// embedded it in my HTML" case `page`/`page_template` are in.
    async fn echo_nonce_marked(ext: axum::Extension<CspNonce>) -> Response {
        let mut resp = ext.0.0.into_response();
        resp.extensions_mut().insert(CspNonceApplied);
        resp
    }

    async fn body_string(resp: Response) -> String {
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn no_content_security_policy_header_without_a_managed_policy() {
        let state = test_state().await;
        let app = axum::Router::new()
            .route("/", get(echo_nonce_marked))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                csp_nonce_middleware,
            ))
            .with_state(state);
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(
            resp.headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .is_none()
        );
    }

    #[tokio::test]
    async fn no_header_when_a_policy_is_managed_but_the_response_never_marked_itself_applied() {
        // The regression this test pins: a `CspPolicy` alone must not be enough to
        // send the header — a response that never embedded the nonce (a cached
        // page, the built-in error page…) would otherwise get a
        // Content-Security-Policy that blocks its own unmarked inline assets.
        let state = test_state().await.manage(CspPolicy::new(|nonce| {
            format!("script-src 'self' 'nonce-{nonce}'")
        }));
        let app = axum::Router::new()
            .route("/", get(echo_nonce_unmarked))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                csp_nonce_middleware,
            ))
            .with_state(state);
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert!(
            resp.headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_managed_policy_stamps_the_header_with_the_same_nonce_the_extractor_sees() {
        let state = test_state().await.manage(CspPolicy::new(|nonce| {
            format!("script-src 'self' 'nonce-{nonce}'")
        }));
        let app = axum::Router::new()
            .route("/", get(echo_nonce_marked))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                csp_nonce_middleware,
            ))
            .with_state(state);
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let header_value = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let nonce_seen_by_handler = body_string(resp).await;
        assert_eq!(
            header_value,
            format!("script-src 'self' 'nonce-{nonce_seen_by_handler}'")
        );
    }

    #[tokio::test]
    async fn two_requests_get_two_different_nonces() {
        let state = test_state()
            .await
            .manage(CspPolicy::new(|nonce| nonce.to_string()));
        let app = axum::Router::new()
            .route("/", get(echo_nonce_marked))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                csp_nonce_middleware,
            ))
            .with_state(state);
        let mut nonces = Vec::new();
        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
                .await
                .unwrap();
            nonces.push(body_string(resp).await);
        }
        assert_ne!(nonces[0], nonces[1]);
    }
}
