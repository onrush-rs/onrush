//! [`RateLimit`] — a general, in-memory per-client request throttle.
//!
//! This is the request-level analogue of onrush-auth's login throttle: where that
//! one counts *failed logins* per identity, this one counts *requests* per client
//! within a fixed window and answers `429 Too Many Requests` once a client exceeds
//! its budget. Apply it as one layer in front of the routes you want to protect —
//! a whole API, or just the expensive endpoints — alongside the other middleware:
//!
//! ```no_run
//! # use std::time::Duration;
//! # use onrush_web::ratelimit::{RateLimit, rate_limit_layer};
//! # let router = axum::Router::<()>::new();
//! // 100 requests per minute per client.
//! let limiter = RateLimit::new(100, Duration::from_secs(60));
//! let router = router.layer(axum::middleware::from_fn_with_state(limiter, rate_limit_layer));
//! ```
//!
//! ## How a client is identified
//!
//! The throttle key is the client's IP address, resolved (in order) from:
//!
//! 1. the rightmost trusted entry of the `X-Forwarded-For` header — **only** when the limiter
//!    is told to trust it ([`RateLimit::trust_forwarded_for`]), because that header
//!    is client-supplied and trivially spoofed unless a trusted proxy sets it;
//! 2. axum's [`ConnectInfo<SocketAddr>`](axum::extract::ConnectInfo) — the real peer
//!    address, present when the server is run with
//!    [`into_make_service_with_connect_info`](axum::Router::into_make_service_with_connect_info);
//! 3. a single shared fallback key when neither is available, so a misconfigured
//!    deployment fails *closed* (everyone shares one bucket) rather than not limiting
//!    at all.
//!
//! ## Where the state lives
//!
//! Like [`StaticCache`](crate::staticgen::StaticCache), [`RateLimit`] is `Clone` (an
//! `Arc` inside) and **not** a global: build one where the app is wired and share
//! that handle, so each test gets fresh state and production gets exactly one.
//! Memory is bounded — the table holds at most `max_entries` keys (default
//! [`DEFAULT_MAX_ENTRIES`]); on overflow, expired buckets are evicted first, then the
//! oldest live one — so a client spraying spoofed source addresses can churn the
//! table but can't grow it without limit.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use onrush_core::error::{ErrorKind, PendingErrorPage};

/// If no cap is given, the request table holds at most this many client keys.
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;

/// One client's request tally inside the current fixed window.
struct Bucket {
    count: u32,
    window_started: Instant,
}

/// An in-memory, per-client request limiter (fixed window). See the
/// [module docs](self) for identification and wiring.
///
/// ```
/// use std::time::Duration;
/// use onrush_web::ratelimit::RateLimit;
///
/// let limiter = RateLimit::new(2, Duration::from_secs(60));
/// assert!(limiter.check("1.2.3.4").is_none());  // 1st — allowed
/// assert!(limiter.check("1.2.3.4").is_none());  // 2nd — allowed
/// assert!(limiter.check("1.2.3.4").is_some());  // 3rd — over the limit
/// // A different client has its own budget.
/// assert!(limiter.check("5.6.7.8").is_none());
/// ```
#[derive(Clone)]
pub struct RateLimit {
    inner: Arc<Mutex<HashMap<String, Bucket>>>,
    max_requests: u32,
    window: Duration,
    max_entries: usize,
    trust_forwarded_for: bool,
    trusted_proxy_hops: usize,
}

impl RateLimit {
    /// A limiter allowing `max_requests` per `window` per client, after which
    /// requests are rejected until the window that started at the client's first
    /// request passes. Holds at most [`DEFAULT_MAX_ENTRIES`] keys; tune with
    /// [`with_max_entries`](Self::with_max_entries).
    pub fn new(max_requests: u32, window: Duration) -> Self {
        RateLimit {
            inner: Arc::new(Mutex::new(HashMap::new())),
            // 0 would reject every request, including the first; clamp to 1.
            max_requests: max_requests.max(1),
            window,
            max_entries: DEFAULT_MAX_ENTRIES,
            trust_forwarded_for: false,
            trusted_proxy_hops: 1,
        }
    }

    /// Cap the request table at `max_entries` keys (minimum 1). On overflow, expired
    /// buckets are dropped first, then the oldest live bucket.
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self
    }

    /// Trust the `X-Forwarded-For` header for the client IP. Enable this **only**
    /// when a trusted proxy in front of the app rewrites the header — it's
    /// client-supplied and trivially spoofed otherwise, so an attacker could dodge
    /// the limit (or frame another client) by forging it. Off by default; the peer
    /// address from [`ConnectInfo`] is used instead.
    pub fn trust_forwarded_for(mut self, trust: bool) -> Self {
        self.trust_forwarded_for = trust;
        self
    }

    /// Trust a fixed number of proxy hops, counting addresses from the right.
    /// Only enable behind proxies that append the actual peer and cannot be bypassed.
    pub fn trusted_proxy_hops(mut self, hops: usize) -> Self {
        self.trust_forwarded_for = hops > 0;
        self.trusted_proxy_hops = hops.max(1);
        self
    }

    /// Count one request for `key` and report whether it's **over** the limit.
    ///
    /// Returns `None` when the request is allowed, or `Some(retry_after)` — the
    /// duration until the current window ends — when the client has exhausted its
    /// budget. A request arriving after the key's window has passed starts a fresh
    /// window (count = 1), which is also how the limit naturally lifts.
    pub fn check(&self, key: &str) -> Option<Duration> {
        let mut map = self.lock();
        if let Some(bucket) = map.get_mut(key) {
            let elapsed = bucket.window_started.elapsed();
            if elapsed > self.window {
                // The window expired: start a new one with this request.
                bucket.count = 1;
                bucket.window_started = Instant::now();
                return None;
            }
            if bucket.count >= self.max_requests {
                // Over budget for the remainder of the window.
                return Some(self.window.saturating_sub(elapsed));
            }
            bucket.count = bucket.count.saturating_add(1);
            return None;
        }
        // New key: enforce the cap before inserting.
        if map.len() >= self.max_entries {
            Self::evict(&mut map, self.window);
        }
        map.insert(
            key.to_string(),
            Bucket {
                count: 1,
                window_started: Instant::now(),
            },
        );
        None
    }

    /// How many client keys the table currently holds (for tests/observability).
    pub fn tracked_keys(&self) -> usize {
        self.lock().len()
    }

    /// Resolve the throttle key for a request, per the [module docs](self): a
    /// trusted `X-Forwarded-For` (if enabled), then the [`ConnectInfo`] peer, then a
    /// shared fallback so a request is never *un*limited.
    fn client_key(&self, req: &Request) -> String {
        if self.trust_forwarded_for {
            let mut values = req.headers().get_all("x-forwarded-for").iter();
            if let Some(value) = values.next()
                && values.next().is_none()
                && let Ok(value) = value.to_str()
                && value.len() <= 4096
                && let Some(address) = value.rsplit(',').nth(self.trusted_proxy_hops - 1)
                && let Ok(ip) = address.trim().parse::<IpAddr>()
            {
                return normalized_ip(ip);
            }
        }
        if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
            return normalized_ip(addr.ip());
        }
        // No peer info (e.g. served without `into_make_service_with_connect_info`):
        // fail closed onto one shared bucket rather than not limiting.
        "unknown".to_string()
    }

    /// Make room: drop every expired bucket; if nothing was expired, drop the oldest
    /// live bucket so the insert that follows never grows the table past the cap.
    fn evict(map: &mut HashMap<String, Bucket>, window: Duration) {
        let before = map.len();
        map.retain(|_, b| b.window_started.elapsed() <= window);
        if map.len() < before {
            return;
        }
        // Order on the stored instants themselves, not on `elapsed()` — see the
        // matching note in `cache::Cache::evict`. `elapsed()` samples the clock
        // once per entry as the iterator reaches it, so a preemption mid-iteration
        // longer than the gap between two buckets' start times inverts their
        // order and evicts the newer bucket. `window_started` is fixed at insert.
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, b)| b.window_started)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }

    /// Lock the table, recovering from a poisoned mutex — a panic elsewhere must not
    /// turn every route behind the limiter into a permanent 500.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Bucket>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for RateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimit")
            .field("max_requests", &self.max_requests)
            .field("window", &self.window)
            .field("max_entries", &self.max_entries)
            .field("trust_forwarded_for", &self.trust_forwarded_for)
            .field("tracked_keys", &self.tracked_keys())
            .finish()
    }
}

/// Server-derived client accounting key, installed by `rate_limit_layer`.
#[derive(Clone, Debug)]
pub struct ClientKey(pub String);

fn normalized_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return ip.to_string();
            }
            let mut bytes = ip.octets();
            bytes[8..].fill(0);
            format!("{}/64", Ipv6Addr::from(bytes))
        }
    }
}

/// Build a [`RateLimit`] allowing `max_requests` per `window` per client. Shortcut
/// for [`RateLimit::new`], named to read well at the call site:
///
/// ```no_run
/// # use std::time::Duration;
/// # use onrush_web::ratelimit::{rate_limit, RateLimit};
/// # let router = axum::Router::<()>::new();
/// let limiter = onrush_web::ratelimit::rate_limit(60, Duration::from_secs(60));
/// let router = router.layer(axum::middleware::from_fn_with_state(
///     limiter,
///     onrush_web::ratelimit::rate_limit_layer,
/// ));
/// ```
pub fn rate_limit(max_requests: u32, window: Duration) -> RateLimit {
    RateLimit::new(max_requests, window)
}

/// The throttle middleware. Wire it on with
/// `axum::middleware::from_fn_with_state(limiter, rate_limit_layer)`.
///
/// Allowed requests fall through to the handler untouched. A client over its budget
/// gets a `429 Too Many Requests` carrying a `Retry-After` header (seconds until the
/// window resets); the body is rendered like any other rush error — the styled HTML
/// page or a JSON envelope, negotiated by the surrounding pipeline from the request's
/// `Accept` header.
pub async fn rate_limit_layer(
    State(limiter): State<RateLimit>,
    mut req: Request,
    next: Next,
) -> Response {
    let key = limiter.client_key(&req);
    req.extensions_mut().insert(ClientKey(key.clone()));
    match limiter.check(&key) {
        None => next.run(req).await,
        Some(retry_after) => too_many_requests(retry_after),
    }
}

/// The key function of a [`KeyedRateLimit`].
type KeyFn = Arc<dyn Fn(&axum::http::HeaderMap) -> Option<String> + Send + Sync>;

/// A [`RateLimit`] that counts requests by a key of your own: the API token, the account, a
/// header. A request that has no such key falls back to the client address, so it is never
/// unlimited. Build it with [`RateLimit::keyed_by`]. Wire it with
/// `from_fn_with_state(keyed, keyed_rate_limit_layer)`.
#[derive(Clone)]
pub struct KeyedRateLimit {
    limiter: RateLimit,
    key: KeyFn,
}

impl std::fmt::Debug for KeyedRateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyedRateLimit")
            .field("limiter", &self.limiter)
            .finish_non_exhaustive()
    }
}

impl RateLimit {
    /// Count requests by `key(headers)` instead of by client address. `None` from `key` means
    /// the request has no key of its own: it is counted by address, as [`rate_limit_layer`]
    /// does. A key must not look like an address (prefix it: `"token:..."`).
    ///
    /// ```
    /// # use std::time::Duration;
    /// # use onrush_web::ratelimit::{RateLimit, bearer_token_key};
    /// // 600 requests per minute for each API token.
    /// let per_token = RateLimit::new(600, Duration::from_secs(60)).keyed_by(bearer_token_key);
    /// # let _ = per_token;
    /// ```
    pub fn keyed_by(
        self,
        key: impl Fn(&axum::http::HeaderMap) -> Option<String> + Send + Sync + 'static,
    ) -> KeyedRateLimit {
        KeyedRateLimit {
            limiter: self,
            key: Arc::new(key),
        }
    }
}

/// The key of a `Authorization: Bearer <token>` request: `token:` and a 128-bit fingerprint of
/// the token (SHA-256), so the table never holds a token. `None` without a bearer token. Use it
/// with [`RateLimit::keyed_by`].
pub fn bearer_token_key(headers: &axum::http::HeaderMap) -> Option<String> {
    use sha2::{Digest, Sha256};
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return None;
    }
    let digest = Sha256::digest(token.as_bytes());
    let mut key = String::from("token:");
    for byte in &digest[..16] {
        key.push_str(&format!("{byte:02x}"));
    }
    Some(key)
}

/// The throttle middleware of a [`KeyedRateLimit`]: [`rate_limit_layer`] with the key of your
/// choice. Over the budget, the answer is the same `429` with `Retry-After`.
pub async fn keyed_rate_limit_layer(
    State(keyed): State<KeyedRateLimit>,
    mut req: Request,
    next: Next,
) -> Response {
    let address = keyed.limiter.client_key(&req);
    let key = (keyed.key)(req.headers()).unwrap_or_else(|| address.clone());
    // `ClientKey` stays the client address: a login limiter that reads it must not count by a
    // header that the client chooses.
    req.extensions_mut().insert(ClientKey(address));
    match keyed.limiter.check(&key) {
        None => next.run(req).await,
        Some(retry_after) => too_many_requests(retry_after),
    }
}

/// Build the `429 Too Many Requests` response: a pending error page (the styled
/// HTML page, or a JSON envelope when the client prefers JSON, drawn by the
/// error-page renderer) plus a `Retry-After` header in whole seconds.
fn too_many_requests(retry_after: Duration) -> Response {
    // `secs.max(1)` so a sub-second remainder still tells the client to wait at
    // least one second rather than "0" (retry immediately, get rejected again).
    let secs = retry_after.as_secs().max(1);

    let mut response = crate::error::pending_response(
        PendingErrorPage::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorKind::TooManyRequests,
            "too_many_requests",
            "Too many requests. Please slow down.",
        )
        .retry_after(Duration::from_secs(secs)),
    );

    if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bearer_token_is_a_fingerprint_never_the_token() {
        let mut h = axum::http::HeaderMap::new();
        assert_eq!(bearer_token_key(&h), None);
        h.insert(
            header::AUTHORIZATION,
            "Bearer s3cret-token".parse().unwrap(),
        );
        let key = bearer_token_key(&h).unwrap();
        assert!(key.starts_with("token:") && key.len() == 6 + 32, "{key}");
        assert!(!key.contains("s3cret"));
        // The scheme is case-insensitive; another token is another key; Basic is no key.
        h.insert(
            header::AUTHORIZATION,
            "bearer s3cret-token".parse().unwrap(),
        );
        assert_eq!(bearer_token_key(&h).unwrap(), key);
        h.insert(header::AUTHORIZATION, "Bearer other".parse().unwrap());
        assert_ne!(bearer_token_key(&h).unwrap(), key);
        h.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer_token_key(&h), None);
        h.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(bearer_token_key(&h), None);
    }

    #[tokio::test]
    async fn too_many_requests_is_a_pending_429_with_retry_after() {
        let resp = too_many_requests(Duration::from_secs(3));
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers()[header::RETRY_AFTER], "3");
        let pending = resp.extensions().get::<PendingErrorPage>().unwrap();
        assert_eq!(pending.kind, ErrorKind::TooManyRequests);
        assert_eq!(pending.retry_after, Some(Duration::from_secs(3)));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("Too many requests. Please slow down."),
            "{body}"
        );
        assert!(!body.contains("bad request"), "{body}");
    }

    #[test]
    fn client_keys_group_ipv6_and_reject_arbitrary_forwarded_strings() {
        assert_eq!(
            normalized_ip("2001:db8:1:2::1".parse().unwrap()),
            normalized_ip("2001:db8:1:2::ffff".parse().unwrap())
        );
        assert_eq!(
            normalized_ip("::ffff:192.0.2.1".parse().unwrap()),
            "192.0.2.1"
        );
        let limiter = RateLimit::new(1, Duration::from_secs(60)).trust_forwarded_for(true);
        let mut req = get_request();
        req.headers_mut()
            .insert("x-forwarded-for", "forged, 192.0.2.1".parse().unwrap());
        assert_eq!(limiter.client_key(&req), "192.0.2.1");
        req.headers_mut()
            .insert("x-forwarded-for", "forged".parse().unwrap());
        assert_eq!(limiter.client_key(&req), "unknown");
    }

    #[test]
    fn allows_up_to_the_limit_then_rejects() {
        let limiter = RateLimit::new(3, Duration::from_secs(60));
        assert!(limiter.check("1.2.3.4").is_none());
        assert!(limiter.check("1.2.3.4").is_none());
        assert!(limiter.check("1.2.3.4").is_none());
        // 4th request is over the limit.
        let retry = limiter.check("1.2.3.4");
        assert!(retry.is_some());
        // …and reports a positive wait that fits inside the window.
        assert!(retry.unwrap() <= Duration::from_secs(60));
        // Another client is unaffected — per-key, not global.
        assert!(limiter.check("5.6.7.8").is_none());
    }

    #[test]
    fn window_resets_after_it_passes() {
        let limiter = RateLimit::new(1, Duration::from_millis(50));
        assert!(limiter.check("1.2.3.4").is_none());
        assert!(limiter.check("1.2.3.4").is_some()); // over the limit
        std::thread::sleep(Duration::from_millis(70));
        // The window passed: the next request starts a fresh window and is allowed.
        assert!(limiter.check("1.2.3.4").is_none());
    }

    #[test]
    fn zero_max_requests_is_clamped_to_one() {
        let limiter = RateLimit::new(0, Duration::from_secs(60));
        // A 0 limit must not reject the very first request.
        assert!(limiter.check("a").is_none());
        assert!(limiter.check("a").is_some());
    }

    #[test]
    fn capped_table_evicts_instead_of_growing() {
        let limiter = RateLimit::new(5, Duration::from_secs(60)).with_max_entries(3);
        for key in ["a", "b", "c", "d", "e"] {
            limiter.check(key);
        }
        // Nothing expired, so each overflow evicted the oldest live bucket.
        assert_eq!(limiter.tracked_keys(), 3);
        // Repeat requests on a tracked key don't grow the table.
        limiter.check("e");
        assert_eq!(limiter.tracked_keys(), 3);
    }

    #[test]
    fn eviction_prefers_expired_buckets() {
        let limiter = RateLimit::new(5, Duration::from_millis(10)).with_max_entries(2);
        limiter.check("old-1");
        limiter.check("old-2");
        std::thread::sleep(Duration::from_millis(25));
        // Both buckets have expired; the next insert sweeps them out.
        limiter.check("fresh");
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn clones_share_state() {
        let limiter = RateLimit::new(1, Duration::from_secs(60));
        let clone = limiter.clone();
        assert!(clone.check("a").is_none());
        // The original sees the clone's request: shared `Arc` state.
        assert!(limiter.check("a").is_some());
    }

    // ----- the middleware end to end, through a real router -----------------------

    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use tower::ServiceExt;

    fn app(limiter: RateLimit) -> axum::Router {
        axum::Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                limiter,
                rate_limit_layer,
            ))
    }

    fn get_request() -> Request<Body> {
        Request::builder().uri("/").body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn allows_under_the_limit_and_429s_over_it() {
        // Two requests allowed (no ConnectInfo → both share the "unknown" bucket).
        let limiter = RateLimit::new(2, Duration::from_secs(60));
        let app = app(limiter);

        for _ in 0..2 {
            let resp = app.clone().oneshot(get_request()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        // The third is rejected with 429 and a positive Retry-After.
        let resp = app.oneshot(get_request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry = resp
            .headers()
            .get(header::RETRY_AFTER)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(retry.parse::<u64>().unwrap() >= 1);
    }

    #[tokio::test]
    async fn each_token_has_its_own_budget_and_a_request_without_one_falls_back_to_the_address() {
        use tower::ServiceExt as _;
        let keyed = RateLimit::new(2, Duration::from_secs(60)).keyed_by(bearer_token_key);
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                keyed,
                keyed_rate_limit_layer,
            ));
        let with = |token: Option<&str>| {
            let mut req = Request::builder().uri("/");
            if let Some(t) = token {
                req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            req.body(Body::empty()).unwrap()
        };
        let status = |app: &axum::Router, token: Option<&'static str>| {
            let app = app.clone();
            let req = with(token);
            async move { app.oneshot(req).await.unwrap().status() }
        };
        for _ in 0..2 {
            assert_eq!(status(&app, Some("a")).await, StatusCode::OK);
        }
        // Token "a" is spent; token "b" is not.
        assert_eq!(status(&app, Some("a")).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(status(&app, Some("b")).await, StatusCode::OK);
        // No token: counted by address (here the shared fallback bucket), not unlimited.
        for _ in 0..2 {
            assert_eq!(status(&app, None).await, StatusCode::OK);
        }
        assert_eq!(status(&app, None).await, StatusCode::TOO_MANY_REQUESTS);
        // `ClientKey` (what the auth router's limits read) is still the address, never a key
        // that the client chooses with a header.
        let seen = axum::Router::new()
            .route(
                "/",
                axum::routing::get(
                    |axum::Extension(peer): axum::Extension<ClientKey>| async move { peer.0 },
                ),
            )
            .layer(axum::middleware::from_fn_with_state(
                RateLimit::new(100, Duration::from_secs(60)).keyed_by(bearer_token_key),
                keyed_rate_limit_layer,
            ));
        let resp = seen.oneshot(with(Some("c"))).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(!body.starts_with(b"token:"), "{body:?}");
        // The 429 of a token carries Retry-After.
        let resp = app.clone().oneshot(with(Some("a"))).await.unwrap();
        assert!(resp.headers().contains_key(header::RETRY_AFTER));
    }

    #[tokio::test]
    async fn window_resets_and_requests_flow_again() {
        let limiter = RateLimit::new(1, Duration::from_millis(50));
        let app = app(limiter);

        assert_eq!(
            app.clone().oneshot(get_request()).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone().oneshot(get_request()).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        // After the (tiny) window passes, the next request is allowed again.
        std::thread::sleep(Duration::from_millis(70));
        assert_eq!(
            app.oneshot(get_request()).await.unwrap().status(),
            StatusCode::OK
        );
    }
}
