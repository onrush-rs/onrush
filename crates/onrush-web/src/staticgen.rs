//! In-flight static page generation (ISR — Incremental Static Regeneration).
//!
//! Some pages are *defined* dynamically (routes, handlers, DB reads) but their
//! rendered output is effectively static between changes. rush can **render such a
//! page once on first visit, persist it as a static artifact, and serve that on
//! every subsequent hit** until it's invalidated — Next.js-style ISR, for a
//! server-rendered Rust app.
//!
//! ## How it works
//!
//! 1. A handler opts a response in by returning [`StaticPage`] — rendered
//!    anonymously (no `Session`), e.g.
//!    `Ok(StaticPage::new(Html(layout("About", None, markup))).ttl_secs(3600))`.
//! 2. The [`static_cache`] middleware, applied to those routes, serves a fresh
//!    cached copy if one exists; otherwise it runs the handler, stores the rendered
//!    bytes (in memory **and**, if configured, as a file under `public/`), and
//!    serves them. Responses carry `x-rush-cache: HIT|MISS`.
//! 3. Entries expire by TTL, and can be purged manually ([`StaticCache::purge`]) or
//!    reactively from a [`PubSub`] topic ([`StaticCache::watch_purges`]) — e.g. drop
//!    `/posts` whenever a `Post` is written.
//!
//! ## Public-page contract and budgets
//!
//! `StaticPage` explicitly promises URL-only public content, independent of
//! identity and request headers. Cookie/Authorization, locale, htmx, Accept and
//! unrecognized headers bypass BOTH lookup and storage. Session non-access is
//! not proof of public content. Private/no-store/no-cache, Vary (including `*`),
//! Set-Cookie and nonce-bearing CSP responses are never stored.
//!
//! Host and the complete query string are part of the key. Apply separate cache
//! instances per route group; parameters are never silently discarded. Default
//! retention is 1024 entries / 64 MiB including header/key bytes, with at most 32
//! concurrent cache-miss renders (overload returns 503). Oldest entries are
//! evicted and expired one-use entries are swept every second while active.
//!
//! Disk export uses SHA-256 filenames and one serial worker, with the same entry
//! and body-byte budget plus one temporary replacement file. Export/purge/expiry
//! are eventually reflected within a maintenance cycle; external servers MUST
//! enforce freshness themselves. Do not treat exported files as an authorization
//! boundary. Remove old human-readable exports when upgrading.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http_body::Body as _;

use onrush_pubsub::{PubSub, RecvError};

/// Maximum response size rush will buffer to cache (8 MiB).
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

/// The header set on cached responses: `HIT` (served from cache) or `MISS`
/// (rendered now and stored).
pub const CACHE_HEADER: &str = "x-rush-cache";

/// A directive stashed in a response's extensions to mark it cacheable. Only
/// responses carrying this (i.e. wrapped in [`StaticPage`]) are ever stored.
#[derive(Debug, Clone, Copy)]
struct CacheDirective {
    max_age: Duration,
}

/// Opt a response into static caching. Wrap whatever a handler would normally
/// return; the [`static_cache`] middleware will store and re-serve it.
///
/// ```ignore
/// // Render anonymously (no Session) so nothing per-user can be cached.
/// async fn about() -> Result<Response> {
///     Ok(StaticPage::new(Html(layout("About", None, "<h1>About</h1>")))
///         .ttl_secs(3600)
///         .into_response())
/// }
/// ```
pub struct StaticPage {
    inner: Response,
    max_age: Duration,
}

impl StaticPage {
    /// The default time-to-live for a static page (1 hour).
    pub const DEFAULT_TTL: Duration = Duration::from_secs(3600);

    /// Wrap a response, marking it cacheable with the default TTL.
    pub fn new(inner: impl IntoResponse) -> Self {
        StaticPage {
            inner: inner.into_response(),
            max_age: Self::DEFAULT_TTL,
        }
    }

    /// Set how long the cached copy stays fresh.
    pub fn max_age(mut self, ttl: Duration) -> Self {
        self.max_age = ttl;
        self
    }

    /// Set the TTL in seconds.
    pub fn ttl_secs(mut self, secs: u64) -> Self {
        self.max_age = Duration::from_secs(secs);
        self
    }
}

impl IntoResponse for StaticPage {
    fn into_response(self) -> Response {
        let mut response = self.inner;
        response.extensions_mut().insert(CacheDirective {
            max_age: self.max_age,
        });
        response
    }
}

struct Entry {
    bytes: axum::body::Bytes,
    /// The original response headers, sanitized (no `Set-Cookie`, hop-by-hop, or
    /// `Content-Length`), so a HIT replays things like `Content-Type`, `Vary`, and
    /// any security headers inner middleware added.
    headers: HeaderMap,
    stored_at: Instant,
    max_age: Duration,
    /// Strong validator over `bytes`, computed once at store time.
    etag: String,
}

impl Entry {
    /// Remaining freshness, or `None` if the entry has expired.
    fn remaining(&self) -> Option<Duration> {
        self.remaining_at(Instant::now())
    }

    fn remaining_at(&self, now: Instant) -> Option<Duration> {
        self.max_age
            .checked_sub(now.saturating_duration_since(self.stored_at))
    }
}

struct Inner {
    entries: Mutex<HashMap<String, Entry>>,
    dir: Option<PathBuf>,
    hits: AtomicU64,
    misses: AtomicU64,
    max_entries: usize,
    max_bytes: usize,
    flights: tokio::sync::Semaphore,
    maintenance_started: AtomicBool,
    changed: Arc<tokio::sync::Notify>,
}

/// A cheaply-cloneable handle to the static-page cache. Clone it into the
/// middleware layer and anywhere you need to purge.
#[derive(Clone)]
pub struct StaticCache {
    inner: Arc<Inner>,
}

impl StaticCache {
    /// A purely in-memory cache (nothing is written to disk).
    pub fn in_memory() -> Self {
        Self::new(None)
    }

    /// A cache that also writes each rendered page to `dir` (e.g. `"public"`), so a
    /// fronting nginx/CDN can serve the generated files directly.
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self::new(Some(dir.into()))
    }

    fn new(dir: Option<PathBuf>) -> Self {
        Self::bounded(dir, 1024, 64 * 1024 * 1024, 32)
    }

    /// Explicit retention and concurrent-miss budgets. Use a separate cache per
    /// route group when its retention/query policy differs. Query strings are
    /// preserved in full; this API never silently drops query parameters.
    pub fn bounded(
        dir: Option<PathBuf>,
        max_entries: usize,
        max_bytes: usize,
        concurrent_misses: usize,
    ) -> Self {
        StaticCache {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                dir,
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                max_entries: max_entries.max(1),
                max_bytes: max_bytes.max(1),
                flights: tokio::sync::Semaphore::new(concurrent_misses.max(1)),
                maintenance_started: AtomicBool::new(false),
                changed: Arc::new(tokio::sync::Notify::new()),
            }),
        }
    }

    /// Number of currently-stored entries (fresh or stale).
    pub fn len(&self) -> usize {
        let mut entries = self
            .inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, entry| entry.remaining().is_some());
        entries.len()
    }

    /// Bytes retained in response bodies, headers, keys, and validators.
    pub fn retained_bytes(&self) -> usize {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(key, entry)| entry_size(key, entry))
            .sum()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `(hits, misses)` since startup.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.inner.hits.load(Ordering::Relaxed),
            self.inner.misses.load(Ordering::Relaxed),
        )
    }

    /// Drop the cached copy of `key` (a request path like `/about`). Also removes
    /// the on-disk file if one was written.
    pub fn purge(&self, key: &str) {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|stored, _| {
                stored != key
                    && !stored
                        .strip_prefix(key)
                        .is_some_and(|rest| rest.starts_with('\n'))
            });
        self.remove_disk(key);
    }

    /// Drop every entry whose key starts with `prefix` (e.g. `/posts` clears
    /// `/posts` and `/posts/...`).
    pub fn purge_prefix(&self, prefix: &str) {
        let keys: Vec<String> = {
            let entries = self
                .inner
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect()
        };
        for key in keys {
            self.purge(&key);
        }
    }

    /// Drop everything.
    pub fn purge_all(&self) {
        let keys: Vec<String> = self
            .inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        for key in keys {
            self.purge(&key);
        }
    }

    /// Spawn a task that purges entries in response to messages on a [`PubSub`]
    /// topic: a message of `*` purges everything; `/posts*` purges that prefix;
    /// anything else purges that exact key. Lets a write elsewhere invalidate
    /// related static pages.
    pub fn watch_purges(&self, pubsub: &PubSub, topic: &str) {
        let cache = self.clone();
        let mut sub = pubsub.subscribe(topic);
        tokio::spawn(async move {
            loop {
                match sub.recv().await {
                    Ok(msg) => {
                        let key = String::from_utf8_lossy(&msg);
                        if key == "*" {
                            cache.purge_all();
                        } else if let Some(prefix) = key.strip_suffix('*') {
                            cache.purge_prefix(prefix);
                        } else {
                            cache.purge(&key);
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }

    /// Build a response from a fresh entry, or `None` if absent/stale. A stale entry
    /// is evicted on access (memory and disk), so the map can't grow without bound.
    /// The `Cache-Control: max-age` advertised reflects the *remaining* freshness,
    /// not the full TTL. If `req_headers` carries an `If-None-Match` that matches the
    /// entry's ETag, the response is a body-less 304 instead of a full 200 — the
    /// caller (browser or CDN) already has an identical copy.
    fn fresh_response(&self, key: &str, req_headers: &HeaderMap) -> Option<Response> {
        let mut entries = self
            .inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entries.get(key)?;
        match entry.remaining() {
            None => {
                // Expired — evict so we don't leak memory or serve stale.
                entries.remove(key);
                drop(entries);
                self.remove_disk(key);
                None
            }
            Some(remaining) => {
                let bytes = entry.bytes.clone();
                let mut headers = entry.headers.clone();
                let etag = entry.etag.clone();
                drop(entries);
                self.inner.hits.fetch_add(1, Ordering::Relaxed);
                headers.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_str(&format!("public, max-age={}", remaining.as_secs()))
                        .unwrap(),
                );
                headers.insert(
                    HeaderName::from_static(CACHE_HEADER),
                    HeaderValue::from_static("HIT"),
                );
                if let Ok(v) = HeaderValue::from_str(&etag) {
                    headers.insert(header::ETAG, v);
                }
                // Revalidation: a matching client validator gets a body-less 304 —
                // same headers (validator, freshness, HIT marker), no bytes.
                if crate::response::IfNoneMatch::from_headers(req_headers).matches(&etag) {
                    let mut response = Response::new(Body::empty());
                    *response.status_mut() = StatusCode::NOT_MODIFIED;
                    *response.headers_mut() = headers;
                    return Some(response);
                }
                let mut response = Response::new(Body::from(bytes));
                *response.headers_mut() = headers;
                Some(response)
            }
        }
    }

    /// Store a rendered page, computing its ETag once. Returns the (quoted) ETag so
    /// the caller (the middleware) can stamp it on the MISS response it's about to
    /// serve, without recomputing the hash.
    fn store(&self, key: &str, bytes: Vec<u8>, headers: HeaderMap, max_age: Duration) -> String {
        let etag = crate::response::etag_of(&bytes);
        let mut entries = self
            .inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.retain(|_, entry| entry.remaining().is_some());
        let entry = Entry {
            bytes: bytes.into(),
            headers,
            stored_at: Instant::now(),
            max_age,
            etag: etag.clone(),
        };
        let size = entry_size(key, &entry);
        entries.remove(key);
        if size <= self.inner.max_bytes {
            while entries.len() >= self.inner.max_entries
                || entries.iter().map(|(k, e)| entry_size(k, e)).sum::<usize>() + size
                    > self.inner.max_bytes
            {
                let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.stored_at)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                entries.remove(&oldest);
            }
            entries.insert(key.to_string(), entry);
        }
        drop(entries);
        self.inner.changed.notify_one();
        self.start_maintenance();
        etag
    }

    // One maintenance worker per cache, one blocking filesystem job at a time,
    // and no per-request disk queue. A weak handle prevents retaining an unused cache.
    fn start_maintenance(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.inner.maintenance_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        handle.spawn(async move {
            let mut exported = HashMap::<String, String>::new();
            loop {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let mut expires;
                let snapshot = {
                    let mut entries = inner
                        .entries
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // One clock reading for retain and wake: every retained entry
                    // bounds the sleep, so none can expire unseen and sit on disk.
                    expires = sweep(&mut entries, Instant::now());
                    inner.dir.as_ref().map(|dir| {
                        (
                            dir.clone(),
                            entries
                                .iter()
                                .map(|(key, entry)| {
                                    (disk_name(key), (entry.etag.clone(), entry.bytes.clone()))
                                })
                                .collect::<HashMap<_, _>>(),
                        )
                    })
                };
                let changed = inner.changed.clone();
                drop(inner);
                if let Some((dir, pages)) = snapshot {
                    let current: HashMap<_, _> = pages
                        .iter()
                        .map(|(key, (etag, _))| (key.clone(), etag.clone()))
                        .collect();
                    if current != exported {
                        let changed = pages
                            .into_iter()
                            .filter(|(key, (etag, _))| exported.get(key) != Some(etag))
                            .map(|(key, (_, bytes))| (key, bytes))
                            .collect();
                        let retained = current.keys().cloned().collect();
                        match tokio::task::spawn_blocking(move || sync_disk(&dir, changed, retained)).await {
                            Ok(Ok(())) => exported = current,
                            _ => {
                                // Keep failed work dirty. Retry at most once per second,
                                // even when the cache remains fresh for a long time.
                                expires = expires.min(Duration::from_secs(1));
                            }
                        }
                    }
                }
                tokio::select! { _ = changed.notified() => {}, _ = tokio::time::sleep(expires.max(Duration::from_millis(1))) => {} }
            }
        });
    }

    fn remove_disk(&self, _key: &str) {
        self.inner.changed.notify_one();
        self.start_maintenance();
    }
}

/// Drop entries expired at `now` and return how long the maintenance worker may
/// sleep: until the soonest retained entry expires, capped at 60 s. Uses a single
/// `now` so retention and the wake agree.
fn sweep(entries: &mut HashMap<String, Entry>, now: Instant) -> Duration {
    let mut soonest = Duration::from_secs(60);
    entries.retain(|_, entry| match entry.remaining_at(now) {
        Some(r) => {
            soonest = soonest.min(r);
            true
        }
        None => false,
    });
    soonest
}

/// Copy response headers safe to replay from cache: drop `Set-Cookie` (per-user),
/// `Content-Length` (recomputed when re-serving), our own cache header, and the
/// hop-by-hop headers that must not be forwarded.
fn cacheable_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src.iter() {
        let skip = matches!(
            name.as_str(),
            "set-cookie"
                | "content-length"
                | "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "proxy-authenticate"
                | "proxy-authorization"
                | CACHE_HEADER
        );
        if !skip {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// Collision-resistant, flat export names. The export directory is a cache
/// artifact, not a route mapping; a fronting server must implement freshness itself.
fn disk_name(key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{hex}.html")
}

fn entry_size(key: &str, entry: &Entry) -> usize {
    key.len()
        + entry.bytes.len()
        + entry.etag.len()
        + entry
            .headers
            .iter()
            .map(|(k, v)| k.as_str().len() + v.len())
            .sum::<usize>()
}

fn sync_disk(
    dir: &std::path::Path,
    pages: HashMap<String, axum::body::Bytes>,
    retained: std::collections::HashSet<String>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for file in std::fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name().to_string_lossy().into_owned();
        let owned = name
            .strip_suffix(".html")
            .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()));
        if owned && !retained.contains(&name) {
            match std::fs::remove_file(file.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    for (name, bytes) in pages {
        let path = dir.join(&name);
        let temp = dir.join(format!("{name}.tmp"));
        let result = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, &path));
        let _ = std::fs::remove_file(&temp);
        result?;
    }
    Ok(())
}

/// The cache key for a request: its path plus query string (so `?page=2` is a
/// distinct page).
fn request_key(req: &Request) -> String {
    let uri = req
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|u| &u.0)
        .unwrap_or(req.uri());
    let path = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());
    let authority = req.uri().authority().map(|a| a.as_str()).or_else(|| {
        req.headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
    });
    match authority {
        Some(host) => format!(
            "{path}\n{}://{}",
            req.uri().scheme_str().unwrap_or(""),
            host.to_ascii_lowercase()
        ),
        None => path.to_string(),
    }
}

/// Middleware that serves cached static pages and stores eligible ones. Apply it to
/// the routes whose handlers return [`StaticPage`]:
///
/// ```ignore
/// let cache = StaticCache::with_dir("public");
/// let router = Router::new()
///     .route("/about", get(about))
///     .layer(axum::middleware::from_fn_with_state(cache.clone(), static_cache));
/// ```
pub async fn static_cache(State(cache): State<StaticCache>, req: Request, next: Next) -> Response {
    // Only GET responses are ever cached.
    if req.method() != axum::http::Method::GET {
        return next.run(req).await;
    }

    // Shared entries may only serve the URL-only public-page contract. Bypass
    // authentication, cookies, locale, htmx and any other unrecognized request
    // header BEFORE lookup as well as before insertion.
    if req.headers().keys().any(|name| {
        !matches!(
            name.as_str(),
            "host"
                | "connection"
                | "accept-encoding"
                | "user-agent"
                | "if-none-match"
                | "if-modified-since"
                | "sec-fetch-dest"
                | "sec-fetch-mode"
                | "sec-fetch-site"
                | "sec-fetch-user"
                | "upgrade-insecure-requests"
                | "content-length"
        )
    }) {
        return next.run(req).await;
    }
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let host = hosts.next();
    if hosts.next().is_some() || host.is_some_and(|host| host.to_str().is_err()) {
        return next.run(req).await;
    }
    if let (Some(authority), Some(host)) = (req.uri().authority(), host)
        && !host
            .to_str()
            .is_ok_and(|host| host.eq_ignore_ascii_case(authority.as_str()))
    {
        return next.run(req).await;
    }
    cache.start_maintenance();
    let key = request_key(&req);
    if let Some(hit) = cache.fresh_response(&key, req.headers()) {
        return hit;
    }

    let had_cookie = req.headers().contains_key(header::COOKIE);
    let had_auth = req.headers().contains_key(header::AUTHORIZATION);
    // Captured before the request is consumed: RFC 9110 §13.1.2 says a server MUST
    // evaluate `If-None-Match` on a GET, and that includes a MISS — a client
    // revalidating an expired-but-unchanged page deserves a 304, not a full 200.
    let if_none_match = crate::response::IfNoneMatch::from_headers(req.headers());

    // No unbounded queue: saturated generation returns a retryable overload.
    let Ok(_permit) = cache.inner.flights.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let response = next.run(req).await;
    finish(&cache, key, response, had_cookie, had_auth, &if_none_match).await
}

/// Inspect a freshly-rendered response: if it's an eligible [`StaticPage`], store
/// it and tag it `MISS`; otherwise pass it through untouched. If the request's
/// `If-None-Match` matches the freshly-stored ETag, the stored page is answered
/// with a body-less `304` instead of the full `200`.
async fn finish(
    cache: &StaticCache,
    key: String,
    response: Response,
    had_cookie: bool,
    had_auth: bool,
    if_none_match: &crate::response::IfNoneMatch,
) -> Response {
    let Some(directive) = response.extensions().get::<CacheDirective>().copied() else {
        return response; // not opted in
    };

    let identified = had_auth || had_cookie;

    // Eligibility — any failure means "serve as-is, don't store":
    //  • only successful responses,
    //  • never a response that sets a cookie (would leak a session),
    //  • never populate from an identified request (see above).
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::SET_COOKIE)
        || identified
        || response.headers().contains_key(header::VARY)
        || response
            .headers()
            .contains_key(header::CONTENT_SECURITY_POLICY)
        || response
            .extensions()
            .get::<crate::csp::CspNonceApplied>()
            .is_some()
        || response
            .headers()
            .get_all(header::CACHE_CONTROL)
            .iter()
            .any(|value| {
                value.to_str().map_or(true, |value| {
                    value.split(',').any(|directive| {
                        matches!(
                            directive
                                .trim()
                                .split('=')
                                .next()
                                .unwrap_or("")
                                .to_ascii_lowercase()
                                .as_str(),
                            "private" | "no-store" | "no-cache"
                        )
                    })
                })
            })
    {
        return response;
    }

    // Decide cacheability *before* consuming the body, using its size hint, so an
    // oversized page is simply not cached (it's still served) rather than turned
    // into a 500. Unknown-size (streaming) bodies are skipped conservatively.
    match response.body().size_hint().upper() {
        Some(n) if n <= MAX_PAGE_BYTES as u64 => {}
        _ => return response,
    }

    let headers = cacheable_headers(response.headers());
    let (mut parts, body) = response.into_parts();
    let bytes = match to_bytes(body, MAX_PAGE_BYTES).await {
        Ok(b) => b.to_vec(),
        // Unreachable given the size-hint check above; never turn success into 500.
        Err(_) => return Response::from_parts(parts, Body::empty()),
    };

    let etag = cache.store(&key, bytes.clone(), headers, directive.max_age);

    parts
        .headers
        .insert(CACHE_HEADER, HeaderValue::from_static("MISS"));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        parts.headers.insert(header::ETAG, v);
    }
    // RFC 9110 MUST: evaluate the client's validator even though we just rendered.
    // The entry was still stored above (the render wasn't wasted); only the
    // transfer is elided. The marker stays `MISS` — honest about the render, and
    // the HIT-on-304 path keeps its own `HIT`, so the header always reports where
    // the response came from, with the status reporting what was sent.
    if if_none_match.matches(&etag) {
        parts.status = StatusCode::NOT_MODIFIED;
        return Response::from_parts(parts, Body::empty());
    }
    Response::from_parts(parts, Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn html_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        h
    }

    #[test]
    fn sweep_wake_is_bounded_by_every_retained_entry() {
        let ms = Duration::from_millis;
        let base = Instant::now();
        let entry = |age: u64, max_age: u64| Entry {
            bytes: axum::body::Bytes::new(),
            headers: HeaderMap::new(),
            stored_at: base + ms(age),
            max_age: ms(max_age),
            etag: String::new(),
        };
        let mut entries = HashMap::new();
        entries.insert("a".to_string(), entry(0, 300));
        entries.insert("b".to_string(), entry(0, 5));
        entries.insert("c".to_string(), entry(0, 90));
        entries.insert("gone".to_string(), entry(0, 1));
        // At t=2ms: "gone" expired, soonest retained is "b" with 3ms left.
        assert_eq!(sweep(&mut entries, base + ms(2)), ms(3));
        assert_eq!(entries.len(), 3);
        // Every retained entry has remaining >= wake at the same instant.
        let now = base + ms(2);
        assert!(
            entries
                .values()
                .all(|e| e.remaining_at(now).unwrap() >= ms(3))
        );
        // Empty: idle interval.
        entries.clear();
        assert_eq!(sweep(&mut entries, now), Duration::from_secs(60));
    }

    #[tokio::test]
    async fn failed_disk_exports_remain_dirty_and_retry() {
        let dir =
            std::env::temp_dir().join(format!("onrush-static-retry-{}", uuid::Uuid::new_v4()));
        // A file at the export-directory path forces create_dir_all to fail.
        std::fs::write(&dir, b"blocked").unwrap();
        let cache = StaticCache::with_dir(&dir);
        cache.store(
            "/retry",
            b"retry".to_vec(),
            html_headers(),
            Duration::from_secs(30),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::remove_file(&dir).unwrap();
        let file = dir.join(disk_name("/retry"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"retry");
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_disk_export_is_not_rewritten_and_purge_removes_it() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!(
            "onrush-static-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let cache = StaticCache::with_dir(&dir);
        cache.store(
            "/stable",
            b"stable".to_vec(),
            html_headers(),
            Duration::from_secs(30),
        );
        let file = dir.join(disk_name("/stable"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let inode = std::fs::metadata(&file).unwrap().ino();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(std::fs::metadata(&file).unwrap().ino(), inode);
        cache.purge("/stable");
        tokio::time::timeout(Duration::from_secs(5), async {
            while file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nested_mount_keys_use_original_uri() {
        let mut req = Request::builder().uri("/page").body(Body::empty()).unwrap();
        req.extensions_mut().insert(axum::extract::OriginalUri(
            "/alpha/page?v=1".parse().unwrap(),
        ));
        assert_eq!(request_key(&req), "/alpha/page?v=1");
        req.extensions_mut().insert(axum::extract::OriginalUri(
            "/beta/page?v=1".parse().unwrap(),
        ));
        assert_eq!(request_key(&req), "/beta/page?v=1");
    }

    #[test]
    fn disk_names_are_safe() {
        assert_eq!(disk_name("/").len(), 69);
        assert_ne!(disk_name("/x?y=1"), disk_name("/x_y_1"));
        assert!(!disk_name("/../etc/passwd").contains('/'));
    }

    #[test]
    fn cacheable_headers_drop_unsafe_ones() {
        let mut src = HeaderMap::new();
        src.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        src.insert(header::VARY, HeaderValue::from_static("Accept"));
        src.insert(header::SET_COOKIE, HeaderValue::from_static("sid=1"));
        src.insert(header::CONTENT_LENGTH, HeaderValue::from_static("10"));
        let out = cacheable_headers(&src);
        assert!(out.contains_key(header::CONTENT_TYPE));
        assert!(out.contains_key(header::VARY)); // security/operational headers kept
        assert!(!out.contains_key(header::SET_COOKIE)); // per-user dropped
        assert!(!out.contains_key(header::CONTENT_LENGTH)); // recomputed on serve
    }

    #[test]
    fn purge_prefix_clears_matching() {
        let cache = StaticCache::in_memory();
        cache.store(
            "/posts",
            b"a".to_vec(),
            html_headers(),
            Duration::from_secs(60),
        );
        cache.store(
            "/posts/1",
            b"b".to_vec(),
            html_headers(),
            Duration::from_secs(60),
        );
        cache.store(
            "/about",
            b"c".to_vec(),
            html_headers(),
            Duration::from_secs(60),
        );
        assert_eq!(cache.len(), 3);
        cache.purge_prefix("/posts");
        assert_eq!(cache.len(), 1);
        assert!(cache.fresh_response("/about", &HeaderMap::new()).is_some());
    }

    #[test]
    fn stale_entries_are_evicted_on_access() {
        let cache = StaticCache::in_memory();
        cache.store(
            "/x",
            b"old".to_vec(),
            html_headers(),
            Duration::from_millis(0),
        );
        assert_eq!(cache.len(), 0);
        // max_age 0 → immediately stale; maintenance and inspection reclaim it.
        assert!(cache.fresh_response("/x", &HeaderMap::new()).is_none());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn hit_advertises_remaining_ttl_and_replays_headers() {
        let cache = StaticCache::in_memory();
        let mut headers = html_headers();
        headers.insert(header::VARY, HeaderValue::from_static("Accept"));
        cache.store("/p", b"x".to_vec(), headers, Duration::from_secs(3600));
        let resp = cache.fresh_response("/p", &HeaderMap::new()).unwrap();
        assert_eq!(resp.headers().get(CACHE_HEADER).unwrap(), "HIT");
        assert!(resp.headers().get(header::VARY).is_some()); // replayed
        let cc = resp
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cc.starts_with("public, max-age="));
    }

    #[test]
    fn hit_serves_304_when_etag_matches() {
        let cache = StaticCache::in_memory();
        let etag = cache.store(
            "/p",
            b"page".to_vec(),
            html_headers(),
            Duration::from_secs(3600),
        );
        assert!(etag.starts_with('"'));

        // No validator: 200 with the ETag attached.
        let full = cache.fresh_response("/p", &HeaderMap::new()).unwrap();
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(
            full.headers().get(header::ETAG).unwrap().to_str().unwrap(),
            etag
        );

        // Matching validator: body-less 304, still tagged HIT with Cache-Control.
        let mut req = HeaderMap::new();
        req.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let not_modified = cache.fresh_response("/p", &req).unwrap();
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_modified.headers().get(CACHE_HEADER).unwrap(), "HIT");
        assert!(not_modified.headers().get(header::CACHE_CONTROL).is_some());
        assert!(not_modified.headers().get(header::ETAG).is_some());

        // Non-matching validator: full 200.
        let mut req = HeaderMap::new();
        req.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"nope\""));
        let full = cache.fresh_response("/p", &req).unwrap();
        assert_eq!(full.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn static_pages_revalidate_with_304_end_to_end() {
        use axum::routing::get;
        use std::sync::atomic::AtomicU32;
        use tower::ServiceExt;

        let renders = Arc::new(AtomicU32::new(0));
        let cache = StaticCache::in_memory();
        let r = renders.clone();
        let app = axum::Router::new()
            .route(
                "/about",
                get(move || {
                    let r = r.clone();
                    async move {
                        r.fetch_add(1, Ordering::SeqCst);
                        StaticPage::new(crate::response::Html("hi")).into_response()
                    }
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                cache.clone(),
                static_cache,
            ));

        let first = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.headers().get(CACHE_HEADER).unwrap(), "MISS");
        let etag = first.headers().get(header::ETAG).unwrap().clone();

        let revalidated = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/about")
                    .header(header::IF_NONE_MATCH, etag.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated.headers().get(CACHE_HEADER).unwrap(), "HIT");
        let body = to_bytes(revalidated.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());
        assert_eq!(renders.load(Ordering::SeqCst), 1); // never re-rendered

        let plain = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(plain.status(), StatusCode::OK);
        assert_eq!(plain.headers().get(CACHE_HEADER).unwrap(), "HIT");

        // Purge → the next plain GET re-renders: 200 MISS with a fresh body.
        cache.purge("/about");
        let after_purge = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_purge.status(), StatusCode::OK);
        assert_eq!(after_purge.headers().get(CACHE_HEADER).unwrap(), "MISS");
        assert_eq!(renders.load(Ordering::SeqCst), 2); // re-rendered
        let body = to_bytes(after_purge.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"hi");

        // No fresh entry (purge and expiry converge on this path) + a matching
        // validator: the page is re-rendered and stored, but the unchanged bytes
        // hash to the same ETag, so the client gets a body-less 304 — tagged MISS
        // because the render really happened; only the transfer was elided.
        cache.purge("/about");
        let revalidated_miss = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/about")
                    .header(header::IF_NONE_MATCH, etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revalidated_miss.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            revalidated_miss.headers().get(CACHE_HEADER).unwrap(),
            "MISS"
        );
        assert!(revalidated_miss.headers().get(header::ETAG).is_some());
        assert_eq!(renders.load(Ordering::SeqCst), 3); // rendered (a real miss)…
        let body = to_bytes(revalidated_miss.into_body(), 1024).await.unwrap();
        assert!(body.is_empty()); // …but no bytes re-sent

        // The 304 path still *stored* the entry: the next plain GET is a HIT.
        let stored = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stored.status(), StatusCode::OK);
        assert_eq!(stored.headers().get(CACHE_HEADER).unwrap(), "HIT");
        assert_eq!(renders.load(Ordering::SeqCst), 3); // served from cache
    }
}
