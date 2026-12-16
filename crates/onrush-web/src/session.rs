//! Signed, cookie-backed sessions and flash messages.
//!
//! rush sessions are **stateless and tamper-evident**: the data lives in the
//! client's cookie, but it's signed with HMAC-SHA256 keyed by the app's
//! `secret_key_base`. A client can read the cookie but cannot forge or modify it
//! without the secret, and rush rejects any cookie whose signature doesn't verify.
//!
//! [`Session`] is a cheap handle you mutate from handlers (`session.put(...)`,
//! `session.flash(...)`); the [`middleware`](crate::middleware) writes the updated,
//! re-signed cookie on the way out — but only if something actually changed.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use onrush_core::AnyId;
/// Length-aware constant-time byte comparison, to avoid leaking secrets through
/// timing when comparing MACs and CSRF tokens.
///
/// Re-exported at `pub(crate)` (rather than imported privately) so [`crate::cookie`]
/// can verify a signed `CookieStore<T>` cookie's MAC the same way — see that module's
/// docs. The implementation itself lives in
/// [`onrush_core::crypto`](onrush_core::crypto::constant_time_eq), which is where every
/// signing layer in the framework gets it, so there is one comparison to audit.
pub(crate) use onrush_core::crypto::constant_time_eq;
use onrush_core::crypto::now_secs;

type HmacSha256 = Hmac<Sha256>;

/// The session cookie name used in **development** and **test** — unprefixed, so it
/// works over the plain HTTP `cargo run` serves on localhost (and the in-memory
/// `TestClient`, which never negotiates real TLS either). See [`cookie_name`] and the
/// "HTTPS and Secure cookies" section of the sessions docs for why production uses a
/// different name rather than just toggling `Secure` on this one.
pub const COOKIE_NAME: &str = "_rush_session";

/// The session cookie name used in **production**: [`COOKIE_NAME`] with the `__Host-`
/// prefix, a browser-enforced guarantee (RFC 6265bis) that a cookie under this name
/// can only have been set by a `Secure` response, scoped to `Path=/`, with no
/// `Domain` attribute — the browser pipeline's cookie-writing logic (`finalize`,
/// in `middleware`, private) sets exactly those attributes whenever it issues
/// this name, so the promise holds. Concretely, that rules out a
/// cookie planted by a network attacker who downgraded the connection to plain HTTP,
/// and a cookie shadowed by a sibling subdomain (which could set `Domain=example.com`
/// but never pass the no-`Domain` check `__Host-` requires).
pub const COOKIE_NAME_PROD: &str = "__Host-_rush_session";

/// The session cookie name for the given mode: [`COOKIE_NAME`] normally,
/// [`COOKIE_NAME_PROD`] when `hardened` is `true`.
///
/// Call with [`AppState::hardened_cookies`](crate::state::AppState::hardened_cookies)
/// (`true` only in [`Environment::Production`](onrush_core::Environment::Production)) —
/// the flag deliberately doubles as *both* the cookie-name switch and the `Secure`
/// flag switch (see `middleware::finalize`), so the two attributes that must agree
/// for `__Host-` to be honest (the name and `Secure`) can never drift apart from a
/// forgotten second `if`. This is the whole reason the name changes instead of the
/// framework trying to *detect* HTTPS at runtime (a reverse proxy terminating TLS in
/// front of a plain-HTTP backend makes that detection unreliable, and getting it
/// wrong the unsafe direction — sending `__Host-`/`Secure` over what the server
/// thinks is HTTP — would silently stop the cookie round-tripping at all).
pub fn cookie_name(hardened: bool) -> &'static str {
    if hardened {
        COOKIE_NAME_PROD
    } else {
        COOKIE_NAME
    }
}

/// The session key under which the authenticated user's id is stored. Canonical here (the
/// session's home) so the auth layer and the [`Actor`](onrush_core::Actor) resolver in
/// [`authz`](crate::authz) agree on one key rather than each hard-coding the string.
pub const USER_ID_KEY: &str = "_rush_user_id";

/// Default session lifetime (14 days). The signed cookie carries an expiry; a cookie
/// past it is rejected even though its signature is valid, so a leaked cookie can't be
/// replayed forever.
pub const DEFAULT_TTL_SECS: u64 = 14 * 24 * 60 * 60;

/// Internal keys the session reserves for itself.
const FLASH_PREFIX: &str = "_flash:";
const CSRF_KEY: &str = "_csrf";

/// A mutable, signed session. Cloning shares the same underlying data (it's an
/// `Arc`), so the handle you mutate in a handler is the one the middleware reads
/// back when persisting.
#[derive(Clone)]
pub struct Session {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    data: BTreeMap<String, String>,
    dirty: bool,
    /// Whether a handler has read or written the session. Loading/verifying a cookie
    /// does **not** set this — only handler-facing accessors do — so the framework can
    /// tell when a response was rendered without consulting any per-user state. The
    /// static-page cache uses that to safely cache a public page even for a request
    /// that happened to carry a session cookie (see `staticgen`).
    accessed: bool,
    /// Whether a pipeline (`browser_pipeline`/`api_pipeline`) manages this session —
    /// i.e. something will actually write changes back to a cookie. A write to an
    /// *untracked* session is a silent no-op from the user's point of view, so in
    /// development it triggers a loud diagnostic (see [`Session::put`]).
    tracked: bool,
    /// This request's CSP nonce, if [`Onrush::serve`](crate::app::Onrush::serve)'s
    /// nonce middleware minted one — **never** persisted to the cookie. Unlike the
    /// CSRF token (stable for the session's lifetime, verified against future
    /// submissions), a CSP nonce must be fresh every response; storing it in `data`
    /// would leak a stale, reusable nonce into the signed cookie and defeat the
    /// point.
    csp_nonce: Option<String>,
    /// Whether htmx sent this request (`HX-Request: true`), recorded by the
    /// pipeline. Like `csp_nonce`, a per-request fact that must never reach the
    /// cookie — it describes *this* request, and a persisted copy would make
    /// every later request look like an htmx one.
    htmx: bool,
    /// Whether htmx asked for a whole document (a boosted navigation, a history
    /// restore, or `HX-Request-Type: full`). Per-request, never persisted.
    whole_document: bool,
    /// The app's current signing secret, handed over by the pipeline so
    /// [`Session::sign_domain`] can mint stateless tokens during rendering. Like
    /// `csp_nonce`, per-request and **never** persisted or exposed.
    signing_secret: Option<String>,
    /// The app's configured external origin (`RUSH_HOST`), handed over by the pipeline so
    /// `form_open(..)` can tell an absolute action on the app's own origin (keeps the CSRF
    /// token) from one on another site (drops it). Per-request, never persisted.
    app_origin: Option<String>,
    /// The name of the app time zone, handed over by the pipeline so the `local_time` and
    /// `local_date` filters know it. Per-request, never persisted.
    time_zone: Option<String>,
    // Negotiated for this request only. Never persisted in the session cookie.
    locale: Option<onrush_view::minijinja::Value>,
}

impl Session {
    /// An empty session.
    pub fn empty() -> Self {
        Session {
            inner: Arc::new(Mutex::new(Inner {
                data: BTreeMap::new(),
                dirty: false,
                accessed: false,
                tracked: false,
                csp_nonce: None,
                htmx: false,
                whole_document: false,
                signing_secret: None,
                app_origin: None,
                time_zone: None,
                locale: None,
            })),
        }
    }

    fn from_data(data: BTreeMap<String, String>) -> Self {
        Session {
            inner: Arc::new(Mutex::new(Inner {
                data,
                dirty: false,
                accessed: false,
                tracked: false,
                csp_nonce: None,
                htmx: false,
                whole_document: false,
                signing_secret: None,
                app_origin: None,
                time_zone: None,
                locale: None,
            })),
        }
    }

    /// Whether htmx sent this request (`HX-Request: true`), as recorded by the
    /// pipeline.
    ///
    /// This is the same signal as the [`HxRequest`](crate::htmx::HxRequest)
    /// extractor, carried on the session so the response helpers that already
    /// take a `&Session` can adapt without a signature change —
    /// [`redirect_with_flash`](crate::response::redirect_with_flash) issuing an
    /// `HX-Redirect`, and [`page_template`](crate::response::page_template)
    /// picking a fragment. Reach for the extractor when a handler wants the flag
    /// directly.
    ///
    /// Always `false` outside a pipeline (and in tests, unless the crate-internal
    /// `set_htmx` was called), so helpers degrade to their plain non-htmx
    /// behavior rather than guessing.
    pub fn is_htmx(&self) -> bool {
        self.lock().htmx
    }

    /// Whether htmx sent this request *and* wants only a piece of the page back:
    /// [`is_htmx`](Self::is_htmx) minus boosted navigations, history restores and
    /// `HX-Request-Type: full` requests, which swap the whole `<body>` and so need
    /// the layout. [`page_template`](crate::response::page_template) keys its
    /// fragment convention on this.
    pub fn wants_fragment(&self) -> bool {
        let inner = self.lock();
        inner.htmx && !inner.whole_document
    }

    /// Record that htmx asked for a whole document. Called by the pipeline next
    /// to [`set_htmx`](Self::set_htmx); never persisted.
    pub(crate) fn set_whole_document(&self, whole: bool) {
        self.lock().whole_document = whole;
    }

    /// Record that htmx sent this request. Called by the pipeline right after
    /// loading, mirroring [`set_csp_nonce`](Self::set_csp_nonce) — never routed
    /// through [`put`](Self::put), so it never reaches `data` or the cookie.
    pub(crate) fn set_htmx(&self, htmx: bool) {
        self.lock().htmx = htmx;
    }

    /// Record the app's configured external origin (`RUSH_HOST`). Called by the pipeline
    /// next to [`set_signing_secret`](Self::set_signing_secret); never persisted.
    pub(crate) fn set_app_origin(&self, origin: &str) {
        self.lock().app_origin = Some(origin.to_string());
    }

    pub(crate) fn set_locale(&self, locale: &crate::error::ErrorLocale) {
        self.lock().locale = Some(locale.language_context());
    }

    pub(crate) fn language_context(&self) -> onrush_view::minijinja::Value {
        self.lock()
            .locale
            .clone()
            .unwrap_or_else(|| onrush_view::minijinja::context! {})
    }

    /// Record the name of the app time zone (`RUSH_TIME_ZONE`). Called by the pipeline.
    pub(crate) fn set_app_time_zone(&self, name: &str) {
        self.lock().time_zone = Some(name.to_string());
    }

    /// The name of the app time zone, as recorded by the pipeline. `None` outside one.
    pub(crate) fn app_time_zone(&self) -> Option<String> {
        self.lock().time_zone.clone()
    }

    /// The app's configured external origin, as recorded by the pipeline. `None` outside one.
    pub(crate) fn app_origin(&self) -> Option<String> {
        self.lock().app_origin.clone()
    }

    /// Record the app's signing secret. Called by the pipeline right after loading;
    /// never routed through [`put`](Self::put), so it never reaches the cookie.
    /// Public so tests of render helpers that mint tokens (`live_container`) can
    /// stand in for the pipeline.
    pub fn set_signing_secret(&self, secret: &str) {
        self.lock().signing_secret = Some(secret.to_string());
    }

    /// Domain-separated HMAC (see [`sign_domain`]) of `payload` under the app's
    /// current signing secret, for tokens minted while rendering a response — e.g.
    /// `onrush-live`'s per-mount params signature. `None` outside a pipeline (no
    /// secret is available); callers fall back to session-stored state. Verify with
    /// [`verify_domain`] against [`AppState::secrets`](crate::state::AppState::secrets).
    pub fn sign_domain(&self, domain: &str, payload: &str) -> Option<String> {
        let secret = self.lock().signing_secret.clone()?;
        Some(sign_domain(&secret, domain, payload))
    }

    /// Mark this session as managed by a pipeline (its changes will be persisted to
    /// the cookie). Called by `browser_pipeline`/`api_pipeline` right after loading.
    pub(crate) fn mark_tracked(&self) {
        self.lock().tracked = true;
    }

    /// In development, warn (once per process) when a handler writes to a session
    /// no pipeline manages: the write succeeds in memory but no `Set-Cookie` will
    /// ever be sent, so flash/login data silently evaporates — the classic
    /// "I forgot the browser_pipeline layer" failure (H4).
    fn warn_if_untracked_write(&self) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !onrush_core::error::dev_mode() || self.lock().tracked {
            return;
        }
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "session write on a session no pipeline manages — the change will NOT be \
                 persisted to a cookie, so flash messages, logins, and CSRF tokens will \
                 silently vanish after this request. Route the request through the browser \
                 pipeline: PolicyRouter::browser(router, app.state().clone()) \
                 (this warning is shown once, in development only)"
            );
        }
    }

    /// Lock the inner state, **recovering** from a poisoned mutex rather than panicking.
    /// A panic while another request held the lock would otherwise poison it and turn
    /// every subsequent session access into a panic (a cascading outage); the session
    /// data is a plain map, so continuing with it is safe.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Read a value from the session. Counts as an access (see `Inner::accessed`).
    pub fn get(&self, key: &str) -> Option<String> {
        let mut inner = self.lock();
        inner.accessed = true;
        inner.data.get(key).cloned()
    }

    /// Store a value, marking the session dirty so it gets re-persisted.
    ///
    /// In development, writing to a session that no pipeline manages logs a warning
    /// — without `browser_pipeline`/`api_pipeline` on the route, nothing writes the
    /// change back to a cookie and it silently vanishes.
    pub fn put(&self, key: impl Into<String>, value: impl Into<String>) {
        self.warn_if_untracked_write();
        let mut inner = self.lock();
        inner.accessed = true;
        inner.data.insert(key.into(), value.into());
        inner.dirty = true;
    }

    /// Store the authenticated user's id under [`USER_ID_KEY`], as [`AnyId`]'s `Display`: decimal
    /// for an `i64` user (byte-identical to what earlier versions wrote) and the canonical
    /// lowercase hyphenated form for a `Uuid` user. [`user_any_id`](Self::user_any_id) is the
    /// one reader; going through the pair keeps the two directions on one codec.
    pub fn put_user_id(&self, id: impl Into<AnyId>) {
        self.put(USER_ID_KEY, id.into().to_string());
    }

    /// The user id stored under [`USER_ID_KEY`], parsed with [`AnyId`]'s `FromStr`: an integer
    /// exactly as before, or a uuid **only** in canonical lowercase hyphenated form. Anything
    /// else (simple, braced, urn or uppercase uuid text, garbage) is `None`, so a user never has
    /// two spellings.
    pub fn user_any_id(&self) -> Option<AnyId> {
        self.get(USER_ID_KEY)?.parse().ok()
    }

    /// The authenticated user's id as the key type `K` (`i64`, `Uuid` or an app newtype), or
    /// `None` when the session is anonymous **or** names a user of another kind than `K`.
    ///
    /// The kind check is the point: a stale `"42"` cookie reaching an app whose users are
    /// uuid-keyed (or a uuid cookie from another app on localhost) is not that app's user, so it
    /// reads as no user at all rather than as something else. Use
    /// [`user_any_id`](Self::user_any_id) to see the id whatever its kind, and
    /// [`is_logged_in`](Self::is_logged_in) for a presence check.
    pub fn current_user_id_as<K: onrush_core::RecordId>(&self) -> Option<K> {
        K::try_from(self.user_any_id()?).ok()
    }

    /// Whether the session names a user of any kind (a presence check that works for `i64` and
    /// `Uuid` apps alike). It does not load the user, check a revocation version or check that
    /// the id belongs to your user model; for that use `onrush_auth::current_user`.
    pub fn is_logged_in(&self) -> bool {
        self.user_any_id().is_some()
    }

    /// Remove a value.
    pub fn delete(&self, key: &str) {
        let mut inner = self.lock();
        inner.accessed = true;
        if inner.data.remove(key).is_some() {
            inner.dirty = true;
        }
    }

    /// Empty the session entirely (e.g. on logout).
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.accessed = true;
        if !inner.data.is_empty() {
            inner.data.clear();
            inner.dirty = true;
        }
    }

    /// Drop all existing session state and start fresh. Call this when the trust level
    /// changes — e.g. on **login** — so any data planted in a pre-auth session can't
    /// carry over (defense against session fixation). Always marks the session dirty so a
    /// new cookie (with a new expiry) is issued.
    pub fn cycle(&self) {
        let mut inner = self.lock();
        inner.accessed = true;
        inner.data.clear();
        inner.dirty = true;
    }

    /// Queue a flash message of `kind` to be shown on the next rendered page, then
    /// cleared. This is how you say "Post created!" after a redirect.
    ///
    /// `kind` accepts the typed [`Flash`] variants (preferred — they match the
    /// kinds the default layout styles) as well as plain strings for custom kinds:
    ///
    /// ```
    /// # use onrush_web::session::{Flash, Session};
    /// let session = Session::empty();
    /// session.flash(Flash::Success, "Post created!");
    /// session.flash("info", "still works"); // &str keeps working
    /// ```
    pub fn flash(&self, kind: impl Into<FlashKind>, message: impl Into<String>) {
        self.put(
            format!("{FLASH_PREFIX}{}", kind.into().as_str()),
            message.into(),
        );
    }

    /// Take (read and remove) the first flash message, if any. The layout calls
    /// this so a flash survives exactly one render.
    pub fn take_flash(&self) -> Option<(String, String)> {
        let mut inner = self.lock();
        inner.accessed = true;
        let key = inner
            .data
            .keys()
            .find(|k| k.starts_with(FLASH_PREFIX))
            .cloned()?;
        let message = inner.data.remove(&key)?;
        inner.dirty = true;
        let kind = key.strip_prefix(FLASH_PREFIX).unwrap_or("info").to_string();
        Some((kind, message))
    }

    /// The first flash message without removing it.
    pub(crate) fn peek_flash(&self) -> Option<(String, String)> {
        let inner = self.lock();
        let (key, message) = inner
            .data
            .iter()
            .find(|(k, _)| k.starts_with(FLASH_PREFIX))?;
        let kind = key.strip_prefix(FLASH_PREFIX).unwrap_or("info").to_string();
        Some((kind, message.clone()))
    }

    /// The session's CSRF token, generating and storing one on first access.
    pub fn csrf_token(&self) -> String {
        if let Some(tok) = self.get(CSRF_KEY) {
            return tok;
        }
        let tok = generate_token();
        self.put(CSRF_KEY, tok.clone());
        tok
    }

    /// The session's CSRF token if it already holds one. Unlike
    /// [`csrf_token`](Self::csrf_token) it never generates one. A test client reads the token
    /// from a verified session cookie with it.
    pub fn csrf_token_if_set(&self) -> Option<String> {
        self.get(CSRF_KEY)
    }

    /// Verify a submitted CSRF token against the session's, in constant time.
    pub fn verify_csrf(&self, submitted: &str) -> bool {
        match self.get(CSRF_KEY) {
            Some(expected) => constant_time_eq(expected.as_bytes(), submitted.as_bytes()),
            None => false,
        }
    }

    /// Whether the session already holds a CSRF token. Diagnostic-only (the CSRF
    /// middleware uses it to explain *why* a token failed in development); does not
    /// count as a handler access and never generates a token.
    pub(crate) fn has_csrf_token(&self) -> bool {
        self.lock().data.contains_key(CSRF_KEY)
    }

    /// This request's CSP nonce, if [`Onrush::serve`](crate::app::Onrush::serve)'s
    /// nonce middleware minted one — always `None` unless the app has `manage`d a
    /// [`CspPolicy`](crate::csp::CspPolicy) (and, in tests, unless
    /// `set_csp_nonce` was called directly). `page`/
    /// `page_template` read this to stamp the live-client `<script>`/`<style>`
    /// tags so a `script-src`/`style-src 'nonce-…'` policy doesn't block them.
    pub fn csp_nonce(&self) -> Option<String> {
        self.lock().csp_nonce.clone()
    }

    /// Record this request's CSP nonce. Called by the pipeline right after loading,
    /// mirroring [`mark_tracked`](Self::mark_tracked) — never routed through
    /// [`put`](Self::put), so it's never written to `data` and never persisted.
    pub(crate) fn set_csp_nonce(&self, nonce: String) {
        self.lock().csp_nonce = Some(nonce);
    }

    /// Whether the session changed and needs re-persisting.
    pub fn is_dirty(&self) -> bool {
        self.lock().dirty
    }

    /// Whether a handler has read or written the session. Verifying/loading a cookie
    /// does not set this — only the read/write accessors do — so a `false` here means
    /// the response was produced without consulting any per-user session state. The
    /// browser pipeline uses it to let the static-page cache safely store a public page
    /// even when the request carried a session cookie.
    pub fn was_accessed(&self) -> bool {
        self.lock().accessed
    }

    /// Serialize and sign the session into a cookie value, keyed by `secret`, with the
    /// [default lifetime](DEFAULT_TTL_SECS).
    pub fn sign(&self, secret: &str) -> String {
        self.sign_with_ttl(secret, DEFAULT_TTL_SECS)
    }

    /// Like [`sign`](Self::sign) but with an explicit time-to-live in seconds. The signed
    /// payload carries an absolute expiry (`now + ttl`); [`verify`](Self::verify) rejects
    /// it once that passes.
    pub fn sign_with_ttl(&self, secret: &str, ttl_secs: u64) -> String {
        let now = now_secs();
        // Fail *closed* on overflow: an absurd ttl that would wrap `now + ttl` must not
        // silently become `u64::MAX` (a never-expiring cookie). Clamp to the default
        // lifetime instead, so the "always expires" guarantee holds.
        let exp = now
            .checked_add(ttl_secs)
            .unwrap_or_else(|| now.saturating_add(DEFAULT_TTL_SECS));
        let inner = self.lock();
        let envelope = Envelope {
            d: &inner.data,
            e: exp,
        };
        let json = serde_json::to_vec(&envelope).expect("session data is serializable");
        let payload = URL_SAFE_NO_PAD.encode(&json);
        let mac = sign_bytes(secret, payload.as_bytes());
        format!("{payload}.{mac}")
    }

    /// Parse and verify a cookie value back into a [`Session`]. Returns an empty
    /// session if the value is missing, malformed, **expired**, or fails signature
    /// verification — a forged, stale, or corrupt cookie is simply ignored, never trusted.
    pub fn verify(cookie_value: &str, secret: &str) -> Self {
        match Self::try_verify(cookie_value, secret) {
            Some(session) => session,
            None => Session::empty(),
        }
    }

    /// Like [`verify`](Self::verify) but tries each secret in `secrets` (current first),
    /// returning the first that validates. This is how graceful `SECRET_KEY_BASE` rotation
    /// works: a cookie signed with the previous secret still verifies while that secret is
    /// kept in the ring. Falls back to an empty session if none match.
    pub fn verify_any(cookie_value: &str, secrets: &[&str]) -> Self {
        for (i, secret) in secrets.iter().enumerate() {
            if let Some(session) = Self::try_verify(cookie_value, secret) {
                // Verified under a non-current (previous) secret: mark dirty so the
                // middleware re-signs it under the current secret, migrating the cookie
                // forward during a rotation.
                if i > 0 {
                    session.lock().dirty = true;
                }
                return session;
            }
        }
        Session::empty()
    }

    fn try_verify(cookie_value: &str, secret: &str) -> Option<Self> {
        let (payload, mac) = cookie_value.split_once('.')?;
        let expected = sign_bytes(secret, payload.as_bytes());
        if !constant_time_eq(expected.as_bytes(), mac.as_bytes()) {
            return None;
        }
        let json = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let envelope: OwnedEnvelope = serde_json::from_slice(&json).ok()?;
        // Reject an expired cookie even though its signature is valid.
        if now_secs() >= envelope.e {
            return None;
        }
        Some(Self::from_data(envelope.d))
    }
}

/// The flash kinds the default layout knows how to style (`.flash--info`,
/// `.flash--success`, `.flash--warning`, `.flash--error`).
///
/// Anywhere a flash kind is accepted ([`Session::flash`],
/// [`redirect_with_flash`](crate::response::redirect_with_flash)) takes
/// `impl Into<FlashKind>`, so these typed variants and plain `&str` kinds both
/// work — but the enum can't be typo'd into an unstyled flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flash {
    /// Neutral information ("Heads up: …").
    Info,
    /// A completed action ("Post created!").
    Success,
    /// Something to pay attention to, not an error.
    Warning,
    /// A failure the user should see.
    Error,
}

impl Flash {
    /// The kind string stored in the session and used for the layout's
    /// `flash--{kind}` CSS class.
    pub fn as_str(self) -> &'static str {
        match self {
            Flash::Info => "info",
            Flash::Success => "success",
            Flash::Warning => "warning",
            Flash::Error => "error",
        }
    }
}

impl std::fmt::Display for Flash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A flash kind: either a typed [`Flash`] variant or a custom string kind (for
/// apps that style their own). Exists so flash-taking APIs accept both via
/// `impl Into<FlashKind>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashKind(std::borrow::Cow<'static, str>);

impl FlashKind {
    /// The kind as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Flash> for FlashKind {
    fn from(kind: Flash) -> Self {
        FlashKind(std::borrow::Cow::Borrowed(kind.as_str()))
    }
}

impl From<&str> for FlashKind {
    fn from(kind: &str) -> Self {
        FlashKind(std::borrow::Cow::Owned(kind.to_string()))
    }
}

impl From<String> for FlashKind {
    fn from(kind: String) -> Self {
        FlashKind(std::borrow::Cow::Owned(kind))
    }
}

/// The signed cookie payload: the session data plus an absolute expiry (unix seconds).
#[derive(serde::Serialize)]
struct Envelope<'a> {
    d: &'a BTreeMap<String, String>,
    e: u64,
}

/// The owned form used when verifying.
#[derive(serde::Deserialize)]
struct OwnedEnvelope {
    d: BTreeMap<String, String>,
    e: u64,
}

/// Compute the base64url HMAC-SHA256 of `data` under `secret`.
///
/// `pub(crate)` (rather than private) so [`crate::cookie`]'s `CookieStore<T>` can
/// sign against the exact same recipe instead of a second HMAC implementation —
/// see that module's docs.
pub(crate) fn sign_bytes(secret: &str, data: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(data);
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Length-prefix `domain` before `payload`, so the two can be told apart unambiguously
/// regardless of what characters either contains — without this, `domain="a", payload="b.c"`
/// and `domain="a.b", payload="c"` would hash identical bytes. Shared by [`sign_domain`] and
/// [`crate::cookie`]'s own cookie-name binding (see that module's `mac_input` history) so
/// there is exactly one delimiter-collision fix to audit, not two that could drift.
fn domain_input(domain: &str, payload: &str) -> String {
    format!("{}:{domain}.{payload}", domain.len())
}

/// Domain-separated HMAC-SHA256: `sign_bytes` with `domain` bound into the input, so a MAC
/// computed for one domain can never verify unchanged if replayed under a different one —
/// even sharing the same `secret`. This generalizes the exact recipe
/// [`crate::cookie::CookieStore`] uses to bind a cookie's *name* into its MAC (see that
/// module's docs for the attack this closes) for any other opaque, server-signed token that
/// needs the same tamper-evidence and domain separation but isn't a cookie at all — e.g.
/// `onrush-mcp`'s Multi Round-Trip Requests `requestState`
/// (<https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr>). Pick a
/// `domain` string unique to your token's purpose (a reverse-DNS-style tag is a good default)
/// so it can never be confused with a session cookie, a `CookieStore<T>`, or another domain's
/// token signed under the same `secret`.
pub fn sign_domain(secret: &str, domain: &str, payload: &str) -> String {
    sign_bytes(secret, domain_input(domain, payload).as_bytes())
}

/// Verify a MAC produced by [`sign_domain`], in constant time. `false` covers both "the MAC
/// doesn't match" and any other mismatch (wrong `domain`, wrong `secret`) — deliberately
/// collapsed into one outcome, the same "tamper reads as rejected, not diagnosed" posture
/// [`Session::verify`] and [`crate::cookie`] both take.
pub fn verify_domain(secret: &str, domain: &str, payload: &str, mac: &str) -> bool {
    constant_time_eq(
        sign_domain(secret, domain, payload).as_bytes(),
        mac.as_bytes(),
    )
}

/// 32 random bytes, base64url-encoded — used for CSRF tokens, and (via
/// [`crate::csp`]) for CSP nonces. The URL-safe alphabet (`A-Za-z0-9-_`) needs no
/// escaping in either an HTML attribute or an HTTP header value.
pub(crate) fn generate_token() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "test-secret-key-base-0000000000000000000000";

    #[test]
    fn recovers_from_a_poisoned_lock() {
        let s = Session::empty();
        s.put("k", "v");
        // Poison the mutex by panicking while a guard is held.
        let s2 = s.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = s2.inner.lock().unwrap();
            panic!("boom while holding the session lock");
        }));
        // The mutex is now poisoned, but the session keeps working instead of cascading
        // the panic into every later request.
        assert_eq!(s.get("k"), Some("v".to_string()));
        s.put("k2", "v2");
        assert_eq!(s.get("k2"), Some("v2".to_string()));
    }

    #[test]
    fn round_trip_signed_session() {
        let s = Session::empty();
        s.put("user_id", "42");
        let cookie = s.sign(SECRET);
        let back = Session::verify(&cookie, SECRET);
        assert_eq!(back.get("user_id"), Some("42".to_string()));
    }

    #[test]
    fn tampered_cookie_is_rejected() {
        let s = Session::empty();
        s.put("admin", "false");
        let cookie = s.sign(SECRET);
        // Flip a character in the payload.
        let mut bytes = cookie.into_bytes();
        bytes[0] ^= 0xff;
        let tampered = String::from_utf8_lossy(&bytes).to_string();
        let back = Session::verify(&tampered, SECRET);
        assert_eq!(back.get("admin"), None); // ignored entirely
    }

    #[test]
    fn expired_cookie_is_rejected() {
        let s = Session::empty();
        s.put("user_id", "42");
        // ttl of 0 → exp == now → already expired by the time we verify.
        let cookie = s.sign_with_ttl(SECRET, 0);
        let back = Session::verify(&cookie, SECRET);
        assert_eq!(back.get("user_id"), None);
        // A live cookie still round-trips.
        let live = s.sign_with_ttl(SECRET, 3600);
        assert_eq!(
            Session::verify(&live, SECRET).get("user_id"),
            Some("42".into())
        );
    }

    #[test]
    fn ttl_overflow_fails_closed() {
        // An absurd ttl that would overflow `now + ttl` must not yield a never-expiring
        // (u64::MAX) cookie — it's clamped so the cookie still expires.
        let s = Session::empty();
        let cookie = s.sign_with_ttl(SECRET, u64::MAX);
        let payload = cookie.split('.').next().unwrap();
        let json = URL_SAFE_NO_PAD.decode(payload).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert!(v["e"].as_u64().unwrap() < u64::MAX);
    }

    #[test]
    fn cycle_drops_state_and_dirties() {
        let s = Session::empty();
        s.put("planted", "by-attacker");
        let s = Session::verify(&s.sign(SECRET), SECRET); // simulate an incoming cookie
        assert_eq!(s.get("planted"), Some("by-attacker".into()));
        s.cycle();
        assert_eq!(s.get("planted"), None);
        assert!(s.is_dirty());
    }

    #[test]
    fn verify_any_accepts_current_or_previous_secret() {
        const NEW: &str = "new-secret-key-base-1111111111111111111111";
        let s = Session::empty();
        s.put("user_id", "42");

        // A cookie signed with the *previous* secret still verifies while it's in the ring…
        let old_cookie = s.sign(SECRET);
        let back = Session::verify_any(&old_cookie, &[NEW, SECRET]);
        assert_eq!(back.get("user_id"), Some("42".to_string()));
        // …and is marked dirty so the middleware re-issues it under the current secret.
        assert!(back.is_dirty());

        // A cookie signed with the current secret verifies and is not re-issued.
        let new_cookie = s.sign(NEW);
        let back = Session::verify_any(&new_cookie, &[NEW, SECRET]);
        assert_eq!(back.get("user_id"), Some("42".to_string()));
        assert!(!back.is_dirty());

        // A secret not in the ring is rejected entirely.
        assert_eq!(
            Session::verify_any(&old_cookie, &[NEW]).get("user_id"),
            None
        );
    }

    #[test]
    fn wrong_secret_is_rejected() {
        let s = Session::empty();
        s.put("k", "v");
        let cookie = s.sign(SECRET);
        let back = Session::verify(&cookie, "a-different-secret");
        assert_eq!(back.get("k"), None);
    }

    #[test]
    fn flash_survives_one_take() {
        let s = Session::empty();
        s.flash("info", "Saved!");
        assert_eq!(
            s.take_flash(),
            Some(("info".to_string(), "Saved!".to_string()))
        );
        assert_eq!(s.take_flash(), None);
    }

    #[test]
    fn flash_accepts_typed_kinds_and_strings() {
        let s = Session::empty();
        s.flash(Flash::Success, "Created!");
        assert_eq!(
            s.take_flash(),
            Some(("success".to_string(), "Created!".to_string()))
        );
        // Custom string kinds keep working for app-specific styling.
        s.flash("celebration", "🎉");
        assert_eq!(
            s.take_flash(),
            Some(("celebration".to_string(), "🎉".to_string()))
        );
        assert_eq!(Flash::Warning.as_str(), "warning");
        assert_eq!(FlashKind::from(Flash::Error).as_str(), "error");
    }

    #[test]
    fn csrf_token_is_stable_and_verifies() {
        let s = Session::empty();
        let tok = s.csrf_token();
        assert_eq!(s.csrf_token(), tok); // stable within a session
        assert!(s.verify_csrf(&tok));
        assert!(!s.verify_csrf("not-the-token"));
    }

    #[test]
    fn dirty_tracking() {
        let s = Session::empty();
        assert!(!s.is_dirty());
        s.put("x", "1");
        assert!(s.is_dirty());
    }

    #[test]
    fn access_tracking_separates_loads_from_handler_reads() {
        // Loading/verifying a cookie is *not* a handler access…
        let original = Session::empty();
        original.put("k", "v");
        let loaded = Session::verify(&original.sign(SECRET), SECRET);
        assert!(!loaded.was_accessed());
        assert!(!loaded.is_dirty());
        // Signing it again is framework bookkeeping, also not an access.
        let _ = loaded.sign(SECRET);
        assert!(!loaded.was_accessed());
        // …but a read by a handler is — even though it doesn't dirty the session.
        let _ = loaded.get("k");
        assert!(loaded.was_accessed());
        assert!(!loaded.is_dirty());
    }

    #[test]
    fn csrf_token_counts_as_access() {
        // The eager-cookie path: reading the CSRF token (what a form or live mount does)
        // is an access, so such a page is never treated as an anonymous render.
        let s = Session::empty();
        let _ = s.csrf_token();
        assert!(s.was_accessed());
    }

    // The `constant_time_eq` cases this module used to carry now live next to the one
    // implementation, in `onrush_core::crypto` — a superset of what was here (it also
    // pins the empty-slice cases). The re-export is still exercised end-to-end by every
    // `verify_domain`/CSRF test below.

    #[test]
    fn sign_domain_round_trips_and_verifies() {
        let mac = sign_domain(SECRET, "example.domain", "payload-text");
        assert!(verify_domain(
            SECRET,
            "example.domain",
            "payload-text",
            &mac
        ));
    }

    #[test]
    fn sign_domain_does_not_replay_across_a_different_domain() {
        // The whole point of binding `domain` into the MAC: a token minted for one purpose
        // must not verify when replayed under a different purpose string, even under the same
        // secret and payload.
        let mac = sign_domain(SECRET, "domain-a", "payload-text");
        assert!(!verify_domain(SECRET, "domain-b", "payload-text", &mac));
    }

    #[test]
    fn sign_domain_has_no_delimiter_collision_between_domain_and_payload() {
        // Without length-prefixing `domain`, `domain="a", payload="b.c"` and
        // `domain="a.b", payload="c"` would hash identical bytes.
        let mac_1 = sign_domain(SECRET, "a", "b.c");
        let mac_2 = sign_domain(SECRET, "a.b", "c");
        assert_ne!(mac_1, mac_2);
    }

    #[test]
    fn sign_domain_wrong_secret_does_not_verify() {
        let mac = sign_domain(SECRET, "d", "payload");
        assert!(!verify_domain("a-different-secret", "d", "payload", &mac));
    }
}
