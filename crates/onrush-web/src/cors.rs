//! CORS: who, from another origin, may call this app's endpoints.
//!
//! This is rush's thin, secure-by-default wrapper over
//! [`tower_http::cors::CorsLayer`]. A browser refuses to let a page on
//! `https://app.example` read a response from `https://api.other` unless that
//! response carries the right `Access-Control-Allow-*` headers; this layer adds
//! them, and answers the preflight `OPTIONS` request, for the origins you allow.
//!
//! Two ways to wire it on, mirroring how the rest of the crate is configured —
//! by code or by environment:
//!
//! * [`cors_layer`] — build the layer from an explicit allow-list (the values you
//!   pass), e.g. `router.layer(cors_layer(["https://app.example"]))`. A list
//!   containing the single entry `*` means "any origin".
//! * [`Cors::from_env`] — read [`RUSH_CORS_ALLOWED_ORIGINS`](Cors::ENV) (a
//!   comma-separated list, `*` for any) and build the layer from that, so the
//!   allow-list is config, not code: `router.layer(Cors::from_env().layer())`.
//!
//! ## Secure defaults
//!
//! * No origins → the layer allows *none* (the safe default: a missing config
//!   doesn't silently open the API to the whole web).
//! * `*` (any origin) is honored, but **credentials are never enabled alongside a
//!   wildcard** — the combination is forbidden by the Fetch spec and browsers
//!   reject it, so rush keeps `Access-Control-Allow-Credentials` off whenever the
//!   allow-list is `*`. Credentials are enabled only for an explicit allow-list.
//! * The safe methods and a small set of common request headers are allowed, and a
//!   modest `max-age` lets browsers cache the preflight.
//!
//! Like [`security_headers`](crate::middleware::security_headers), apply it as one
//! layer — typically app-wide, outside the pipeline — and forget about it.

use std::time::Duration;

use axum::http::{HeaderName, HeaderValue, Method, header};
use tower_http::cors::{AllowOrigin, CorsLayer};

/// How long (in seconds) a browser may cache a preflight result before asking
/// again. Ten minutes is conservative — long enough to spare the round-trip on a
/// busy client, short enough that an allow-list change takes effect promptly.
const PREFLIGHT_MAX_AGE_SECS: u64 = 600;

/// The request headers rush allows cross-origin by default: the ones a JSON or
/// form client, including rush's own CSRF flow, actually sends. Apps that need more
/// can build a `CorsLayer` directly and `.allow_headers(...)`.
fn default_allowed_headers() -> Vec<HeaderName> {
    vec![
        header::ACCEPT,
        header::CONTENT_TYPE,
        header::AUTHORIZATION,
        // The key of a retried write (`crate::idempotency`).
        HeaderName::from_static(crate::idempotency::HEADER),
    ]
}

/// CORS configuration, read from the environment. The analogue of
/// [`security_headers`](crate::middleware::security_headers) for cross-origin
/// access: build it once and apply [`layer`](Self::layer) to your router.
///
/// ```
/// use onrush_web::Cors;
///
/// // Usually: read the allow-list from the environment and apply it.
/// let layer = Cors::from_env().layer();
/// # let _ = layer;
/// ```
#[derive(Clone, Debug, Default)]
pub struct Cors {
    /// The allowed origins. Empty means "allow none"; a single `*` means "any".
    origins: Vec<String>,
}

impl Cors {
    /// The environment variable read by [`from_env`](Self::from_env): a
    /// comma-separated list of allowed origins (`*` for any). Unset or empty means
    /// no cross-origin requests are allowed.
    pub const ENV: &'static str = "RUSH_CORS_ALLOWED_ORIGINS";

    /// Build a config from an explicit allow-list. A list containing the single
    /// entry `*` means "any origin". Entries are trimmed; blanks are dropped.
    pub fn new<I, S>(origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let origins = origins
            .into_iter()
            .map(Into::into)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Cors { origins }
    }

    /// Read the allow-list from [`RUSH_CORS_ALLOWED_ORIGINS`](Self::ENV)
    /// (comma-separated, `*` for any). Unset or empty yields an allow-none config.
    pub fn from_env() -> Self {
        match std::env::var(Self::ENV) {
            Ok(value) => Self::new(value.split(',')),
            Err(_) => Cors::default(),
        }
    }

    /// Whether the allow-list is the wildcard `*` (any origin). A `*` mixed with
    /// explicit origins is treated as `*` — the broader of the two wins, and a
    /// wildcard can't be combined with specific origins in one header anyway.
    fn is_wildcard(&self) -> bool {
        self.origins.iter().any(|o| o == "*")
    }

    /// Build the [`CorsLayer`] for this config. With no origins the layer allows
    /// none; with `*` it allows any (but never with credentials — see the
    /// [module docs](self)); otherwise it allows exactly the listed origins and
    /// enables credentials, so cookie-authenticated cross-origin calls work.
    pub fn layer(&self) -> CorsLayer {
        let base = base_layer();

        if self.origins.is_empty() {
            // No config → allow no origin. (The default `CorsLayer` already allows
            // none, but being explicit documents the secure default.)
            return base.allow_origin(AllowOrigin::list(std::iter::empty::<HeaderValue>()));
        }

        if self.is_wildcard() {
            // Wildcard: any origin, but credentials MUST stay off (the spec forbids
            // `*` + credentials, and browsers reject the pair).
            return base.allow_origin(AllowOrigin::any());
        }

        // An explicit allow-list: only these origins, and — since they're named —
        // credentials are safe to allow, so cookie-authed cross-origin calls work.
        let values: Vec<HeaderValue> = self
            .origins
            .iter()
            .filter_map(|o| HeaderValue::from_str(o).ok())
            .collect();
        base.allow_origin(AllowOrigin::list(values))
            .allow_credentials(true)
    }
}

/// Build a CORS layer from an explicit allow-list, the by-code counterpart to
/// [`Cors::from_env`]. A list containing the single entry `*` means "any origin"
/// (without credentials — see the [module docs](self)).
///
/// ```
/// use onrush_web::cors_layer;
/// let layer = cors_layer(["https://app.example", "https://admin.example"]);
/// # let _ = layer;
/// ```
pub fn cors_layer<I, S>(origins: I) -> CorsLayer
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    Cors::new(origins).layer()
}

/// The shared part of every rush CORS layer: the allowed methods, request headers,
/// and preflight cache duration. Only the origin policy differs between configs.
fn base_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(default_allowed_headers())
        // A cross-origin script reads these only when they are exposed (`crate::idempotency`).
        .expose_headers([
            HeaderName::from_static(crate::idempotency::REPLAYED_HEADER),
            HeaderName::from_static(crate::idempotency::OMITTED_HEADER),
        ])
        .max_age(Duration::from_secs(PREFLIGHT_MAX_AGE_SECS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    fn app(cors: CorsLayer) -> axum::Router {
        axum::Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(cors)
    }

    #[test]
    fn new_trims_and_drops_blanks() {
        let cors = Cors::new([" https://a.example ", "", "  ", "https://b.example"]);
        assert_eq!(cors.origins, ["https://a.example", "https://b.example"]);
    }

    #[test]
    fn wildcard_is_detected() {
        assert!(Cors::new(["*"]).is_wildcard());
        assert!(!Cors::new(["https://a.example"]).is_wildcard());
    }

    #[tokio::test]
    async fn allowed_origin_gets_allow_origin_header() {
        let resp = app(cors_layer(["https://a.example"]))
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ORIGIN, "https://a.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://a.example"
        );
        // An explicit allow-list also opts into credentials.
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .unwrap(),
            "true"
        );
    }

    #[tokio::test]
    async fn idempotency_headers_cross_origin() {
        let preflight = app(cors_layer(["https://a.example"]))
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/")
                    .header(header::ORIGIN, "https://a.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "idempotency-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let allowed = preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(allowed.contains("idempotency-key"), "{allowed}");
        let resp = app(cors_layer(["https://a.example"]))
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ORIGIN, "https://a.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let exposed = resp
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(exposed.contains("idempotent-replayed"), "{exposed}");
        assert!(exposed.contains("idempotent-response-omitted"), "{exposed}");
    }

    #[tokio::test]
    async fn preflight_options_is_answered_with_methods_and_headers() {
        let resp = app(cors_layer(["https://a.example"]))
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/")
                    .header(header::ORIGIN, "https://a.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // tower-http short-circuits the preflight (the route's handler never runs).
        let allow_methods = resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(allow_methods.contains("POST"));
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://a.example"
        );
        assert!(resp.headers().get(header::ACCESS_CONTROL_MAX_AGE).is_some());
    }

    #[tokio::test]
    async fn wildcard_allows_any_origin_without_credentials() {
        let resp = app(cors_layer(["*"]))
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ORIGIN, "https://anything.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        // The spec forbids `*` + credentials; rush never sets the credentials header
        // for a wildcard allow-list.
        assert!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .is_none()
        );
    }

    #[tokio::test]
    async fn disallowed_origin_gets_no_allow_origin_header() {
        // An origin not on the list is simply not reflected — the browser then
        // blocks the cross-origin read.
        let resp = app(cors_layer(["https://a.example"]))
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
    }

    #[tokio::test]
    async fn empty_allow_list_allows_no_origin() {
        let resp = app(Cors::default().layer())
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::ORIGIN, "https://a.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
    }
}
