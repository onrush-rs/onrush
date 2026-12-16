//! # onrush-auth
//!
//! Authentication for rush, built on the pieces rush already has: **Argon2id** password
//! hashing, login state stored in rush's **signed session** (so a logged-in `user_id` is
//! tamper-evident — a client can't forge a different one), and [`Repo::find_by`] for the
//! email lookup.
//!
//! The fastest way to use it is **`rush gen auth`**, which generates the whole flow
//! into an app — the `User` resource below, register/login/logout controllers, a
//! protected sample route, and end-to-end tests (see the *Authentication* chapter of
//! the book). The pieces it wires up are this crate's public API, usable by hand too.
//!
//! ## What you implement (per app)
//!
//! Declare a `User` with a `#[unique]` identity field and a `#[rush(private)]` password
//! hash (private ⇒ never mass-assigned *and* never serialized into a response), then a
//! one-method `AuthUser` impl — no app-side query:
//!
//! ```ignore
//! // `#[derive(Resource)]` supplies a private-redacting `Debug` + `Serialize`.
//! #[derive(toasty::Model, Resource)]
//! struct User {
//!     #[key] #[auto] id: Uuid,
//!     #[unique] #[rush(required)] email: String,
//!     #[rush(private)] password_hash: String,   // settable internally, never published
//! }
//!
//! impl onrush_auth::AuthUser for User {
//!     fn password_hash(&self) -> &str { &self.password_hash }
//!     // IDENTITY_FIELD defaults to "email"
//! }
//! ```
//!
//! ## What onrush-auth gives you
//!
//! ```text
//! // Sign up: hash the password, then set it server-side with `put` (a private field is
//! // never mass-assignable, so it must be set with `put`, not `cast`):
//! let hash = onrush_auth::hash_password_async(&password).await?;
//! let cs = Changeset::new().cast(&params, User::EMAIL).put(User::PASSWORD_HASH, hash);
//! let user: User = repo.create_with::<User>(cs).await?;
//!
//! // Log in: verify the password, then remember the user in the session.
//! if let Some(user) = onrush_auth::authenticate::<User>(repo, &email, &password).await? {
//!     session.log_in(user.id);
//! }
//!
//! // Read it back anywhere; protect routes with an extractor:
//! let who = session.current_user_id_as::<Uuid>();   // Option<Uuid>, no DB hit
//! // Browser routes: the full user, or a 303 redirect to the login page.
//! async fn dashboard(CurrentUser(user): CurrentUser<User>) -> Result<Response> { … }
//! // API routes: just the id, or a bare 401.
//! async fn me(RequireUser(uid): RequireUser<Uuid>) -> Result<Response> { … }
//! ```
//!
//! ## Uuid users
//!
//! The user id type is the key of your user model, `<User as Resource>::Id` (`Uuid` by default, or
//! `i64`). The traits and functions here are generic over it, and the API-token, recovery-code and
//! passkey tables must use that same type for their key and their `user_id`. The session text
//! (`_rush_user_id`), the token subject and the WebAuthn handle carry the id by kind; an `i64`'s bytes
//! are unchanged. Read the user with
//! `Session::current_user_id_as::<K>()`, `Session::is_logged_in()`, `RequireUser<K>` and
//! [`tokens::verify_as`]. See the *Authentication* chapter.
//!
//! ## The email flows and brute-force protection
//!
//! - [`tokens`] — signed, expiring, **single-use** tokens for password-reset and
//!   email-confirmation links (HMAC-signed; single use via a stored digest — see
//!   the module docs for the design).
//! - [`RateLimiter`] — an in-memory failed-login throttle with a lockout window,
//!   bounded memory, and per-identity keys (no enumeration).
//! - [`ConfirmableUser`] / [`require_confirmed`] — the `confirmed_at` column's
//!   trait, and an optional gate for apps that require confirmation to log in.
//!
//! `rush gen auth` generates all three flows wired up: forgot-password
//! (`/password/reset`), email confirmation (`GET /confirm/{token}` page, `POST /confirm`), and the
//! rate-limited login.
//!
//! ## The account writes as actions
//!
//! [`actions`] has the bodies of `reset_password`, `confirm_email`, `register`,
//! `change_password` and `revoke_sessions` as typed actions of the `User`, and [`input`] has
//! their `Secret` input structs. The action engine runs each write once, in one locked
//! transaction, so two resets with one token give one winner, and two password changes with one
//! current password give one winner. The app declares the actions, and the library router
//! ([`routes`]) runs them after its own gate. Rust code can run them too
//! ([`actions::run_register`], [`actions::run_change_password`], [`actions::run_revoke_sessions`]).
//! The admin shows `revoke_sessions` as a button. See [`actions`] for the contract.
//!
//! ## Closed registration and invitations
//!
//! [`AuthConfig::registration`](router::AuthConfig::registration) (`Open`, `Closed`, `InviteOnly`)
//! decides whether the router mounts `/register`. [`invite`] is the invitation flow: a user with
//! the right to do so mails a signed, single-use, expiring link, and the link creates the account
//! (with the invited email and whatever [`InviteRecord::grant`] adds, such as a role). See the
//! module docs and the *Authentication* chapter.
//!
//! ## API clients: bearer tokens instead of a session
//!
//! [`api_token`] — a separate, revocable, long-lived credential for callers
//! that never carry a browser session (scripts, CI, mobile/SPA clients using
//! their own token instead of the cookie). Not part of the flows above; see
//! the module docs for the token model and how it plugs into
//! [`onrush_web::authz::actor_from_request`] so `onrush-json`'s generated
//! CRUD (and any handler built the same way) accepts either auth method.
//!
//! ## Social login: sign in with Google, GitHub, …
//!
//! `oauth` (behind the `oauth` cargo feature) — OAuth2/OIDC login as an
//! *addition* alongside the password flow above, funneling into the exact
//! same [`SessionAuth`] once the provider's identity resolves to a local
//! `User`. See the module docs for the flow, the account-linking policy, and
//! a known v1 limitation (one linked provider at a time per user).
//!
//! ## Two-factor authentication: TOTP + recovery codes
//!
//! [`mfa`] — an authenticator-app second factor (RFC 6238), recovery codes for
//! when the phone is unavailable, and the **session elevation** a sensitive
//! route can demand on top of an ordinary login. Read that module's docs top
//! to bottom before wiring it in — algorithm choice, replay prevention, secret
//! encryption at rest, and the revocation interaction are each a place a
//! subtle mistake there is an authentication bypass, not a bug report.
//!
//! ## Two-factor authentication: WebAuthn passkeys
//!
#![cfg_attr(
    feature = "passkeys",
    doc = " [`passkey`] (behind the `passkeys` cargo feature, off by default — see its"
)]
#![cfg_attr(
    not(feature = "passkeys"),
    doc = " `passkey` (behind the `passkeys` cargo feature, off by default — see its"
)]
//! module docs and `Cargo.toml`'s comment) — a WebAuthn/FIDO2 authenticator as
//! a **second** factor, riding the exact same [`mfa::elevate_session`]/
//! [`mfa::RequireMfa`] machinery [`mfa`]'s TOTP flow uses. Read its module
//! docs before wiring it in, especially "The cross-factor gate": once both
//! factor types exist, an enrollment gate that only checks TOTP's own
//! `totp_verified_at` column is wrong, in the same shape of bypass [`mfa`]'s
//! § 2/6 already had to fix once.

pub mod actions;
pub mod api_token;
pub mod input;
pub mod invite;
pub mod mfa;
#[cfg(feature = "oauth")]
pub mod oauth;
#[cfg(feature = "passkeys")]
pub mod passkey;
pub mod router;
pub mod tokens;

mod reset_work;
pub use reset_work::ResetWork;

pub use invite::{InviteRecord, invite_routes_with, send_invite};
pub use router::{AuthConfig, Registration, routes, routes_with};

mod router_mfa;
pub use router_mfa::{mfa_routes, mfa_routes_with};
#[cfg(feature = "passkeys")]
pub use router_mfa::{passkey_routes, passkey_routes_with};

mod password_work;
pub use password_work::{PasswordWork, hash_password_async, verify_password_async};

mod limiter;
pub use limiter::{DEFAULT_MAX_ENTRIES, RateLimiter};

use std::marker::PhantomData;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};

use onrush_core::{AnyId, Context, Error, RecordId, Result};
use onrush_orm::{Actions, Changeset, FieldRef, Repo, Resource};
use onrush_web::{AppState, Session};

/// Tracing fields for an id of any kind. An `i64` id keeps its numeric `user_id` field (and
/// nothing else, so an `i64` app's log lines are unchanged); a uuid id logs `user_uuid`.
/// Usage: `let log = IdLog::new(id);` then `tracing::warn!(user_id = log.int(), user_uuid = log.uuid(), "...")`.
pub(crate) struct IdLog(AnyId);

impl IdLog {
    pub(crate) fn new(id: impl Into<AnyId>) -> Self {
        Self(id.into())
    }
    /// The id when it is an integer.
    pub(crate) fn int(&self) -> Option<i64> {
        self.0.as_i64()
    }
    /// The id when it is a uuid, in canonical text.
    pub(crate) fn uuid(&self) -> Option<String> {
        self.0.as_uuid().map(|u| u.to_string())
    }
}

/// The session key under which the login's **auth version** is stored, so a later
/// [`revoke_sessions`] (which bumps the user's persisted version) invalidates every
/// cookie minted at an older version. Absent ⇒ read as `0`, so pre-revocation and
/// non-revocable logins compare equal to a fresh user's default version.
const AUTH_VERSION_KEY: &str = "_rush_auth_version";

/// The session key under which the [`mfa`] module's session-elevation deadline
/// (unix seconds) is stored — see [`SessionAuth::mfa_elevate`].
const MFA_ELEVATED_UNTIL_KEY: &str = "_rush_mfa_elevated_until";

/// The session key under which the `auth_version` [`SessionAuth::mfa_elevate`] was
/// called with is stored, so [`SessionAuth::mfa_elevated`] can catch a revocation
/// that happened after elevation, not just before it — see the [`mfa`] module docs'
/// § 4.
const MFA_ELEVATED_VERSION_KEY: &str = "_rush_mfa_elevated_version";

// --- Password hashing --------------------------------------------------------

/// Hash a plaintext password with Argon2id, returning a PHC string (algorithm,
/// parameters, salt, and hash all encoded together) safe to store in the database.
/// This synchronous helper is for offline work; request handlers use [`hash_password_async`].
pub fn hash_password(plain: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(plain.as_bytes(), &salt)
        .map(|h| h.to_string())
        .context("password hashing failed")
}

/// Verify a plaintext password against a stored Argon2 PHC hash. The Argon2 comparison
/// itself runs in constant time; an *unparseable* hash returns `false` early, so timing
/// is not uniform between malformed and well-formed hashes (a stored hash is server-
/// controlled, so this isn't attacker-influenced). Never panics. Request handlers
/// use [`verify_password_async`] to bound CPU admission and avoid blocking async workers.
pub fn verify_password(plain: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(plain.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// A valid (but useless) Argon2 hash, computed once, used to spend the same work
/// verifying a password when the user doesn't exist — so "no such user" and "wrong
/// password" both spend password-verification work. Network timing is not constant.
///
/// We panic (not `unwrap_or_default`) if hashing ever fails: falling back to `""` would
/// make `verify_password` reject it instantly, silently re-opening the enumeration channel.
/// A failure here would come from the environment (`OsRng`/allocator), not the input, and
/// is vanishingly unlikely — far better to fail loudly, with the underlying error, than to
/// quietly lose the timing guarantee.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        hash_password("onrush-auth::nonexistent-user").unwrap_or_else(|e| {
            panic!("dummy hash must compute, or login timing leaks user existence: {e}")
        })
    })
}

// --- Session-backed login state ---------------------------------------------

/// Login helpers on rush's [`Session`]. Because the session cookie is signed, the stored
/// `user_id` is tamper-evident.
pub trait SessionAuth {
    /// Remember `user_id` as the authenticated user. Any id kind works (`i64`, `Uuid`, an app
    /// newtype): it is stored as [`AnyId`]'s text through [`Session::put_user_id`], byte-identical
    /// to earlier versions for an `i64`.
    fn log_in(&self, user_id: impl Into<AnyId>);
    /// Remember `user_id` **and** the login's [`auth_version`](AuthUser::auth_version),
    /// so a later [`revoke_sessions`] invalidates this cookie. Use this instead of
    /// [`log_in`](Self::log_in) whenever the `User` overrides `auth_version` (as
    /// `rush gen auth` generates it) — a plain `log_in` records no version, which
    /// reads back as `0` and would be logged out the moment the user's version is
    /// bumped past `0`.
    fn log_in_revocable(&self, user_id: impl Into<AnyId>, auth_version: i64);
    /// Forget the authenticated user (sign out). Cycles the whole session, not just
    /// the user key — the CSRF token and any app-stashed values go with the login,
    /// so nothing carries over to the next person on a shared machine.
    fn log_out(&self);
    /// The auth version this session was minted at (`0` when absent — a plain
    /// [`log_in`](Self::log_in) or a pre-revocation cookie). Compared against the
    /// user's current [`auth_version`](AuthUser::auth_version) by [`CurrentUser`].
    fn session_auth_version(&self) -> i64;

    /// Mark this session as having passed a second-factor challenge — see the
    /// [`mfa`] module's § 4 for the full design. Stamps both an expiry (`ttl`
    /// from now) and `auth_version`, so [`mfa_elevated`](Self::mfa_elevated) can
    /// catch a revocation that happens *after* elevation, not just before it.
    /// Call only via [`mfa::elevate_session`], which supplies a freshly-loaded
    /// user's version — not directly with a value you might be holding stale.
    fn mfa_elevate(&self, auth_version: i64, ttl: Duration);

    /// Is this session currently elevated for a user at `auth_version`? `false`
    /// if never elevated, past its `ttl`, or stamped against a version other
    /// than the one given — the last case being what ties an elevation to the
    /// same revocation a login itself is subject to (see [`mfa`]'s § 4).
    fn mfa_elevated(&self, auth_version: i64) -> bool;

    /// Drop the current elevation, if any, without otherwise touching the
    /// session (unlike [`log_out`](Self::log_out), which clears everything).
    fn clear_mfa_elevation(&self);
}

impl SessionAuth for Session {
    fn log_in(&self, user_id: impl Into<AnyId>) {
        // Start a fresh session on login so nothing planted in the pre-auth session
        // carries into the authenticated one (session-fixation hygiene).
        self.cycle();
        self.put_user_id(user_id);
    }
    fn log_in_revocable(&self, user_id: impl Into<AnyId>, auth_version: i64) {
        self.cycle();
        self.put_user_id(user_id);
        self.put(AUTH_VERSION_KEY, auth_version.to_string());
    }
    fn log_out(&self) {
        // Renew-on-logout, mirroring the cycle() on log_in: dropping only the user
        // key would leave the CSRF token and any app-stashed keys alive for the
        // next person at a shared machine. Cycling starts the next visitor from a
        // genuinely blank session.
        self.cycle();
    }
    fn session_auth_version(&self) -> i64 {
        self.get(AUTH_VERSION_KEY)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
    fn mfa_elevate(&self, auth_version: i64, ttl: Duration) {
        let until = tokens::now_secs().saturating_add(ttl.as_secs() as i64);
        self.put(MFA_ELEVATED_UNTIL_KEY, until.to_string());
        self.put(MFA_ELEVATED_VERSION_KEY, auth_version.to_string());
    }
    fn mfa_elevated(&self, auth_version: i64) -> bool {
        let Some(until) = self
            .get(MFA_ELEVATED_UNTIL_KEY)
            .and_then(|v| v.parse::<i64>().ok())
        else {
            return false;
        };
        let Some(stamped_version) = self
            .get(MFA_ELEVATED_VERSION_KEY)
            .and_then(|v| v.parse::<i64>().ok())
        else {
            return false;
        };
        stamped_version == auth_version && tokens::now_secs() < until
    }
    fn clear_mfa_elevation(&self) {
        self.delete(MFA_ELEVATED_UNTIL_KEY);
        self.delete(MFA_ELEVATED_VERSION_KEY);
    }
}

// --- Authentication + loading the current user ------------------------------

/// A resource that can be authenticated: it exposes its password hash and names the
/// unique field users are looked up by. Implement it on your `User` model — just the
/// `password_hash` getter; the lookup uses [`Repo::find_by`], so there's no app-side
/// query to write (your model needs a `#[unique]` text identity field, default `email`).
pub trait AuthUser: Resource {
    /// The stored Argon2 hash for this user.
    fn password_hash(&self) -> &str;

    /// The `#[unique]` text field users authenticate by. Defaults to `"email"`.
    const IDENTITY_FIELD: &'static str = "email";

    /// Where the [`CurrentUser`] extractor redirects anonymous browsers. Defaults to
    /// `"/login"` (the path `rush gen auth` mounts); override it if your log-in page
    /// lives elsewhere.
    const LOGIN_PATH: &'static str = "/login";

    /// This user's **session-revocation version**. The default `0` disables
    /// revocation (every session compares equal); override it to return a persisted
    /// counter — `rush gen auth` generates an `auth_version` column and returns
    /// `self.auth_version.unwrap_or(0)` here. Bumping the stored value (see
    /// [`revoke_sessions`]) makes every cookie minted at the old version fail the
    /// next [`CurrentUser`] load, so the user is logged out everywhere. Because the
    /// check lives where the row is already fetched, it costs nothing extra.
    fn auth_version(&self) -> i64 {
        0
    }
}

/// A user whose email address can be confirmed: exposes the `confirmed_at`
/// timestamp the confirmation flow sets (unix seconds; `None` until the user
/// submits the form on the `/confirm/{token}` page). `rush gen auth` generates the column and
/// this one-method impl alongside [`AuthUser`].
pub trait ConfirmableUser: AuthUser {
    /// When the email was confirmed (unix seconds), or `None`.
    fn confirmed_at(&self) -> Option<i64>;

    /// Whether the email has been confirmed.
    fn is_confirmed(&self) -> bool {
        self.confirmed_at().is_some()
    }
}

/// The optional confirmation gate: `None` if `user` has confirmed their email, or
/// `Some(redirect)` — a `303` to [`AuthUser::LOGIN_PATH`] with an explanatory
/// flash — for the handler to return early. Confirmation is informational by
/// default (matching phx.gen.auth). The router turns this gate on with
/// [`AuthConfig::require_confirmed`]. A hand-written login calls it:
///
/// ```ignore
/// if let Some(denied) = onrush_auth::require_confirmed(&user, &session) {
///     return Ok(denied);
/// }
/// ```
pub fn require_confirmed<U: ConfirmableUser>(user: &U, session: &Session) -> Option<Response> {
    if user.is_confirmed() {
        None
    } else {
        Some(onrush_web::redirect_with_flash(
            session,
            U::LOGIN_PATH,
            onrush_web::Flash::Error,
            "Please confirm your email address first — check your inbox for the confirmation link.",
        ))
    }
}

/// The minimum wall-clock time [`authenticate`] spends before returning, regardless
/// of which branch it took. Argon2 already dominates the cost of every branch (tens
/// of milliseconds), but the DB lookup itself is not perfectly symmetric — an
/// index hit and an index miss can differ by a small, engine-dependent amount, and
/// that residual gap is exactly the user-enumeration channel a timing side-channel
/// attacker measures over many requests. Flooring the whole call absorbs that gap
/// (and any future asymmetry a caller's `AuthUser`/`Repo` impl might introduce)
/// instead of relying on every branch happening to cost the same. 200ms is well
/// above Argon2::default()'s typical cost and imperceptible for a login request.
const AUTH_TIMING_FLOOR: Duration = Duration::from_millis(200);

/// Authenticate by identity (e.g. email) + password. `Ok(None)` for a missing user *or*
/// a wrong password — the caller can't tell which. To keep the two
/// timing paths close, a missing user still spends an
/// Argon2 verification against a dummy hash, and the whole call is floored to
/// `AUTH_TIMING_FLOOR`. This reduces lookup timing differences; it does not
/// promise constant timing under real network or CPU load.
pub async fn authenticate<U: AuthUser>(
    repo: &Repo,
    identity: &str,
    password: &str,
) -> Result<Option<U>> {
    let started = Instant::now();
    let result = match repo
        .find_by_column::<U>(U::IDENTITY_FIELD, identity)
        .await?
    {
        Some(user) => {
            if verify_password_async(password, user.password_hash()).await? {
                Some(user)
            } else {
                None
            }
        }
        None => {
            // Spend the same work as the wrong-password path, then report "no match".
            let password = password.to_owned();
            PasswordWork::shared()
                .run(move || Ok(verify_password(&password, dummy_hash())))
                .await?;
            None
        }
    };
    if let Some(remaining) = AUTH_TIMING_FLOOR.checked_sub(started.elapsed()) {
        tokio::time::sleep(remaining).await;
    }
    Ok(result)
}

/// Load the currently-logged-in user (by id, via the generic [`Repo::fetch`]), or
/// `None` if no one is logged in (or the record is gone).
///
/// Enforces [session revocation](revoke_sessions): a cookie whose stamped auth
/// version is behind the user's current one is treated as logged out — the session
/// is cleared and `None` returned — so a `Controller` action guarded with this
/// helper honors a revoke the same way the [`CurrentUser`] extractor does. (Revocable
/// or not, the default `auth_version` is `0` on both sides, so a non-revoking app is
/// unaffected.)
pub async fn current_user<U: AuthUser>(repo: &Repo, session: &Session) -> Result<Option<U>> {
    let Some(id) = session_user_id_or_log_out::<U>(session) else {
        return Ok(None);
    };
    match repo.fetch::<U>(id).await? {
        Some(user) if session.session_auth_version() == user.auth_version() => Ok(Some(user)),
        Some(_) => {
            // Revoked (version bumped) — clear the stale login and report anonymous.
            session.log_out();
            Ok(None)
        }
        None => Ok(None),
    }
}

/// The session's user id as the model's key type. `None` when the session is anonymous. A session
/// naming a user of another kind than `U`'s key (a stale `"42"` cookie in a uuid app, or a uuid
/// cookie from another app on localhost) cannot be this model's user, so it is handled like a
/// stale id: the session is logged out and the caller sees an anonymous visitor. Not a pure
/// read: it logs a wrong-kind session out.
fn session_user_id_or_log_out<U: AuthUser>(session: &Session) -> Option<U::Id> {
    let any = session.user_any_id()?;
    match U::Id::try_from(any) {
        Ok(id) => Some(id),
        Err(_) => {
            session.log_out();
            None
        }
    }
}

// --- Route protection --------------------------------------------------------

/// Extractor for **browser** routes that require a logged-in user: loads the full
/// record (one [`Repo::fetch`] by the session's user id) and rejects anonymous
/// requests with a `303` redirect to [`AuthUser::LOGIN_PATH`] — the browser-flavored
/// sibling of [`RequireUser`], which rejects with a bare `401` for APIs.
///
/// ```ignore
/// async fn dashboard(CurrentUser(user): CurrentUser<User>, session: Session) -> Result<Response> {
///     Ok(page_template(&session, "dashboard.html", context! {
///         title => "Dashboard",
///         email => user.email,
///     }))
/// }
/// ```
///
/// A session whose user row no longer exists (deleted account, stale cookie) is
/// logged out and redirected the same way, so a dangling id can't haunt the app.
/// Database failures surface as the usual error response, not a redirect.
///
/// The extractor needs the repo, so it works on the [`AppState`]-typed routers rush
/// apps build (`Router<AppState>`); the [`Session`] it reads comes from the browser
/// pipeline like everywhere else.
pub struct CurrentUser<U>(pub U);

impl<U: AuthUser> FromRequestParts<AppState> for CurrentUser<U> {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Response> {
        let session = Session::from_request_parts(parts, state).await?;
        load_current_user::<U>(&session, state)
            .await
            .map(CurrentUser)
    }
}

/// The load-and-revocation-check [`CurrentUser`] does, factored out so
/// [`mfa::RequireMfa`] can run the exact same login-validity gate before it goes
/// on to check MFA elevation — one reviewed implementation of "is this session's
/// login still good," not two that could drift apart. See [`CurrentUser`]'s own
/// docs for the behavior; this is not part of the public API.
pub(crate) async fn load_current_user<U: AuthUser>(
    session: &Session,
    state: &AppState,
) -> std::result::Result<U, Response> {
    let Some(id) = session_user_id_or_log_out::<U>(session) else {
        return Err(login_redirect::<U>(session));
    };
    match state.repo().fetch::<U>(id).await {
        Ok(Some(user)) => {
            // Revocation gate: a session minted at an older auth version than the
            // user now carries has been revoked (password change, "log out
            // everywhere", a security event). Treat it like a stale login. The
            // default `auth_version()` is `0` for both sides, so a non-revocable
            // app never enters this branch. The row is already loaded, so the
            // check is free.
            if session.session_auth_version() != user.auth_version() {
                session.log_out();
                return Err(login_redirect::<U>(session));
            }
            Ok(user)
        }
        Ok(None) => {
            // The id in the (signed) session points at a row that's gone — a
            // deleted account. Clear the stale login rather than redirect-looping
            // a "logged-in" browser that can never load its user.
            session.log_out();
            Err(login_redirect::<U>(session))
        }
        Err(e) => Err(e.into_response()),
    }
}

/// Revoke **every** existing session for the user with `user_id` by advancing the
/// persisted `auth_version` past the value all outstanding cookies carry. Enforced
/// where the user row is loaded — the [`CurrentUser`] extractor and the
/// [`current_user`] helper — so on the next such request each old cookie is logged
/// out and (for browsers) redirected to the login page; the user must sign in again.
/// (A cookie-only guard that never loads the row — the bare [`RequireUser`] — can't
/// see the bump; see the crate docs on revocation scope.)
///
/// Returns the new version. The current session (the one that *triggered* the
/// revocation — e.g. the user changing their own password) is invalidated too, so
/// re-establish it with [`SessionAuth::log_in_revocable`] at the returned version if
/// the actor should stay logged in:
///
/// ```ignore
/// let next = onrush_auth::revoke_sessions::<User>(state.repo(), user.id).await?;
/// session.log_in_revocable(user.id, next); // keep *this* device signed in
/// ```
///
/// This invalidates session cookies only. API bearer tokens have a separate
/// lifecycle and remain usable until revoked. For account recovery or "log out
/// everywhere" in an app with API tokens, use [`api_token::revoke_credentials`]
/// with both the user and token model types, or call
/// [`api_token::revoke_all_tokens`] alongside this operation.
///
/// Requires the model to have an `auth_version` column and an `id` key (as
/// `rush gen auth` generates); a missing user is a not-found error.
///
/// **When `U` declares the action `revoke_sessions`** (see [`actions`]), this function runs it as
/// `System`: the engine locks the row and writes `auth_version + 1`, so parallel calls each add
/// one. A model that declares no such action gets the conditional update below.
///
/// The conditional update is **monotonic**: it advances the version with a conditional update
/// (`WHERE auth_version IS NULL OR auth_version < target`), so two concurrent
/// revocations can't lose an update and *regress* the counter — which would
/// silently re-validate an already-revoked cookie. A concurrent revoke that already
/// advanced further simply makes this one a no-op (the target it returns may then be
/// behind the stored value, harmlessly logging *this* device out on its next load).
pub async fn revoke_sessions<U: AuthUser + Actions>(repo: &Repo, user_id: U::Id) -> Result<i64> {
    if actions::declares_revoke_sessions::<U>() {
        // The app declares the action: the engine locks the row and adds one to the version.
        return actions::run_revoke_sessions::<U>(repo, user_id).await;
    }
    let Some(user) = repo.fetch::<U>(user_id).await? else {
        return Err(Error::not_found(format!("no user with id {user_id}")));
    };
    let target = user.auth_version() + 1;
    // Conditional bump: only ever move the version *up*. A NULL (never-revoked)
    // column also matches so the first revoke takes effect. Because the guard is
    // `!= `, an unadvanced/regressed value is what would re-validate an old cookie —
    // this WHERE clause is what prevents that under concurrency.
    let ver = || FieldRef::<U, Option<i64>>::new("auth_version");
    repo.query::<U>()
        .filter(FieldRef::<U, U::Id>::new("id").eq(user_id))
        .filter(ver().is_null().or(ver().lt(target)))
        // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
        // (`update_all` refuses a hooked resource), per-field rules still apply.
        .update_all_skipping_hook(Changeset::new().put(ver(), target))
        .await?;
    Ok(target)
}

/// [`revoke_sessions`], plus the notification that makes it take effect on open connections
/// *now* rather than at their next scheduled re-check.
///
/// The counter bump is what revokes; this only changes **when live sockets notice**. An
/// `onrush-live` or `onrush-channels` connection re-verifies itself on a cadence
/// ([`onrush_web::authz::ConnectionRecheckInterval`], 30s by default), so plain [`revoke_sessions`]
/// already evicts it — within that window. Call this instead wherever a person is waiting for
/// "log out everywhere" to visibly happen: the other tabs drop immediately.
///
/// Reach for [`revoke_sessions`] when no [`AppState`] is in hand (a background job with only a
/// `Repo`, a migration). Nothing breaks: the difference is seconds, and the security property
/// belongs to the periodic re-check either way.
///
/// The notification carries no verdict — see
/// [`notify_credential_revoked`](onrush_web::authz::notify_credential_revoked) — so the device that
/// just changed its own password, re-issued a cookie at the new version in the same request,
/// verifies and stays connected.
pub async fn revoke_sessions_and_notify<U: AuthUser + Actions>(
    state: &AppState,
    user_id: U::Id,
) -> Result<i64> {
    let target = revoke_sessions::<U>(state.repo(), user_id).await?;
    onrush_web::authz::notify_credential_revoked(state, user_id);
    Ok(target)
}

/// A [`SessionAuthVerifier`](onrush_web::authz::SessionAuthVerifier) backed by an [`AuthUser`] model's [`auth_version`](AuthUser::auth_version)
/// column — the piece that lets `onrush_web::authz::actor_from_session_checked` (and, through it,
/// `actor_from_request`, `onrush-json`'s generated CRUD, and `onrush-mcp`'s built-in authorization
/// server / session-authenticated tool calls) reject a session cookie [`revoke_sessions`] has
/// invalidated, without those callers depending on this crate directly. Mirrors
/// [`api_token::ApiTokenVerifier`]'s role for [`onrush_web::authz::BearerVerifier`] — same shape,
/// same reason (auth stays an opt-in extension, `onrush-web`/`onrush-mcp` stay ignorant of what an
/// `AuthUser` is).
///
/// Runs **exactly** the check [`current_user`]/`load_current_user` already run where the row is
/// fetched anyway: `session.session_auth_version() == user.auth_version()`. Fails **closed** —
/// returns `false`, meaning "reject this session" — when the user's row no longer exists (a
/// deleted account) and when the lookup itself errors (e.g. a database outage), logging the latter
/// so an outage doesn't silently read as "every session revoked" to an operator with nothing in
/// the logs to explain it (the same asymmetry [`api_token::ApiTokenVerifier`] documents for bearer
/// tokens).
///
/// Install at boot:
///
/// ```ignore
/// let state = AppState::new(&config, repo, pubsub)
///     .manage(onrush_auth::SessionRevocationVerifier::<User>::shared());
/// ```
///
/// **Two ways to install this and have it silently do nothing — [`shared`](Self::shared)
/// exists to make the first unreachable; check the second yourself:**
///
/// 1. `AppState::manage` keys its store by the *static* type of the value passed in, and
///    `actor_from_session_checked` looks up `SharedSessionAuthVerifier` specifically. So
///    `.manage(Arc::new(SessionRevocationVerifier::<User>::new()))` — no cast — type-checks
///    (an `Arc<SessionRevocationVerifier<User>>` is a perfectly good value) and stores it
///    under a key nothing ever reads: the app behaves exactly as if no verifier were
///    installed at all, with no error anywhere. Same pitfall `onrush_web::authz::BearerVerifier`
///    already has; revocation makes the silent version worse, since "no verifier" is
///    indistinguishable from "app doesn't use this feature." Installing via
///    [`shared`](Self::shared), whose return type *is* the alias, cannot land in the wrong
///    slot; the explicit `as onrush_web::SharedSessionAuthVerifier` cast is equivalent when
///    written correctly.
/// 2. This type is only as real as `T`'s [`AuthUser::auth_version`] override. The default
///    implementation returns `0` unconditionally, so `SessionRevocationVerifier<T>` for a
///    `T` that doesn't override it compares `0 == 0` on every request forever — a
///    `Repo::fetch` round trip on the hot path that can never reject anything, since
///    [`revoke_sessions`] has no live column to bump either. Give `T` a real
///    `auth_version` column (`rush gen auth` does this for you) before installing this.
pub struct SessionRevocationVerifier<T>(PhantomData<fn() -> T>);

impl<T> SessionRevocationVerifier<T> {
    /// A new verifier for `T`. Zero-sized — the type parameter is all the state it needs.
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<T: AuthUser + 'static> SessionRevocationVerifier<T> {
    /// The verifier boxed as the exact type [`AppState::manage`](onrush_web::AppState::manage)
    /// has to store it under — **the way to install it**:
    ///
    /// ```ignore
    /// let app = Onrush::new(config, repo)
    ///     .manage(onrush_auth::SessionRevocationVerifier::<User>::shared());
    /// ```
    ///
    /// `manage` keys its store by the *static* type of the value it is handed, and
    /// `actor_from_session_checked` looks up [`SharedSessionAuthVerifier`](onrush_web::SharedSessionAuthVerifier)
    /// specifically. Hand it `Arc::new(SessionRevocationVerifier::<User>::new())` and the value
    /// is stored under `Arc<SessionRevocationVerifier<User>>` instead — which compiles, stores
    /// something, and is never found again: the control is off, and nothing anywhere says so.
    /// This constructor's *return type* is the alias, so that outcome is unreachable through it;
    /// the equivalent `Arc::new(...) as SharedSessionAuthVerifier` cast stays valid, it just has
    /// to be written by hand and correctly.
    ///
    /// It does not — cannot — rule out the other silent no-op: a `T` whose
    /// [`AuthUser::auth_version`] is still the default `0` has nothing for a revocation to move,
    /// so every check compares `0 == 0` and passes, at the cost of a `Repo::fetch` per request.
    /// `rush gen auth` generates the column, the override, and a test that fails if either goes
    /// missing; a hand-written `AuthUser` needs the same three.
    pub fn shared() -> onrush_web::SharedSessionAuthVerifier {
        std::sync::Arc::new(Self::new())
    }
}

impl<T> Default for SessionRevocationVerifier<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl<T: AuthUser> onrush_web::authz::SessionAuthVerifier for SessionRevocationVerifier<T> {
    async fn verify(
        &self,
        repo: &Repo,
        user_id: onrush_web::authz::AnyId,
        session: &Session,
    ) -> bool {
        // A session naming a user of another kind than this model's key cannot be this
        // model's user (a cookie from another app, a stale integer in a uuid app): invalid.
        let Ok(user_id) = <T as Resource>::Id::try_from(user_id) else {
            return false;
        };
        match repo.fetch::<T>(user_id).await {
            Ok(Some(user)) => session.session_auth_version() == user.auth_version(),
            // The session names a user that no longer exists — a deleted account. There is
            // nothing left to authenticate as, so reject rather than let a dangling id through.
            Ok(None) => false,
            // Fail-closed: a verifier that can't confirm validity must never authenticate. Logged
            // (unlike the plain `false` above) because this branch specifically means "we don't
            // know," not "we checked and it's revoked" — an operator needs the DB error to tell
            // an outage apart from every session actually being revoked at once.
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "session revocation check failed (treating the session as invalid)"
                );
                false
            }
        }
    }

    /// The session's `auth_version` — what `revoke_sessions` will later move past.
    fn revocation_epoch(&self, session: &Session) -> Option<i64> {
        Some(session.session_auth_version())
    }

    /// A token minted at `epoch` is current while it still equals the user's `auth_version`;
    /// a deleted user or a failed lookup is rejected (fail closed, same as `verify`).
    async fn verify_epoch(
        &self,
        repo: &Repo,
        user_id: onrush_web::authz::AnyId,
        epoch: i64,
    ) -> bool {
        let Ok(user_id) = <T as Resource>::Id::try_from(user_id) else {
            return false;
        };
        match repo.fetch::<T>(user_id).await {
            Ok(Some(user)) => epoch == user.auth_version(),
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "token revocation check failed (treating the token as revoked)"
                );
                false
            }
        }
    }
}

/// The anonymous-visitor rejection: a `303 See Other` to the login page, with a
/// flash explaining why (the login page renders it via `page`'s flash slot).
/// The rejection [`CurrentUser`] sends an anonymous browser: a `303` to
/// [`AuthUser::LOGIN_PATH`] with an explanatory flash.
///
/// Public because `Controller` trait actions have **fixed signatures** — they can't
/// grow a `CurrentUser` extractor parameter. Guard those in the body instead:
///
/// ```ignore
/// async fn create(State(state): State<AppState>, session: Session, Params(params): Params)
///     -> Result<Response> {
///     let Some(user) = current_user::<User>(state.repo(), &session).await? else {
///         return Ok(login_redirect::<User>(&session));
///     };
///     // … user is the full logged-in record …
/// }
/// ```
pub fn login_redirect<U: AuthUser>(session: &Session) -> Response {
    onrush_web::redirect_with_flash(
        session,
        U::LOGIN_PATH,
        onrush_web::Flash::Error,
        "You must log in to access this page.",
    )
}

/// The [`LoginPage`](onrush_web::crud::LoginPage) of `U`, at [`AuthUser::LOGIN_PATH`]. Manage it
/// at boot, and the derived pages send an anonymous browser there, as [`CurrentUser`] does:
///
/// ```ignore
/// let app = Onrush::new(config, repo).manage(onrush::auth::login_page::<User>());
/// ```
///
/// `rush gen auth` installs this line. It is per app: mounting the auth router alone changes
/// nothing (ADR 0017).
pub fn login_page<U: AuthUser>() -> onrush_web::crud::LoginPage {
    onrush_web::crud::LoginPage::at(U::LOGIN_PATH)
}

/// Extractor that requires a logged-in user: yields their id, or rejects the request
/// with `401 Unauthorized`. (Browser apps that prefer a redirect to the login page
/// should use [`CurrentUser`] instead, or check `Session::current_user_id_as::<K>()` by
/// hand. Never gate on `Session::is_logged_in()`: it is a presence check that accepts a user
/// of any id kind.)
///
/// `K` is the user id type: `i64` by default, or the key of your user model (`RequireUser<Uuid>`).
/// A session naming a user of another kind is a `401`, exactly like an anonymous one.
pub struct RequireUser<K = i64>(pub K);

impl<S: Send + Sync, K: RecordId> FromRequestParts<S> for RequireUser<K> {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &S,
    ) -> std::result::Result<Self, Response> {
        let session = Session::from_request_parts(parts, state).await?;
        match session.current_user_id_as::<K>() {
            Some(id) => Ok(RequireUser(id)),
            None => Err((StatusCode::UNAUTHORIZED, "authentication required").into_response()),
        }
    }
}

/// Shared setup for the in-module uuid tests: SQLite in memory by default, PostgreSQL when
/// `TEST_DATABASE_URL` is set (CI's `postgres` job runs them with `--test-threads=1`, since the
/// tests share one database and drop/recreate their tables).
#[cfg(test)]
pub(crate) mod test_support {
    use onrush_orm::{Repo, RepoBuilder, toasty};

    /// The database URL for a test: `raw` is the value of `TEST_DATABASE_URL`, and an unset or
    /// blank one means in-memory SQLite. Pure, so no test ever has to set the variable.
    pub(crate) fn backend_url(raw: Option<&str>) -> String {
        match raw.map(str::trim) {
            Some(url) if !url.is_empty() => url.to_string(),
            _ => "sqlite::memory:".to_string(),
        }
    }

    /// The key type of a test's model set, which decides what SQLite must do with it.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Keys {
        /// `#[auto] i64` keys: both backends accept them (toasty 0.12 stores them in 8 bytes).
        I64,
        /// `Uuid` keys: both backends accept them.
        Uuid,
    }

    /// What a connect result means for a test: a refusal is a failure. `_keys` stays so a
    /// backend that cannot run one key type has a place to say so again.
    fn settled(result: onrush_orm::Result<Repo>, url: &str, _keys: Keys) -> Option<Repo> {
        match result {
            Ok(repo) => Some(repo),
            Err(e) => panic!("could not connect to {url}: {e}"),
        }
    }

    /// Connect `build()` to `TEST_DATABASE_URL`, else in-memory SQLite. Built without
    /// `--features onrush-orm/postgres`, a PostgreSQL URL falls back to SQLite (like the
    /// integration tests' skip). On PostgreSQL run these with `--test-threads=1`, as CI does:
    /// they drop and recreate shared tables.
    pub(crate) async fn connect_i64(build: impl Fn() -> RepoBuilder) -> Option<Repo> {
        connect_keyed(build, Keys::I64).await
    }

    /// [`connect_i64`] for a `Uuid`-keyed model set.
    pub(crate) async fn connect_uuid(build: impl Fn() -> RepoBuilder) -> Option<Repo> {
        connect_keyed(build, Keys::Uuid).await
    }

    async fn connect_keyed(build: impl Fn() -> RepoBuilder, keys: Keys) -> Option<Repo> {
        let url = backend_url(std::env::var("TEST_DATABASE_URL").ok().as_deref());
        match build().connect(&url).await {
            Err(e) if e.to_string().contains("feature not enabled") => {
                eprintln!("built without `--features onrush-orm/postgres`, using SQLite ({e})");
                settled(
                    build().connect("sqlite::memory:").await,
                    "sqlite::memory:",
                    keys,
                )
            }
            result => settled(result, &url, keys),
        }
    }

    /// Connect `build()` for a race test: on the `TEST_DATABASE_URL` backend when it names a
    /// server database (real row contention, one pool per call), else on the file-backed
    /// SQLite database at `file_url` (in-memory SQLite gives every pooled connection its own
    /// empty database, which hides races). `reset_tables` are dropped and the schema
    /// created afresh when `first` is true (the caller's first connection) on a server database.
    /// Both key types race on file SQLite.
    pub(crate) async fn connect_shared_i64(
        build: impl Fn() -> RepoBuilder,
        file_url: &str,
        first: bool,
        reset_tables: &[&str],
    ) -> Option<Repo> {
        connect_shared_keyed(build, file_url, first, reset_tables, Keys::I64).await
    }

    /// [`connect_shared_i64`] for a `Uuid`-keyed model set: always `Some`.
    pub(crate) async fn connect_shared_uuid(
        build: impl Fn() -> RepoBuilder,
        file_url: &str,
        first: bool,
        reset_tables: &[&str],
    ) -> Option<Repo> {
        connect_shared_keyed(build, file_url, first, reset_tables, Keys::Uuid).await
    }

    async fn connect_shared_keyed(
        build: impl Fn() -> RepoBuilder,
        file_url: &str,
        first: bool,
        reset_tables: &[&str],
        keys: Keys,
    ) -> Option<Repo> {
        let url = backend_url(std::env::var("TEST_DATABASE_URL").ok().as_deref());
        if !url.starts_with("sqlite") {
            match build().connect(&url).await {
                Ok(repo) => {
                    if first {
                        reset(&repo, reset_tables).await;
                    }
                    return Some(repo);
                }
                Err(e) if e.to_string().contains("feature not enabled") => {
                    eprintln!(
                        "built without `--features onrush-orm/postgres`, using file SQLite ({e})"
                    );
                }
                Err(e) => panic!("could not connect to {url}: {e}"),
            }
        }
        let repo = settled(build().connect(file_url).await, file_url, keys)?;
        repo.sync_schema().await.unwrap();
        Some(repo)
    }

    /// Drop `tables` (dependents first) then create the registered schema afresh.
    pub(crate) async fn reset(repo: &Repo, tables: &[&str]) {
        let mut conn = repo.db().connection().await.unwrap();
        for table in tables {
            toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
                .exec(&mut conn)
                .await
                .unwrap();
        }
        drop(conn);
        repo.sync_schema().await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_round_trip() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2")); // PHC format
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("wrong password", &hash));
        // A garbage hash never verifies and never panics.
        assert!(!verify_password("x", "not-a-hash"));
    }

    #[test]
    fn dummy_hash_is_valid_so_timing_holds() {
        // The dummy must be a real, parseable Argon2 hash — never "" — so the missing-user
        // path spends the same Argon2 work as a wrong-password verify (no enumeration).
        let h = dummy_hash();
        assert!(h.starts_with("$argon2"));
        assert!(PasswordHash::new(h).is_ok());
        assert!(!verify_password("anything", h)); // exercises the full verify path
    }

    #[test]
    fn distinct_salts_make_distinct_hashes() {
        let a = hash_password("same").unwrap();
        let b = hash_password("same").unwrap();
        assert_ne!(a, b); // random salt per hash
        assert!(verify_password("same", &a) && verify_password("same", &b));
    }

    #[test]
    fn session_login_round_trip() {
        let session = Session::empty();
        assert_eq!(session.current_user_id_as::<i64>(), None);
        session.log_in(42);
        assert_eq!(session.current_user_id_as::<i64>(), Some(42));
        session.log_out();
        assert_eq!(session.current_user_id_as::<i64>(), None);
    }

    #[test]
    fn golden_log_in_writes_the_v0_17_session_text() {
        // i64 bytes are frozen: the same key, the same decimal text.
        let session = Session::empty();
        session.log_in(42);
        assert_eq!(session.get("_rush_user_id").as_deref(), Some("42"));
        // …and a value written by v0.17-era code reads back through the accessor.
        let v017 = Session::empty();
        v017.put("_rush_user_id", "42");
        assert_eq!(v017.current_user_id_as::<i64>(), Some(42));
    }

    // K8 goldens: cookies minted by the v0.17.0 `log_in(42)` / `log_in_revocable(42, 3)` (4c85fab),
    // signed with a fixed secret and a far-future expiry. K7's own golden signed with HEAD's code;
    // these bytes come from the base.
    mod golden_cookie {
        use super::*;
        use onrush_orm::{Changeset, Repo, toasty};

        const SECRET: &str = "k8-golden-secret-key-base-0000000000000000";
        const COOKIE_LOGIN_42: &str = "eyJkIjp7Il9ydXNoX3VzZXJfaWQiOiI0MiJ9LCJlIjoxMTc5MjIzNzg0MH0.t4LlDYOIOsSGPq2BpP-WAjsmPJicQnNhRxXDARgxjlk";
        const COOKIE_REVOCABLE_42_V3: &str = "eyJkIjp7Il9ydXNoX2F1dGhfdmVyc2lvbiI6IjMiLCJfcnVzaF91c2VyX2lkIjoiNDIifSwiZSI6MTE3OTIyMzc4NDB9.eor5YEv4USyT3yqdotZYv9KWeqO92uUu_F4qSaTvSqc";

        // `i64` is the subject of the two database tests below (a v0.17 cookie names user 42,
        // an integer; a uuid session reaches an integer-keyed app), so `User` stays `i64`
        // and runs on the `TEST_DATABASE_URL` backend; CI's postgres job runs them serially.
        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        #[table = "u1b_golden_users"]
        struct User {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_hash: String,
            #[rush(private)]
            auth_version: Option<i64>,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }

        #[test]
        fn a_v0_17_login_cookie_reads_back_as_user_42() {
            let session = Session::verify(COOKIE_LOGIN_42, SECRET);
            assert_eq!(session.current_user_id_as::<i64>(), Some(42));
            assert_eq!(session.session_auth_version(), 0);
            let revocable = Session::verify(COOKIE_REVOCABLE_42_V3, SECRET);
            assert_eq!(revocable.current_user_id_as::<i64>(), Some(42));
            assert_eq!(revocable.session_auth_version(), 3);
            // The bytes bind to the secret.
            assert_eq!(
                Session::verify(COOKIE_LOGIN_42, "other").current_user_id_as::<i64>(),
                None
            );
        }

        #[test]
        fn log_in_writes_the_same_session_data_the_v0_17_cookie_carried() {
            // Compare the session *data* (the cookie's expiry is absolute, so the bytes of a
            // fresh cookie differ): same keys, same text.
            let fresh = Session::empty();
            fresh.log_in(42);
            let golden = Session::verify(COOKIE_LOGIN_42, SECRET);
            assert_eq!(fresh.get("_rush_user_id"), golden.get("_rush_user_id"));
            let fresh = Session::empty();
            fresh.log_in_revocable(42, 3);
            let golden = Session::verify(COOKIE_REVOCABLE_42_V3, SECRET);
            assert_eq!(fresh.get("_rush_user_id"), golden.get("_rush_user_id"));
            assert_eq!(
                fresh.get("_rush_auth_version"),
                golden.get("_rush_auth_version")
            );
        }

        #[tokio::test]
        async fn a_v0_17_cookie_resolves_through_current_user() {
            let Some(repo) = test_support::connect_i64(|| Repo::builder().register::<User>()).await
            else {
                return;
            };
            test_support::reset(&repo, &["u1b_golden_users"]).await;
            let mut last = None;
            for n in 1..=42 {
                last = Some(
                    repo.create_with::<User>(
                        Changeset::new()
                            .put(User::EMAIL, format!("u{n}@example.test"))
                            .put(User::PASSWORD_HASH, "x")
                            .put(User::AUTH_VERSION, 3i64),
                    )
                    .await
                    .unwrap(),
                );
            }
            assert_eq!(last.unwrap().id, 42);

            // The revocable cookie (version 3) matches user 42's version 3.
            let session = Session::verify(COOKIE_REVOCABLE_42_V3, SECRET);
            let user = current_user::<User>(&repo, &session).await.unwrap();
            assert_eq!(user.map(|u| u.email), Some("u42@example.test".to_string()));
            // A plain login (version 0) is behind version 3: logged out.
            let stale = Session::verify(COOKIE_LOGIN_42, SECRET);
            assert!(current_user::<User>(&repo, &stale).await.unwrap().is_none());
        }

        // The i64 direction of the K8 behaviour change: a uuid session reaching an i64-keyed
        // app is no user of it, and is now cleared rather than left in place.
        #[tokio::test]
        async fn a_uuid_session_in_an_i64_app_is_anonymous_and_logged_out() {
            let Some(repo) = test_support::connect_i64(|| Repo::builder().register::<User>()).await
            else {
                return;
            };
            test_support::reset(&repo, &["u1b_golden_users"]).await;
            repo.create_with::<User>(
                Changeset::new()
                    .put(User::EMAIL, "u1@example.test")
                    .put(User::PASSWORD_HASH, "x"),
            )
            .await
            .unwrap();

            let foreign = Session::empty();
            foreign.log_in(
                "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60"
                    .parse::<onrush_orm::uuid::Uuid>()
                    .unwrap(),
            );
            assert!(foreign.is_logged_in());
            assert!(
                current_user::<User>(&repo, &foreign)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                !foreign.is_logged_in(),
                "a wrong-kind session must be logged out"
            );
        }
    }

    #[test]
    fn log_out_cycles_the_whole_session() {
        // Logout must renew the session like login does: the pre-logout CSRF token
        // and app-stashed keys must not survive onto a shared machine's next user.
        let session = Session::empty();
        session.log_in(42);
        let csrf_before = session.csrf_token();
        session.put("app:theme", "dark");

        session.log_out();

        assert_eq!(session.current_user_id_as::<i64>(), None);
        assert_eq!(session.get("app:theme"), None);
        // The old token is dead (nothing stored to verify against)…
        assert!(!session.verify_csrf(&csrf_before));
        // …and the next form gets a freshly generated one.
        assert_ne!(session.csrf_token(), csrf_before);
        // Cycling always dirties, so a fresh (empty) cookie is actually issued.
        assert!(session.is_dirty());
    }

    // An end-to-end test: a login route writes the signed session, and a protected
    // route guarded by `RequireUser` is 401 without it and 200 with it. The
    // TestClient's cookie jar carries the signed session like a browser would.
    mod integration {
        use super::*;
        use axum::Router;
        use axum::middleware::from_fn_with_state;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use onrush_core::Config;
        use onrush_orm::{Repo, Resource, toasty};
        use onrush_pubsub::PubSub;
        use onrush_test::TestClient;
        use onrush_web::AppState;
        use onrush_web::middleware::browser_pipeline;

        #[derive(toasty::Model, Resource)]
        struct Marker {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            name: String,
        }

        async fn login(session: Session) -> impl IntoResponse {
            session.log_in(42);
            (StatusCode::OK, "logged in")
        }

        async fn me(RequireUser(uid): RequireUser) -> impl IntoResponse {
            (StatusCode::OK, uid.to_string())
        }

        async fn client() -> TestClient {
            let repo = Repo::builder()
                .register::<Marker>()
                .connect("sqlite::memory:")
                .await
                .unwrap();
            repo.sync_schema().await.unwrap();
            let state = AppState::new(&Config::for_test(), repo, PubSub::new());
            let router = Router::new()
                .route("/login", get(login))
                .route("/me", get(me))
                .layer(from_fn_with_state(state.clone(), browser_pipeline));
            TestClient::new(router, state)
        }

        #[tokio::test]
        async fn require_user_guards_a_route() {
            let client = client().await;

            // Unauthenticated → 401.
            client.get("/me").await.assert_status(401);

            // Log in → the signed session cookie lands in the jar.
            client.get("/login").await.assert_ok();

            // With the cookie → 200, and the protected route sees the user id.
            let resp = client.get("/me").await;
            resp.assert_ok();
            assert_eq!(resp.text(), "42");
        }
    }

    // The browser-flavored guard: `CurrentUser<U>` loads the logged-in user or
    // 303-redirects anonymous visitors to the login page; a stale user id (the row
    // is gone) is logged out instead of redirect-looping.
    mod current_user_guard {
        use super::*;
        use axum::Router;
        use axum::middleware::from_fn_with_state;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use onrush_core::Config;
        use onrush_orm::{Changeset, Repo, toasty};
        use onrush_pubsub::PubSub;
        use onrush_test::TestClient;
        use onrush_web::AppState;
        use onrush_web::middleware::browser_pipeline;
        use std::collections::BTreeMap;

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct User {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_hash: String,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
        }

        async fn login(session: Session) -> impl IntoResponse {
            session.log_in(1);
            (StatusCode::OK, "logged in")
        }

        async fn dashboard(CurrentUser(user): CurrentUser<User>) -> impl IntoResponse {
            (StatusCode::OK, user.email.clone())
        }

        async fn client() -> Option<(TestClient, Repo)> {
            let repo = test_support::connect_i64(|| Repo::builder().register::<User>()).await?;
            test_support::reset(&repo, &["users"]).await;
            let mut params = BTreeMap::new();
            params.insert("email".to_string(), "guard@example.com".to_string());
            repo.create_with::<User>(
                Changeset::new()
                    .cast(&params, User::EMAIL)
                    .put(User::PASSWORD_HASH, hash_password("hunter2!").unwrap()),
            )
            .await
            .unwrap();
            let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
            let router = Router::new()
                .route("/login", get(login))
                .route("/dashboard", get(dashboard))
                .layer(from_fn_with_state(state.clone(), browser_pipeline));
            Some((TestClient::new(router, state), repo))
        }

        #[tokio::test]
        async fn anonymous_browsers_are_redirected_to_login() {
            let Some((client, _repo)) = client().await else {
                return;
            };
            let resp = client.get("/dashboard").await;
            resp.assert_status(303);
            assert_eq!(resp.header("location"), Some(User::LOGIN_PATH));
        }

        #[tokio::test]
        async fn logged_in_users_get_the_page_and_their_record() {
            let Some((client, _repo)) = client().await else {
                return;
            };
            client.get("/login").await.assert_ok();
            let resp = client.get("/dashboard").await;
            resp.assert_ok();
            assert_eq!(resp.text(), "guard@example.com");
        }

        #[tokio::test]
        async fn a_stale_user_id_is_logged_out_not_looped() {
            let Some((client, repo)) = client().await else {
                return;
            };
            client.get("/login").await.assert_ok();
            // The account disappears while the session still points at it.
            assert!(repo.destroy::<User>(1).await.unwrap());
            client.get("/dashboard").await.assert_status(303);
            // The stale login was cleared: the *login redirect* page sees no user.
            // (A second visit still redirects — but from "anonymous", not a loop
            // through a dangling id.)
            client.get("/dashboard").await.assert_status(303);
        }
    }

    // Session revocation (M-38): a `User` with an `auth_version` column whose
    // `AuthUser::auth_version` override opts in. Bumping the stored version invalidates
    // every cookie minted at the old one, the next time it loads through `CurrentUser`.
    mod revocation {
        use super::*;
        use axum::Router;
        use axum::extract::State;
        use axum::middleware::from_fn_with_state;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use onrush_core::Config;
        use onrush_orm::{Changeset, Repo, toasty};
        use onrush_pubsub::PubSub;
        use onrush_test::TestClient;
        use onrush_web::AppState;
        use onrush_web::middleware::browser_pipeline;
        use std::collections::BTreeMap;

        #[derive(Clone, toasty::Model, onrush_orm::Resource)]
        struct User {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_hash: String,
            // Nullable so INSERTs needn't set it; `None` reads back as version 0.
            #[rush(private)]
            auth_version: Option<i64>,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }

        // Log in at the user's *current* version, the way `rush gen auth` generates it.
        async fn login(State(state): State<AppState>, session: Session) -> impl IntoResponse {
            let user = state.repo().fetch::<User>(1).await.unwrap().unwrap();
            session.log_in_revocable(1, user.auth_version());
            (StatusCode::OK, "logged in")
        }

        async fn dashboard(CurrentUser(user): CurrentUser<User>) -> impl IntoResponse {
            (StatusCode::OK, user.email.clone())
        }

        // Guarded with the `current_user` HELPER (not the CurrentUser extractor), the
        // way a fixed-signature Controller action would — it must honor revocation too.
        async fn profile(State(state): State<AppState>, session: Session) -> impl IntoResponse {
            match current_user::<User>(state.repo(), &session).await.unwrap() {
                Some(user) => (StatusCode::OK, user.email.clone()),
                None => (StatusCode::UNAUTHORIZED, "anon".to_string()),
            }
        }

        // The footgun path: a plain `log_in` that stamps NO auth version.
        async fn login_plain(session: Session) -> impl IntoResponse {
            session.log_in(1);
            (StatusCode::OK, "logged in (plain)")
        }

        async fn client() -> Option<(TestClient, Repo)> {
            let repo = test_support::connect_i64(|| Repo::builder().register::<User>()).await?;
            test_support::reset(&repo, &["users"]).await;
            let mut params = BTreeMap::new();
            params.insert("email".to_string(), "revoke@example.com".to_string());
            repo.create_with::<User>(
                Changeset::new()
                    .cast(&params, User::EMAIL)
                    .put(User::PASSWORD_HASH, hash_password("hunter2!").unwrap()),
            )
            .await
            .unwrap();
            let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
            let router = Router::new()
                .route("/login", get(login))
                .route("/login_plain", get(login_plain))
                .route("/dashboard", get(dashboard))
                .route("/profile", get(profile))
                .layer(from_fn_with_state(state.clone(), browser_pipeline));
            Some((TestClient::new(router, state), repo))
        }

        #[tokio::test]
        async fn bumping_the_auth_version_logs_every_session_out() {
            let Some((client, repo)) = client().await else {
                return;
            };
            // Log in at version 0 and reach the protected page.
            client.get("/login").await.assert_ok();
            client.get("/dashboard").await.assert_ok();

            // Revoke everywhere: the live cookie (version 0) is now behind the user (1).
            let next = revoke_sessions::<User>(&repo, 1).await.unwrap();
            assert_eq!(next, 1);
            client.get("/dashboard").await.assert_status(303);
            // The stale login was cleared, so it stays out (anonymous, not a loop).
            client.get("/dashboard").await.assert_status(303);

            // A fresh login mints a cookie at the new version and works again.
            client.get("/login").await.assert_ok();
            client.get("/dashboard").await.assert_ok();
        }

        #[tokio::test]
        async fn revoke_sessions_is_idempotently_incrementing() {
            let Some((_client, repo)) = client().await else {
                return;
            };
            assert_eq!(revoke_sessions::<User>(&repo, 1).await.unwrap(), 1);
            assert_eq!(revoke_sessions::<User>(&repo, 1).await.unwrap(), 2);
            // A missing user is a not-found error, not a silent no-op.
            assert!(revoke_sessions::<User>(&repo, 999).await.is_err());
        }

        // The revocation gate must fire in the `current_user` HELPER too, not only the
        // CurrentUser extractor — otherwise Controller actions guarded with it bypass it.
        #[tokio::test]
        async fn current_user_helper_enforces_revocation() {
            let Some((client, repo)) = client().await else {
                return;
            };
            client.get("/login").await.assert_ok();
            client
                .get("/profile")
                .await
                .assert_ok()
                .assert_text_contains("revoke@example.com");

            revoke_sessions::<User>(&repo, 1).await.unwrap();
            // The helper now reports anonymous (401), same as CurrentUser 303s.
            client.get("/profile").await.assert_status(401);
        }

        // A plain `log_in` (no version stamped) on a user already past version 0 is
        // fail-closed: locked out of protected routes until a revocable login re-stamps.
        #[tokio::test]
        async fn plain_log_in_on_a_bumped_user_is_locked_out() {
            let Some((client, repo)) = client().await else {
                return;
            };
            revoke_sessions::<User>(&repo, 1).await.unwrap(); // version → 1

            client.get("/login_plain").await.assert_ok(); // stamps no version (reads 0)
            client.get("/dashboard").await.assert_status(303); // 0 != 1 → locked out

            client.get("/login").await.assert_ok(); // revocable login stamps version 1
            client.get("/dashboard").await.assert_ok();
        }

        // The bump is monotonic: it reads the current value and advances *past* it,
        // never regressing to a small counter (the `WHERE auth_version < target` guard).
        #[tokio::test]
        async fn revoke_advances_past_the_current_version() {
            let Some((_client, repo)) = client().await else {
                return;
            };
            repo.update_with::<User>(1, Changeset::new().put(User::AUTH_VERSION, 50))
                .await
                .unwrap();
            assert_eq!(revoke_sessions::<User>(&repo, 1).await.unwrap(), 51);
        }

        // Issue #187: `onrush_web::authz::actor_from_session_checked`, backed by
        // `SessionRevocationVerifier<User>`, closes the *stolen session cookie* gap
        // `revoke_sessions` alone can't reach for callers that resolve an `Actor` straight
        // from the cookie (never loading the `User` row, unlike `CurrentUser`/`current_user`
        // above — this is the same revocation check, reached from a different entry point).
        mod checked_actor_resolution {
            use super::*;
            use onrush_core::Actor;
            use onrush_web::SharedSessionAuthVerifier;
            use onrush_web::authz::actor_from_session_checked;
            use std::sync::Arc;

            fn install_verifier(state: AppState) -> AppState {
                state
                    .manage(Arc::new(SessionRevocationVerifier::<User>::new())
                        as SharedSessionAuthVerifier)
            }

            /// The test that matters, end to end: a session cookie minted (via
            /// `log_in_revocable`, the way `rush gen auth` generates login) *before*
            /// `revoke_sessions` runs must resolve to `Actor::Anonymous`, not `Actor::User`,
            /// once replayed *after* it — with no HTTP round trip involved, this is
            /// `actor_from_session_checked` alone, the primitive every session-resolving
            /// caller (`actor_from_request`, the MCP built-in AS, MCP session-authenticated
            /// tool calls) now goes through.
            #[tokio::test]
            async fn a_session_minted_before_revocation_is_rejected_after_it() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let state = install_verifier(AppState::new(
                    &Config::for_test(),
                    repo.clone(),
                    PubSub::new(),
                ));

                let session = Session::empty();
                let user = repo.fetch::<User>(1).await.unwrap().unwrap();
                session.log_in_revocable(1, user.auth_version());

                // Before the password change: the session is exactly as good as its cookie.
                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::user(1)
                );

                // The password change: bump the counter, same call an app makes.
                revoke_sessions::<User>(&repo, 1).await.unwrap();

                // The *same* signed session cookie, replayed after the revocation, must no
                // longer authenticate — this is the whole property #187 exists for.
                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::Anonymous,
                    "a session minted before revoke_sessions must be rejected after it"
                );
            }

            /// K7: the verifier sits behind a type-erased id. A session naming a user of another
            /// kind than the model's key (a uuid cookie reaching an i64-keyed app, as happens
            /// between two apps on localhost) cannot be this model's user, so it is rejected
            /// rather than looked up as something else.
            #[tokio::test]
            async fn a_session_of_another_id_kind_is_rejected() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let state = install_verifier(AppState::new(
                    &Config::for_test(),
                    repo.clone(),
                    PubSub::new(),
                ));
                let uuid: onrush_core::uuid::Uuid =
                    "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60".parse().unwrap();
                let session = Session::empty();
                session.put_user_id(uuid);
                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::Anonymous
                );
                assert!(onrush_web::authz::session_revoked(&session, &state).await);
            }

            /// `revoke_sessions_and_notify` must do everything `revoke_sessions` does — the
            /// bump is the revocation; the broadcast only changes when sockets notice. A
            /// version of this that published without writing (or wrote without publishing and
            /// was assumed to be immediate) is the failure worth pinning.
            #[tokio::test]
            async fn revoke_and_notify_bumps_and_announces() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
                let mut listener = state
                    .pubsub()
                    .subscribe(onrush_web::authz::credential_revoked_topic(1));

                let target = revoke_sessions_and_notify::<User>(&state, 1).await.unwrap();

                // Bumped, exactly as the plain call would have.
                let user = repo.fetch::<User>(1).await.unwrap().unwrap();
                assert_eq!(user.auth_version(), target);

                // …and announced, so open connections re-check now instead of in 30 seconds.
                assert!(
                    listener.try_recv().unwrap().is_some(),
                    "revoke_sessions_and_notify must publish on the user's revocation topic"
                );
            }

            /// `shared()` must land in the slot `actor_from_session_checked` actually reads.
            /// The two spellings — the constructor and the hand-written cast `install_verifier`
            /// uses above — have to stay interchangeable, because the cast is what every app
            /// written before the constructor existed still has; and the *third* spelling
            /// (`Arc::new(...)` with no cast at all) has to keep being the one that silently
            /// installs nothing, since that is the outcome `shared()` exists to make
            /// unreachable rather than to detect.
            #[tokio::test]
            async fn shared_installs_where_the_lookup_looks() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let session = Session::empty();
                let user = repo.fetch::<User>(1).await.unwrap().unwrap();
                session.log_in_revocable(1, user.auth_version());
                revoke_sessions::<User>(&repo, 1).await.unwrap();

                let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new())
                    .manage(SessionRevocationVerifier::<User>::shared());
                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::Anonymous,
                    "SessionRevocationVerifier::<T>::shared() must be found by the lookup"
                );

                // The un-cast Arc: stored under `Arc<SessionRevocationVerifier<User>>`, which
                // nothing looks up. Pinned deliberately — if this ever starts rejecting, the
                // TypeId keying changed and the pitfall the constructor guards is gone.
                let unfound = AppState::new(&Config::for_test(), repo.clone(), PubSub::new())
                    .manage(Arc::new(SessionRevocationVerifier::<User>::new()));
                assert_eq!(
                    actor_from_session_checked(&session, &unfound).await,
                    Actor::user(1),
                    "an un-cast Arc is stored under its own type and never consulted"
                );
            }

            /// With no verifier installed, `actor_from_session_checked` must keep resolving a
            /// revoked session as authenticated — the opt-in contract: an app that doesn't
            /// `.manage()` a verifier gets today's (unsafe, but unchanged) behavior, not a
            /// silent new rejection.
            #[tokio::test]
            async fn without_an_installed_verifier_revocation_is_not_enforced_here() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());

                let session = Session::empty();
                let user = repo.fetch::<User>(1).await.unwrap().unwrap();
                session.log_in_revocable(1, user.auth_version());
                revoke_sessions::<User>(&repo, 1).await.unwrap();

                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::user(1),
                    "opt-in only: no SharedSessionAuthVerifier managed means no behavior change"
                );
            }

            /// A session naming a user id that no longer exists (a deleted account) must fail
            /// closed — `Actor::Anonymous`, not a panic and not treating "no row" as "no
            /// opinion, let it through."
            #[tokio::test]
            async fn a_session_for_a_deleted_user_fails_closed() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let state = install_verifier(AppState::new(
                    &Config::for_test(),
                    repo.clone(),
                    PubSub::new(),
                ));

                let session = Session::empty();
                session.log_in_revocable(1, 0);
                repo.destroy::<User>(1).await.unwrap();

                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::Anonymous
                );
            }

            /// A session for an *unrelated* still-live user is unaffected by someone else's
            /// revocation — the verifier is scoped per user id, not a blanket kill switch.
            #[tokio::test]
            async fn an_unrelated_users_session_is_unaffected() {
                let Some((_client, repo)) = client().await else {
                    return;
                };
                let mut params = std::collections::BTreeMap::new();
                params.insert("email".to_string(), "second@example.com".to_string());
                repo.create_with::<User>(
                    Changeset::new()
                        .cast(&params, User::EMAIL)
                        .put(User::PASSWORD_HASH, hash_password("hunter2!").unwrap()),
                )
                .await
                .unwrap();
                let state = install_verifier(AppState::new(
                    &Config::for_test(),
                    repo.clone(),
                    PubSub::new(),
                ));

                let session = Session::empty();
                session.log_in_revocable(2, 0);

                revoke_sessions::<User>(&repo, 1).await.unwrap(); // revoke user 1, not 2

                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::user(2)
                );
            }

            /// The tripwire for `SessionRevocationVerifier::verify`'s `Err` arm: flip that
            /// arm's `false` to `true` (fail-*open* on a lookup error instead of fail-closed)
            /// and this must fail. Nothing else in the suite notices — the fake verifiers
            /// used elsewhere (`onrush-web`'s matrix, `onrush-mcp`'s `RevocationList`) prove
            /// `actor_from_session_checked` honors whatever a verifier *returns*; they say
            /// nothing about what the real, `Repo`-backed verifier returns when the lookup
            /// itself errors, because none of them can make `Repo::fetch` fail. This one
            /// does, by never syncing the schema: `.register::<User>()` succeeds, so
            /// `ensure_registered` passes, but the `users` table was never created, so
            /// `repo.fetch::<User>(1)` returns `Err("no such table")` rather than `Ok(_)`.
            #[tokio::test]
            async fn a_lookup_error_is_rejected_not_waved_through() {
                let Some(repo) =
                    test_support::connect_i64(|| Repo::builder().register::<User>()).await
                else {
                    return;
                };
                // Deliberately no `repo.sync_schema().await`; the table is dropped instead
                // (a shared PostgreSQL database may still hold it from an earlier test) — so
                // `users` doesn't exist and the fetch below errors instead of `Ok(None)`.
                {
                    let mut conn = repo.db().connection().await.unwrap();
                    onrush_orm::toasty::sql::statement("DROP TABLE IF EXISTS users".to_string())
                        .exec(&mut conn)
                        .await
                        .unwrap();
                }
                assert!(repo.fetch::<User>(1).await.is_err());

                let state = install_verifier(AppState::new(
                    &Config::for_test(),
                    repo.clone(),
                    PubSub::new(),
                ));

                let session = Session::empty();
                session.log_in_revocable(1, 0);

                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::Anonymous,
                    "a Repo error must fail closed, not be treated as \"no opinion, let it through\""
                );
            }

            /// Cheaper variant of the same tripwire: skip `.register::<User>()` entirely, so
            /// `Repo::fetch`'s `ensure_registered` check fails before a connection is even
            /// opened — no schema, no table, no I/O at all on the error path. Same assertion,
            /// different error origin; both must fail closed through the same `Err` arm.
            #[tokio::test]
            async fn an_unregistered_model_is_rejected_not_waved_through() {
                let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
                // No `.register::<User>()` — `ensure_registered` errors before any I/O.
                assert!(repo.fetch::<User>(1).await.is_err());

                let state = install_verifier(AppState::new(
                    &Config::for_test(),
                    repo.clone(),
                    PubSub::new(),
                ));

                let session = Session::empty();
                session.log_in_revocable(1, 0);

                assert_eq!(
                    actor_from_session_checked(&session, &state).await,
                    Actor::Anonymous,
                    "a Repo error must fail closed, not be treated as \"no opinion, let it through\""
                );
            }
        }
    }

    // End-to-end: register a user (private password hash, set via create_with), then
    // authenticate by email through `Repo::find_by` — no app-side query needed.
    mod auth_flow {
        use super::*;
        use onrush_orm::{Changeset, Repo, toasty};
        use std::collections::BTreeMap;

        #[derive(toasty::Model, onrush_orm::Resource)]
        struct User {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_hash: String,
        }
        impl AuthUser for User {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
        }

        #[tokio::test]
        async fn authenticate_by_email() {
            let Some(repo) = test_support::connect_i64(|| Repo::builder().register::<User>()).await
            else {
                return;
            };
            test_support::reset(&repo, &["users"]).await;

            let mut params = BTreeMap::new();
            params.insert("email".to_string(), "a@b.com".to_string());
            // The hash is set server-side with `put` — a private field can't be
            // mass-assigned via `cast`.
            repo.create_with::<User>(
                Changeset::new()
                    .cast(&params, User::EMAIL)
                    .put(User::PASSWORD_HASH, hash_password("hunter2").unwrap()),
            )
            .await
            .unwrap();

            // Correct credentials return the user…
            assert!(
                authenticate::<User>(&repo, "a@b.com", "hunter2")
                    .await
                    .unwrap()
                    .is_some()
            );
            // …a wrong password or an unknown email return None (indistinguishably).
            assert!(
                authenticate::<User>(&repo, "a@b.com", "wrong")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                authenticate::<User>(&repo, "nobody@x.com", "hunter2")
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        /// Issue #29: the DB lookup's own hit/miss timing (not just the Argon2 step)
        /// must not leak whether `identity` exists. Every branch — unknown email,
        /// known email + wrong password, known email + right password — takes at
        /// least [`AUTH_TIMING_FLOOR`], which is what actually guarantees
        /// indistinguishability in production: a `sleep` floor can only make a call
        /// *slower*, never faster, so this assertion holds under any load.
        ///
        /// Deliberately NOT asserted here: a tight bound on the *gap* between two
        /// branches' measured wall-clock times. `cargo test` runs this suite's other
        /// Argon2-heavy tests concurrently, and Argon2 is intentionally CPU/memory
        /// hard — under real contention two sequential calls in this test can land
        /// on opposite sides of a scheduling hiccup and differ by hundreds of
        /// milliseconds despite doing identical work, with nothing to do with the
        /// code path. That's test-harness noise, not a production timing leak (a
        /// real request isn't racing this test suite for CPU) — an earlier version
        /// of this test asserted the gap and was flaky in CI for exactly this reason.
        #[tokio::test]
        async fn every_branch_is_floored_to_the_same_minimum_duration() {
            let Some(repo) = test_support::connect_i64(|| Repo::builder().register::<User>()).await
            else {
                return;
            };
            test_support::reset(&repo, &["users"]).await;

            let mut params = BTreeMap::new();
            params.insert("email".to_string(), "a@b.com".to_string());
            repo.create_with::<User>(
                Changeset::new()
                    .cast(&params, User::EMAIL)
                    .put(User::PASSWORD_HASH, hash_password("hunter2").unwrap()),
            )
            .await
            .unwrap();

            let time_call = |identity: &'static str, password: &'static str| {
                let repo = repo.clone();
                async move {
                    let started = Instant::now();
                    let _ = authenticate::<User>(&repo, identity, password).await;
                    started.elapsed()
                }
            };

            // `dummy_hash()` lazily hashes its placeholder password on first use
            // (`OnceLock`) — the very first call to the "unknown identity" branch in
            // the whole process pays that one-time cost *in addition to* the verify,
            // which would otherwise show up here as a spurious ~2x outlier unrelated
            // to per-request identity-existence timing. Warm it up before measuring.
            let _ = time_call("warmup-unrelated@example.com", "warmup").await;

            let unknown = time_call("nobody@x.com", "hunter2").await;
            let wrong_password = time_call("a@b.com", "wrong").await;
            let correct = time_call("a@b.com", "hunter2").await;

            for elapsed in [unknown, wrong_password, correct] {
                assert!(
                    elapsed >= AUTH_TIMING_FLOOR,
                    "branch returned before the timing floor: {elapsed:?}"
                );
            }
        }
    }
}
