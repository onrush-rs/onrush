//! Authorization for generated resource APIs.
//!
//! rush's generated APIs — `onrush-json`'s JSON CRUD and `onrush-mcp`'s `Mcp::resource` tools — don't
//! ship their own access rules. Instead they consult a [`Policy`] you provide. To keep
//! those APIs **secure by default**, an API mounted *without* a policy denies every
//! request: you either install a real [`Policy`] as an axum `Extension`, or opt into a
//! deliberately public API with [`AllowAll`].
//!
//! ```ignore
//! use onrush_web::authz::{shared, Action, AuthzContext, Policy, ResourceRef};
//! use onrush_core::{AnyId, Error, Result};
//!
//! struct LoggedIn;
//! #[async_trait::async_trait]
//! impl Policy for LoggedIn {
//!     async fn authorize(&self, ctx: &AuthzContext<'_>, _res: ResourceRef, _a: Action, _id: Option<AnyId>)
//!         -> Result<()>
//!     {
//!         // The actor says *who* is asking — no string-digging in the session.
//!         // `res.is::<Post>()` says *which resource*, checked by the compiler.
//!         if ctx.actor.is_authenticated() { Ok(()) }
//!         else { Err(Error::unauthorized("login required")) }
//!     }
//! }
//!
//! // JsonApi::new().resource::<Post>("/api/posts").into_router().layer(Extension(shared(LoggedIn)))
//! ```

use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use axum::http::header;

use onrush_core::{Error, Result};
use onrush_orm::{Repo, Resource, ResourceSchema};

pub use onrush_core::Actor;

use crate::session::{Session, USER_ID_KEY};
use crate::state::AppState;

/// Resolve the [`Actor`] from a request's session: a logged-in user id under
/// [`USER_ID_KEY`] yields [`Actor::User`], otherwise [`Actor::Anonymous`]. The value is read with
/// [`Session::user_any_id`]: an integer, or a uuid in canonical lowercase hyphenated form; any
/// other text is anonymous. (The trusted
/// [`Actor::System`] is never produced from a request — set it explicitly in code.)
///
/// Trusts the cookie's user id as-is: it does **not** consult an app-level
/// session-revocation counter, so a session minted before a `revoke_sessions` call (a
/// password change, say) still resolves to that user afterward. Reach for this directly only where
/// there is no [`AppState`] to consult (building an [`AuthzContext`] by hand) or where that
/// staleness is acceptable. Wherever an `AppState` is in reach, prefer
/// [`actor_from_session_checked`] (or `conn.actor()`). It behaves identically when no
/// [`SessionAuthVerifier`] is installed and rejects a revoked session once one is (see its
/// docs, and `onrush_auth::SessionRevocationVerifier` for the ready-made implementation).
pub fn actor_from_session_unchecked(session: &Session) -> Actor {
    match session.user_any_id() {
        Some(id) => Actor::user(id),
        None => Actor::Anonymous,
    }
}

/// The `Authorization: Bearer <token>` header's token, if present and non-empty
/// (the scheme is matched case-insensitively — `Bearer`, `bearer`, `BEARER`,
/// … — per RFC 6750 §2.1, which specifies the scheme name is case-insensitive
/// even though the *token68* value that follows is not). `None` for a missing
/// header, a different scheme (e.g. `Basic`), or a blank token.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

/// Verifies a presented bearer token against however an app stores its API tokens,
/// returning the token owner's user id. Apps don't implement this directly —
/// `onrush-auth`'s `api_token` module provides a ready-made `ApiTokenRecord`-backed
/// implementation; this trait exists so [`actor_from_request`] can resolve a token
/// without `onrush-web` depending on `onrush-auth` (auth is an opt-in extension
/// crate, not a hard dependency of the web layer).
///
/// Install one with [`AppState::manage`] as a [`SharedBearerVerifier`] at boot; a
/// request whose bearer token doesn't verify (or when no verifier is managed at
/// all) resolves to [`Actor::Anonymous`], the same as a request with no token —
/// an invalid token is never silently treated as "check the session instead."
#[async_trait::async_trait]
pub trait BearerVerifier: Send + Sync + 'static {
    /// The presented token's owner user id (an [`AnyId`]: `row.user_id.into()` for an `i64` or a
    /// `Uuid`), or `None` if it doesn't verify
    /// (unknown, revoked, expired, malformed) — **or if verification itself
    /// failed** (e.g. a database error on the lookup). This is fail-closed
    /// by design (a broken verifier must never accidentally authenticate),
    /// but it means the two cases read identically to a caller: a real
    /// outage and an actually-invalid token both surface as "every bearer
    /// request is anonymous," with nothing in the `Actor` to tell them
    /// apart. An implementation that wants that distinguishable for
    /// operators should log the error internally before returning `None` —
    /// `onrush_auth::api_token::ApiTokenVerifier` does this.
    async fn verify(&self, repo: &Repo, token: &str) -> Option<AnyId>;
}

/// A thread-safe, shareable [`BearerVerifier`] — what you pass to [`AppState::manage`].
pub type SharedBearerVerifier = Arc<dyn BearerVerifier>;

/// Consulted by [`actor_from_session_checked`] to reject a session cookie an
/// app-level revocation mechanism has invalidated **since it was minted** — the
/// stolen-cookie gap [`actor_from_session_unchecked`] cannot close on its own, because a
/// signed session cookie is a stateless, self-verifying value with nothing in
/// it to say whether it's since been revoked (issue #187). Apps don't
/// implement this directly — `onrush-auth`'s `SessionRevocationVerifier`
/// provides a ready-made implementation backed by its `auth_version` counter
/// (the one `revoke_sessions` bumps on a password change); this trait exists
/// purely so [`actor_from_session_checked`] can consult it without
/// `onrush-web` depending on `onrush-auth` (auth is an opt-in extension crate,
/// not a hard dependency of the web layer — the same reason [`BearerVerifier`]
/// is a trait rather than a direct call).
///
/// Install one with [`AppState::manage`] as a [`SharedSessionAuthVerifier`] at
/// boot. **No verifier installed at all is not "fail closed" — it's "the app
/// hasn't opted in,"** and [`actor_from_session_checked`] then behaves exactly
/// like [`actor_from_session_unchecked`] always has: zero behavior change, zero added
/// cost, for every app that doesn't install one.
#[async_trait::async_trait]
pub trait SessionAuthVerifier: Send + Sync + 'static {
    /// Is `user_id`'s session (the id the signed cookie names, of whichever kind: `Int` or `Uuid`;
    /// an implementation backed by one key type converts with `T::try_from(user_id)` and answers
    /// `false` for the other kind) still valid —
    /// i.e. not revoked since the cookie was minted? `false` for a confirmed
    /// revocation **and** for any lookup failure (e.g. a database error) —
    /// fail-closed by design, mirroring [`BearerVerifier::verify`]'s "an
    /// unverifiable credential is never silently authenticated" contract.
    /// `session` is the full session (not just `user_id`) so an implementation
    /// can read back whatever revocation-epoch value it stamped there at login
    /// (`onrush_auth::SessionRevocationVerifier` reads
    /// `SessionAuth::session_auth_version`).
    async fn verify(&self, repo: &Repo, user_id: AnyId, session: &Session) -> bool;

    /// The revocation epoch `session` was minted at, for stamping into a credential that
    /// outlives the session — `onrush-mcp`'s built-in OAuth access/refresh tokens call this at
    /// the moment the user authorizes, and carry the value. `None` (the default) means "this
    /// verifier has no epoch to give": a token minted then cannot be checked later, so
    /// [`token_epoch_is_current`] rejects it (fail closed).
    /// `onrush_auth::SessionRevocationVerifier` returns the session's `auth_version`.
    fn revocation_epoch(&self, _session: &Session) -> Option<i64> {
        None
    }

    /// Is `epoch` — a value [`revocation_epoch`](Self::revocation_epoch) returned earlier —
    /// still current for `user_id`? `false` for a confirmed revocation **and** for any lookup
    /// failure (fail closed, same contract as [`verify`](Self::verify)). The default is `false`:
    /// a verifier that has not implemented the epoch pair cannot vouch for a token, and answering
    /// `true` would silently leave the token gap open. An implementation that overrides
    /// [`revocation_epoch`](Self::revocation_epoch) must override this too.
    async fn verify_epoch(&self, _repo: &Repo, _user_id: AnyId, _epoch: i64) -> bool {
        false
    }
}

/// A thread-safe, shareable [`SessionAuthVerifier`] — what you pass to
/// [`AppState::manage`].
pub type SharedSessionAuthVerifier = Arc<dyn SessionAuthVerifier>;

/// [`actor_from_session_unchecked`], plus — when the app has opted in — a revocation
/// check against an installed [`SharedSessionAuthVerifier`]. Closes the
/// stolen-session-cookie gap issue #187 describes: a cookie exfiltrated
/// *before* a password change otherwise still authenticates *after* it for as
/// long as the cookie remains otherwise valid, because a signed cookie carries
/// no record of events that happened after it was minted.
///
/// No verifier installed ⇒ identical to [`actor_from_session_unchecked`] (today's
/// behavior, unchanged, no added cost) — an app opts in by
/// `AppState::manage`-ing a [`SharedSessionAuthVerifier`] (e.g.
/// `onrush_auth::SessionRevocationVerifier<User>`). With one installed, a
/// resolved [`Actor::User`] is downgraded to [`Actor::Anonymous`] when the
/// verifier reports the session invalid — including when the verifier itself
/// fails, per its fail-closed contract.
///
/// **Cost:** once a verifier is installed, this adds one database round trip
/// to every request that resolves a user [`Actor`] from a session cookie —
/// there is no way to avoid that and still detect a revocation, because the
/// whole point is to notice something that happened *after* the cookie was
/// signed, and that event exists only in server-side state, never inside the
/// cookie. (The cookie *does* already carry the `auth_version` it was minted
/// at — `onrush_auth::SessionAuth::session_auth_version` — but comparing that
/// against anything requires knowing the user's *current* version, which is
/// exactly the value a revocation moves.) This is the same trade-off browser
/// routes gated by `CurrentUser`/`current_user` already make (and there the
/// row load is "free" because the row is fetched anyway); installing a
/// verifier extends the identical check to callers that resolve an `Actor`
/// straight from the cookie without otherwise loading the row —
/// [`actor_from_request`] (so `onrush-json`'s generated CRUD), and
/// `onrush-mcp`'s built-in authorization server and session-authenticated tool
/// calls.
///
/// A user actor leaves here with its **claims resolved** (its roles, read from the database by
/// the claims source of the `Repo`; see `Repo::claims_from`). A failed read gives the actor no
/// role.
pub async fn actor_from_session_checked(session: &Session, state: &AppState) -> Actor {
    let actor = checked_identity(session, state).await;
    state.repo().resolve_actor_or_closed(actor).await
}

/// [`actor_from_session_checked`] without the claims read: the identity only. For the callers
/// that ask only "is this session still valid", so they pay no claims query.
async fn checked_identity(session: &Session, state: &AppState) -> Actor {
    let actor = actor_from_session_unchecked(session);
    let Some(id) = actor.user_any_id() else {
        return actor;
    };
    match state.get::<SharedSessionAuthVerifier>() {
        Some(verifier) if !verifier.verify(state.repo(), id, session).await => Actor::Anonymous,
        _ => actor,
    }
}

/// The revocation epoch to stamp into a long-lived credential (an OAuth token) minted from
/// `session`: `None` when no [`SharedSessionAuthVerifier`] is installed (nothing to check
/// later) **or** the installed one has no epoch to give — see
/// [`SessionAuthVerifier::revocation_epoch`].
///
/// An installed verifier with no epoch to give (a custom one written before the epoch pair
/// existed) logs a `warn` once per process naming the fix: every credential minted from it is
/// refused later by [`token_epoch_is_current`], and without the log an operator would see only
/// clients told their authorization "has been revoked".
pub fn session_revocation_epoch(session: &Session, state: &AppState) -> Option<i64> {
    let verifier = state.get::<SharedSessionAuthVerifier>()?;
    let epoch = verifier.revocation_epoch(session);
    if epoch.is_none() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                "the installed SessionAuthVerifier returns no revocation_epoch, so every \
                 onrush-mcp built-in OAuth token minted from a session will be refused; implement \
                 SessionAuthVerifier::revocation_epoch and verify_epoch (as \
                 onrush_auth::SessionRevocationVerifier does)"
            );
        }
    }
    epoch
}

/// Has a credential minted at `epoch` for `user_id` been revoked since? `true` = still good.
///
/// No [`SharedSessionAuthVerifier`] installed ⇒ `true` (the app has not opted in; unchanged
/// behaviour). With one installed: a credential carrying **no** epoch (`None` — minted before
/// the app installed a verifier, before this check existed, or by a verifier with no epoch)
/// cannot be vouched for and is rejected, and so is any lookup failure. Cost: one verifier
/// round trip (a database read for `onrush-auth`) per call.
pub async fn token_epoch_is_current(state: &AppState, user_id: AnyId, epoch: Option<i64>) -> bool {
    match state.get::<SharedSessionAuthVerifier>() {
        None => true,
        Some(verifier) => match epoch {
            Some(epoch) => verifier.verify_epoch(state.repo(), user_id, epoch).await,
            None => false,
        },
    }
}

/// Whether this session **named a user and an installed verifier rejected it** — the
/// question a long-lived connection has to keep asking, as distinct from "is this actor
/// anonymous", which an ordinary visitor also answers yes to.
///
/// [`actor_from_session_checked`] collapses "revoked" and "never signed in" into the same
/// [`Actor::Anonymous`], which is right for resolving an identity and wrong for deciding
/// whether to *tear something down*: a socket opened by an anonymous visitor is perfectly
/// legitimate and must not be closed. This asks the narrower question, so a caller can act
/// only on the transition it cares about.
///
/// `false` when no verifier is installed (nothing to reject the session), when the session
/// names no user, and when the verifier accepts. Costs one verifier call — a database round
/// trip for `onrush_auth::SessionRevocationVerifier` — only when the session does name a user
/// *and* a verifier is installed; both fast paths short-circuit before any lookup.
pub async fn session_revoked(session: &Session, state: &AppState) -> bool {
    if session.get(USER_ID_KEY).is_none() {
        return false;
    }
    checked_identity(session, state).await == Actor::Anonymous
}

/// A bearer token kept for a connection's lifetime so that connection can re-verify itself.
///
/// A `BearerVerifier` takes the token, not a handle to it, so re-checking a
/// token-authenticated socket means holding the token for as long as the socket lives. That is a
/// real widening: for an HTTP request the token exists for a few milliseconds inside one request
/// future; here it sits in a long-lived task. The alternative is worse — a connection that can
/// never notice its credential was revoked — but the trade is worth naming rather than making
/// quietly, which is what this type is for.
///
/// What it does about it:
///
/// * [`Debug`] prints `BearerToken(<redacted>)`, so the token cannot reach a log through the `?`
///   sigil that this codebase uses on everything peer-supplied.
/// * There is no `Display`, no `Deref`, and no `AsRef<str>`: reading it takes
///   [`expose`](Self::expose), which is deliberately awkward to type and easy to grep for.
/// * [`Drop`] overwrites the buffer through a volatile write, so the bytes don't linger in the
///   freed allocation.
///
/// What it does **not** do: it cannot scrub copies made before it existed. The token arrived in a
/// `HeaderMap`, was parsed from a `&str`, and may have been copied by the allocator on the way
/// here; this clears the last copy, not the first. Treat it as narrowing the window, never as a
/// guarantee that the token is gone from the process.
pub struct BearerToken(String);

impl BearerToken {
    /// Hold `token` for the connection's lifetime.
    pub fn new(token: impl Into<String>) -> Self {
        BearerToken(token.into())
    }

    /// The token itself, for handing to a [`BearerVerifier`]. Named to make a call site read as
    /// a decision rather than an accessor.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

impl Drop for BearerToken {
    fn drop(&mut self) {
        // Volatile so the compiler can't elide a write to memory it can prove is never read
        // again — which is exactly what this is.
        let bytes = unsafe { self.0.as_bytes_mut() };
        for b in bytes.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

/// Whether a bearer-authenticated connection's token has stopped being worth what it was.
///
/// `true` — meaning tear the connection down — when the installed [`BearerVerifier`] no longer
/// resolves the token at all (revoked, expired, deleted), **or** resolves it to a different user
/// than the connection was established as. The second case should be impossible for a
/// digest-keyed token store; it is treated as fatal rather than as a silent identity swap
/// precisely because "impossible" is not a thing to serve traffic on.
///
/// `false` when no verifier is installed — with none, a bearer token never authenticated the
/// connection in the first place ([`actor_from_request`] resolves it anonymous), so there is no
/// identity here to revoke.
pub async fn bearer_revoked(token: &BearerToken, state: &AppState, established_as: AnyId) -> bool {
    let Some(verifier) = state.get::<SharedBearerVerifier>() else {
        return false;
    };
    match verifier.verify(state.repo(), token.expose()).await {
        // `AnyId` equality includes the kind: `Int(1)` is not `Uuid(..)`.
        Some(user_id) => user_id != established_as,
        None => true,
    }
}

/// How often a long-lived connection (`onrush-live`, `onrush-channels`) re-asks the installed
/// verifier whether the identity it is serving is still valid.
///
/// A connection is the one place a session outlives its own verification: an HTTP request
/// re-resolves its actor on every hit, while a socket resolves once at the upgrade and then
/// serves reads *and writes* as that identity until it closes. This interval is what bounds the
/// window between a revocation and the socket noticing — and it bounds it for **every** way a
/// revocation can happen, including ones no code path in this process saw.
///
/// [`Self::DEFAULT`] (30s) applies when nothing is managed. Shorten it to tighten the window at
/// the cost of more verifier calls; lengthen it when a large connection count makes that cost
/// matter more than the extra seconds. It is not a security boundary you can turn *off*: there
/// is no "never re-check" setting, because that is the bug this exists to fix, and values
/// below [`Self::MIN`] are clamped to it.
///
/// ```ignore
/// let app = Onrush::new(config, repo)
///     .manage(ConnectionRecheckInterval(Duration::from_secs(10)));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionRecheckInterval(pub Duration);

impl ConnectionRecheckInterval {
    /// The cadence used when an app manages no [`ConnectionRecheckInterval`].
    ///
    /// 30 seconds: for `onrush_auth::SessionRevocationVerifier` one re-check is a single
    /// primary-key fetch — the same lookup a `CurrentUser`-guarded page load performs on
    /// *every* request — so twice a minute per authenticated socket is small beside what an
    /// ordinary browsing session already costs, while keeping the post-revocation window
    /// short enough to be worth calling closed.
    pub const DEFAULT: Duration = Duration::from_secs(30);

    /// The smallest interval that is honoured. A zero (or near-zero) value would spin the
    /// verifier — and the database behind it — as fast as the runtime allows, so it is clamped:
    /// a misconfigured knob should cost precision, never turn into a self-inflicted load test.
    /// Deliberately low rather than "safe", because an app that wants a tight window should be
    /// able to have one; the floor exists to rule out the degenerate case, not to overrule a
    /// deliberate choice.
    pub const MIN: Duration = Duration::from_millis(100);

    /// The interval this app runs at: its managed value (never below [`Self::MIN`]), or
    /// [`Self::DEFAULT`].
    pub fn effective(state: &AppState) -> Duration {
        state
            .get::<ConnectionRecheckInterval>()
            .map(|i| i.0.max(Self::MIN))
            .unwrap_or(Self::DEFAULT)
    }
}

impl Default for ConnectionRecheckInterval {
    fn default() -> Self {
        ConnectionRecheckInterval(Self::DEFAULT)
    }
}

/// The pub/sub topic a user's live connections listen on for "re-verify yourself now".
///
/// See [`notify_credential_revoked`] for what is (and isn't) carried on it.
pub fn credential_revoked_topic(user_id: impl Into<AnyId>) -> String {
    // The one place the topic is built: publisher and subscribers both come through here, so a
    // user has exactly one topic (`AnyId`'s `Display`: decimal, or canonical hyphenated uuid).
    format!("rush:credential_revoked:{}", user_id.into())
}

/// Tell every live connection authenticated as `user_id` to re-check itself **now**, rather
/// than at its next scheduled re-verification.
///
/// This is a latency optimization, never the mechanism a security property rests on. The
/// message carries **no verdict** — only "ask again" — so a connection that receives it still
/// consults the installed verifier and keeps serving if the verifier says the session is fine.
/// Two consequences, both deliberate:
///
/// * It cannot log anyone out by itself. A spurious or replayed notification costs one
///   verifier call per affected connection and changes nothing else, so it is safe to call
///   liberally (and safe for a cluster to forward).
/// * The device that *performed* the change — a user changing their own password, re-issued a
///   cookie at the new `auth_version` in the same request — is not disconnected, because its
///   session verifies. Keying the teardown on the user id alone would have closed it too.
///
/// Delivered through [`AppState::pubsub`]'s ordinary [`PubSub::broadcast`](onrush_pubsub::PubSub::broadcast), so it reaches other
/// nodes when a cluster forwarder is installed and stays local otherwise. Nothing subscribes
/// unless `onrush-live`/`onrush-channels` connections exist for that user, in which case this
/// is a no-op.
///
/// **Forgetting to call this is not a security hole** — it only means those connections wait
/// for their next periodic re-check instead of dropping immediately.
pub fn notify_credential_revoked(state: &AppState, user_id: impl Into<AnyId>) {
    state
        .pubsub()
        .broadcast(&credential_revoked_topic(user_id), Vec::new());
}

/// Resolve the [`Actor`] for a request that may be authenticated either way rush
/// supports: a bearer token (checked first) or a session cookie (the fallback) —
/// the same token-first/session-fallback shape `onrush-mcp`'s OAuth layer already
/// established for MCP requests, applied here to the rest of the framework's
/// generated APIs (`onrush-json`'s CRUD, in particular).
///
/// A *present but invalid* bearer token resolves to [`Actor::Anonymous`] and does
/// **not** fall through to the session — a client that sends a bad token gets
/// anonymous access, never accidentally the session-cookie caller's identity.
/// No [`SharedBearerVerifier`] managed at all (an app that hasn't opted into
/// token auth) behaves the same way for any bearer-token request: anonymous,
/// never a session fallback.
///
/// The session fallback resolves through [`actor_from_session_checked`], so an
/// installed [`SharedSessionAuthVerifier`] applies here too: a revoked session
/// cookie resolves to [`Actor::Anonymous`], not the identity it once named. A bearer user
/// leaves with resolved claims, like a session user.
pub async fn actor_from_request(headers: &HeaderMap, session: &Session, state: &AppState) -> Actor {
    let Some(token) = bearer_token(headers) else {
        return actor_from_session_checked(session, state).await;
    };
    match state.get::<SharedBearerVerifier>() {
        Some(verifier) => match verifier.verify(state.repo(), token).await {
            Some(user_id) => {
                state
                    .repo()
                    .resolve_actor_or_closed(Actor::user(user_id))
                    .await
            }
            None => Actor::Anonymous,
        },
        None => Actor::Anonymous,
    }
}

// The action vocabulary lives in `onrush-core` (next to `Actor`) so the web edge and the data
// layer share one set of verbs. Re-exported here for back-compat: `onrush_web::authz::Action`
// and `onrush_web::Action` keep resolving.
pub use onrush_core::Action;
pub use onrush_core::{AnyId, IdKind, IdKindMismatch, ParseAnyIdError, RecordId};

/// What a [`Policy`] sees about the current request.
///
/// `#[non_exhaustive]` so future context (headers, a request id, the resolved user) can
/// be added without breaking existing [`Policy`] implementations.
#[non_exhaustive]
pub struct AuthzContext<'a> {
    /// The request's session (an empty one if the session pipeline isn't installed).
    ///
    /// **May belong to a different principal than [`actor`](Self::actor)** on a
    /// bearer-token request: a valid token for one user alongside a stray
    /// session cookie for another resolves `actor` to the token's owner (see
    /// [`actor_from_request`]), while `session` still carries whatever cookie
    /// arrived. Never authorize by reading a user id out of `session` by
    /// hand — always match on [`actor`](Self::actor) instead.
    pub session: &'a Session,
    /// *Who* is making the request — resolved from the session via
    /// [`AuthzContext::new`], or from a bearer token first via
    /// [`actor_from_request`] when the caller built one that way (`onrush-json`
    /// always does). Prefer this over digging the user id out of `session` by
    /// hand: `match ctx.actor { Actor::User { id, .. } => …, … }`.
    pub actor: Actor,
    /// Who really operates the request while it acts as [`actor`](Self::actor). It is
    /// `None` on every request, except on an `onrush-admin` route while the operator acts as
    /// another actor. There it is `Some(real)`: the signed-in session actor, with the
    /// revocation check applied.
    ///
    /// Use it to decide **who may operate** a tool such as the admin. Use
    /// [`actor`](Self::actor) to decide **what the request may do with the data**:
    ///
    /// ```ignore
    /// let operator = ctx.impersonator.as_ref().unwrap_or(&ctx.actor);
    /// if !is_admin(operator) {
    ///     return Err(Error::forbidden("admins only"));
    /// }
    /// // Then answer the data question for `ctx.actor`.
    /// ```
    pub impersonator: Option<Actor>,
    /// The OAuth scopes that the request's access token grants. It is empty for a session
    /// request, a bearer token that has no scopes, and every route but MCP with OAuth.
    /// `scopes.is_empty()` does not mean "no access": it means "the token carries no scope
    /// claim". A policy that needs a scope asks `ctx.has_scope("orders:refund")`.
    pub scopes: &'a [String],
}

impl<'a> AuthzContext<'a> {
    /// Build a context from the request's session, resolving the [`Actor`] from it via
    /// [`actor_from_session_unchecked`] — so, like that function, this does **not** consult an
    /// app-level session-revocation counter; a session revoked after it was minted still
    /// resolves here. That's a consequence of having no [`AppState`] to look a verifier up
    /// through, not a choice — appropriate for a caller genuinely outside request/state
    /// scope (a test, a background job hand-rolling a `Policy` check). Neither of rush's own
    /// generated APIs (`onrush-json`, `onrush-mcp`) call this: both resolve the [`Actor`]
    /// with `AppState` in reach (through [`actor_from_request`], which *is* revocation-aware)
    /// and pass it in via [`with_actor`](Self::with_actor) instead. Prefer that same pattern
    /// — resolve with [`actor_from_session_checked`] or [`actor_from_request`] where an
    /// `AppState` is available, then build the context with [`with_actor`](Self::with_actor)
    /// — over calling this constructor from request-handling code.
    pub fn new(session: &'a Session) -> Self {
        let actor = actor_from_session_unchecked(session);
        Self {
            session,
            actor,
            impersonator: None,
            scopes: &[],
        }
    }

    /// Build a context with an explicit [`Actor`] — for callers that run outside a request
    /// (e.g. with [`Actor::System`]) or that resolve the principal some other way.
    pub fn with_actor(session: &'a Session, actor: Actor) -> Self {
        Self {
            session,
            actor,
            impersonator: None,
            scopes: &[],
        }
    }

    /// Record the OAuth scopes of the access token (see [`scopes`](Self::scopes)).
    /// `onrush-mcp` sets them from the verified token.
    #[must_use]
    pub fn with_scopes(mut self, scopes: &'a [String]) -> Self {
        self.scopes = scopes;
        self
    }

    /// Whether the access token grants `scope`.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    /// Record who really operates the request (see [`impersonator`](Self::impersonator)).
    /// `onrush-admin` sets it while the operator acts as another actor.
    #[must_use]
    pub fn impersonated_by(mut self, real: Actor) -> Self {
        self.impersonator = Some(real);
        self
    }
}

/// Decides whether a request may perform an [`Action`] on a resource.
///
/// Implement it for your app and install it as an `Extension<`[`SharedPolicy`]`>` on the
/// router that mounts a generated API. `resource` names the resource as a [`ResourceRef`]:
/// ask `resource.is::<Post>()`, never compare a string. `id` is `Some` for member actions (show/update/destroy/custom on one record) and
/// `None` for collection actions. It is the type-erased [`AnyId`]: `Int` for an `i64`
/// key, `Uuid` for a `Uuid` key (`id == Some(AnyId::from(7))`, or `id.and_then(|i| i.as_i64())`).
#[async_trait::async_trait]
pub trait Policy: Send + Sync + 'static {
    /// Return `Ok(())` to allow, or an `Err` — typically [`Error::unauthorized`] (401)
    /// or [`Error::forbidden`] (403) — to deny.
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        action: Action,
        id: Option<AnyId>,
    ) -> Result<()>;
}

/// The resource that a [`Policy`] is asked about.
///
/// Match it by type: `resource.is::<Post>()`. A misspelled type is a compile error, where a
/// misspelled string name silently allows or denies. [`name`](Self::name) stays available for
/// logs and messages. [`schema`](Self::schema) gives the field list of a derived resource.
///
/// The identity of a typed reference is the Rust type, not the name. Two resources with the
/// same struct name in different modules are different resources: `is::<a::Account>()` is
/// `false` for `b::Account`. A [`named`](Self::named) reference has no type. It never equals a
/// typed reference, and `is::<R>()` is `false` for it: match it with
/// [`is_named`](Self::is_named).
#[derive(Clone, Copy)]
pub struct ResourceRef {
    name: &'static str,
    schema: Option<&'static ResourceSchema>,
    type_id: Option<std::any::TypeId>,
}

impl ResourceRef {
    /// The reference to the resource type `R`.
    pub fn of<R: Resource>() -> Self {
        Self::typed(R::resource_schema(), std::any::TypeId::of::<R>())
    }

    /// The reference to a resource whose type a registry erased: `type_id` must be the
    /// `TypeId` of the type that `schema` describes.
    pub(crate) fn typed(schema: &'static ResourceSchema, type_id: std::any::TypeId) -> Self {
        Self {
            name: schema.name,
            schema: Some(schema),
            type_id: Some(type_id),
        }
    }

    /// A reference to a thing that has no resource type, by name. Use it for a hand-written
    /// MCP tool that guards a thing that is not a [`Resource`] (`"reports"`). It never equals
    /// a typed reference, also when the names are the same.
    pub const fn named(name: &'static str) -> Self {
        Self {
            name,
            schema: None,
            type_id: None,
        }
    }

    /// Whether this is the resource `R`. It compares the type, so a [`named`](Self::named)
    /// reference and a same-named resource in another module are never `R`.
    pub fn is<R: Resource>(&self) -> bool {
        self.type_id == Some(std::any::TypeId::of::<R>())
    }

    /// Whether this is the [`named`](Self::named) reference `name`. It is `false` for every
    /// typed reference, so a resource that has the same name does not match.
    pub fn is_named(&self, name: &str) -> bool {
        self.type_id.is_none() && self.name == name
    }

    /// The resource name, such as `"Post"`. Use it for logs, not for decisions.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The schema of the resource, when the reference has one (`None` for [`named`](Self::named)).
    pub fn schema(&self) -> Option<&'static ResourceSchema> {
        self.schema
    }
}

impl std::fmt::Debug for ResourceRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.type_id.is_some() {
            write!(f, "ResourceRef({})", self.name)
        } else {
            write!(f, "ResourceRef::named({:?})", self.name)
        }
    }
}

impl std::fmt::Display for ResourceRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

/// Two typed references are equal when the types are equal. Two [`named`](ResourceRef::named)
/// references are equal when the names are equal. A typed and a named reference are never equal.
impl PartialEq for ResourceRef {
    fn eq(&self, other: &Self) -> bool {
        match (self.type_id, other.type_id) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.name == other.name,
            _ => false,
        }
    }
}

impl Eq for ResourceRef {}

/// A thread-safe, shareable [`Policy`] — what you install as an axum `Extension`.
pub type SharedPolicy = Arc<dyn Policy>;

/// Wrap a policy as a [`SharedPolicy`] for `.layer(Extension(shared(MyPolicy)))`.
pub fn shared<P: Policy>(policy: P) -> SharedPolicy {
    Arc::new(policy)
}

/// A policy that allows **everything**. Install it to make a generated API deliberately
/// public — a conscious choice, since the default (no policy installed) denies all.
pub struct AllowAll;

#[async_trait::async_trait]
impl Policy for AllowAll {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        _resource: ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        Ok(())
    }
}

/// Enforce a policy that may or may not be installed. Generated APIs call this before
/// every operation; a **missing** policy denies the request (secure by default), so an
/// API is never accidentally world-open.
pub async fn enforce(
    policy: Option<&SharedPolicy>,
    ctx: &AuthzContext<'_>,
    resource: ResourceRef,
    action: Action,
    id: Option<AnyId>,
) -> Result<()> {
    match policy {
        Some(p) => p.authorize(ctx, resource, action, id).await,
        None => Err(Error::forbidden(
            "no authorization policy is configured for this API",
        )),
    }
}

#[cfg(test)]
mod tests {
    /// Only `impersonated_by` sets the impersonator; every constructor leaves it `None`.
    #[test]
    fn the_impersonator_is_none_unless_set() {
        use super::{Actor, AuthzContext};
        let session = crate::session::Session::empty();
        assert_eq!(AuthzContext::new(&session).impersonator, None);
        let ctx = AuthzContext::with_actor(&session, Actor::user(2));
        assert_eq!(ctx.impersonator, None);
        let ctx = ctx.impersonated_by(Actor::user(1));
        assert_eq!(
            (ctx.actor, ctx.impersonator),
            (Actor::user(2), Some(Actor::user(1)))
        );
    }

    /// The redaction is a claim this codebase relies on: peer-supplied values are logged with
    /// the `?` sigil throughout, so a `Debug` that printed the token would put credentials in
    /// log files the first time any connection was traced.
    #[test]
    fn a_held_bearer_token_does_not_print_itself() {
        let token = super::BearerToken::new("sk_live_super_secret");
        let debug = format!("{token:?}");
        assert!(
            !debug.contains("super_secret"),
            "Debug leaked the token: {debug}"
        );
        assert_eq!(debug, "BearerToken(<redacted>)");
        // …and it is still readable where a verifier needs it.
        assert_eq!(token.expose(), "sk_live_super_secret");
    }

    use super::*;
    use axum::http::HeaderValue;
    use onrush_core::Config;
    use onrush_pubsub::PubSub;

    #[test]
    fn bearer_token_parsing() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer_token(&h), None);
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc.def"),
        );
        assert_eq!(bearer_token(&h), Some("abc.def"));
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer lowercase"),
        );
        assert_eq!(bearer_token(&h), Some("lowercase"));
        // RFC 6750 §2.1: the *scheme* is case-insensitive (unlike the token that
        // follows it) — any casing must parse, not just canonical `Bearer`.
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("BEARER shouty-scheme"),
        );
        assert_eq!(bearer_token(&h), Some("shouty-scheme"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic xyz"));
        assert_eq!(bearer_token(&h), None);
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer    "),
        );
        assert_eq!(
            bearer_token(&h),
            None,
            "a blank token after trim is None, not Some(\"\")"
        );
        // No space at all (just the scheme, or garbage) — must not panic.
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer"));
        assert_eq!(bearer_token(&h), None);
        h.insert(header::AUTHORIZATION, HeaderValue::from_static(""));
        assert_eq!(bearer_token(&h), None);
    }

    struct FixedVerifier(Option<AnyId>);

    #[async_trait::async_trait]
    impl BearerVerifier for FixedVerifier {
        async fn verify(&self, _repo: &Repo, token: &str) -> Option<AnyId> {
            (token == "valid-token").then_some(self.0).flatten()
        }
    }

    async fn test_state(verifier: Option<SharedBearerVerifier>) -> AppState {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        match verifier {
            Some(v) => state.manage(v),
            None => state,
        }
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn actor_from_request_prefers_a_valid_bearer_token_over_the_session() {
        let state = test_state(Some(Arc::new(FixedVerifier(Some(7.into()))))).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "99"); // a different user, must be ignored
        let actor = actor_from_request(&bearer("valid-token"), &session, &state).await;
        assert_eq!(actor, Actor::user(7));
    }

    #[tokio::test]
    async fn actor_from_request_falls_back_to_the_session_with_no_bearer_token() {
        let state = test_state(None).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "5");
        let actor = actor_from_request(&HeaderMap::new(), &session, &state).await;
        assert_eq!(actor, Actor::user(5));
    }

    #[tokio::test]
    async fn an_invalid_bearer_token_is_anonymous_not_a_session_fallback() {
        let state = test_state(Some(Arc::new(FixedVerifier(Some(7.into()))))).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "99"); // must not be used as a fallback identity
        let actor = actor_from_request(&bearer("wrong-token"), &session, &state).await;
        assert_eq!(actor, Actor::Anonymous);
    }

    #[tokio::test]
    async fn a_bearer_token_with_no_verifier_managed_is_anonymous() {
        let state = test_state(None).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "99");
        let actor = actor_from_request(&bearer("valid-token"), &session, &state).await;
        assert_eq!(actor, Actor::Anonymous);
    }

    /// A verifier that rejects one specific user id — a stand-in for "this id's session
    /// has been revoked" (`onrush_auth::SessionRevocationVerifier` in production).
    struct RejectsUser(AnyId);

    #[async_trait::async_trait]
    impl SessionAuthVerifier for RejectsUser {
        async fn verify(&self, _repo: &Repo, user_id: AnyId, _session: &Session) -> bool {
            user_id != self.0
        }
    }

    /// A verifier standing in for "the lookup itself failed" (e.g. a database outage) —
    /// always reports invalid, regardless of who's asking. Proves the fail-closed
    /// contract: an unverifiable session must never be treated as still valid.
    struct AlwaysFails;

    #[async_trait::async_trait]
    impl SessionAuthVerifier for AlwaysFails {
        async fn verify(&self, _repo: &Repo, _user_id: AnyId, _session: &Session) -> bool {
            false
        }
    }

    async fn session_test_state(verifier: Option<SharedSessionAuthVerifier>) -> AppState {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let state = AppState::new(&Config::for_test(), repo, PubSub::new());
        match verifier {
            Some(v) => state.manage(v),
            None => state,
        }
    }

    #[tokio::test]
    async fn no_verifier_installed_behaves_exactly_like_actor_from_session() {
        // This is the backward-compatibility guarantee: an app that hasn't opted in
        // (installed nothing) must see identical behavior to calling
        // `actor_from_session_unchecked` directly — no signature or behavior change at all.
        let state = session_test_state(None).await;

        let anon = Session::empty();
        assert_eq!(
            actor_from_session_checked(&anon, &state).await,
            actor_from_session_unchecked(&anon)
        );

        let user = Session::empty();
        user.put(USER_ID_KEY, "42");
        assert_eq!(
            actor_from_session_checked(&user, &state).await,
            actor_from_session_unchecked(&user)
        );
        assert_eq!(
            actor_from_session_checked(&user, &state).await,
            Actor::user(42)
        );
    }

    #[tokio::test]
    async fn an_installed_verifier_that_accepts_the_session_changes_nothing() {
        let state = session_test_state(Some(Arc::new(RejectsUser(999.into())))).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "42");
        assert_eq!(
            actor_from_session_checked(&session, &state).await,
            Actor::user(42)
        );
    }

    #[tokio::test]
    async fn an_installed_verifier_that_rejects_the_session_downgrades_to_anonymous() {
        let state = session_test_state(Some(Arc::new(RejectsUser(42.into())))).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "42");
        assert_eq!(
            actor_from_session_checked(&session, &state).await,
            Actor::Anonymous,
            "a verifier-rejected session must not resolve to the identity it named"
        );
    }

    #[tokio::test]
    async fn a_failing_verifier_fails_closed_not_open() {
        // A verifier that can't confirm validity (simulating a DB outage) must never
        // let the session through — the whole point of a fail-closed contract.
        let state = session_test_state(Some(Arc::new(AlwaysFails))).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "42");
        assert_eq!(
            actor_from_session_checked(&session, &state).await,
            Actor::Anonymous
        );
    }

    #[tokio::test]
    async fn an_anonymous_session_never_consults_the_verifier() {
        // No user id in the session ⇒ nothing to check; must stay Anonymous even with a
        // verifier installed that (if consulted) would reject everything.
        let state = session_test_state(Some(Arc::new(AlwaysFails))).await;
        let session = Session::empty();
        assert_eq!(
            actor_from_session_checked(&session, &state).await,
            Actor::Anonymous
        );
    }

    #[tokio::test]
    async fn actor_from_request_session_fallback_honors_an_installed_session_verifier() {
        // actor_from_request's no-bearer-token fallback must route through the checked
        // path, not the raw one — otherwise a revoked session cookie would still
        // authenticate via this entry point even though actor_from_session_checked
        // would reject it directly.
        let state = session_test_state(Some(Arc::new(RejectsUser(42.into())))).await;
        let session = Session::empty();
        session.put(USER_ID_KEY, "42");
        let actor = actor_from_request(&HeaderMap::new(), &session, &state).await;
        assert_eq!(actor, Actor::Anonymous);
    }

    const UUID_A: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
    const UUID_B: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f61";

    #[tokio::test]
    async fn a_uuid_session_reaches_the_verifier_as_a_uuid() {
        let a: onrush_core::uuid::Uuid = UUID_A.parse().unwrap();
        let b: onrush_core::uuid::Uuid = UUID_B.parse().unwrap();
        let state = session_test_state(Some(Arc::new(RejectsUser(a.into())))).await;
        let rejected = Session::empty();
        rejected.put_user_id(a);
        assert_eq!(
            actor_from_session_checked(&rejected, &state).await,
            Actor::Anonymous
        );
        assert!(session_revoked(&rejected, &state).await);
        let other = Session::empty();
        other.put_user_id(b);
        assert_eq!(
            actor_from_session_checked(&other, &state).await,
            Actor::user(b)
        );
        // An integer `1` is not the uuid, whatever its digits.
        let int = Session::empty();
        int.put_user_id(1);
        assert_eq!(
            actor_from_session_checked(&int, &state).await,
            Actor::user(1)
        );
    }

    #[tokio::test]
    async fn bearer_revoked_compares_with_the_kind() {
        let a: onrush_core::uuid::Uuid = UUID_A.parse().unwrap();
        let b: onrush_core::uuid::Uuid = UUID_B.parse().unwrap();
        let state = test_state(Some(Arc::new(FixedVerifier(Some(a.into()))))).await;
        let token = BearerToken::new("valid-token");
        assert!(!bearer_revoked(&token, &state, a.into()).await);
        assert!(bearer_revoked(&token, &state, b.into()).await);
        assert!(
            bearer_revoked(&token, &state, 1.into()).await,
            "kind differs"
        );
        let bad = BearerToken::new("nope");
        assert!(bearer_revoked(&bad, &state, a.into()).await);
    }

    #[tokio::test]
    async fn a_uuid_bearer_token_resolves_to_a_uuid_actor() {
        let a: onrush_core::uuid::Uuid = UUID_A.parse().unwrap();
        let state = test_state(Some(Arc::new(FixedVerifier(Some(a.into()))))).await;
        let actor = actor_from_request(&bearer("valid-token"), &Session::empty(), &state).await;
        assert_eq!(actor, Actor::user(a));
    }

    #[test]
    fn the_revocation_topic_is_one_text_per_user() {
        assert_eq!(credential_revoked_topic(42), "rush:credential_revoked:42");
        let a: onrush_core::uuid::Uuid = UUID_A.parse().unwrap();
        assert_eq!(
            credential_revoked_topic(a),
            format!("rush:credential_revoked:{UUID_A}")
        );
        assert_eq!(
            credential_revoked_topic(a),
            credential_revoked_topic(AnyId::Uuid(a))
        );
    }

    #[tokio::test]
    async fn missing_policy_denies() {
        let session = Session::empty();
        let ctx = AuthzContext::new(&session);
        let err = enforce(None, &ctx, ResourceRef::named("Post"), Action::List, None)
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 403);
    }

    #[tokio::test]
    async fn allow_all_allows() {
        let session = Session::empty();
        let ctx = AuthzContext::new(&session);
        let policy = shared(AllowAll);
        assert!(
            enforce(
                Some(&policy),
                &ctx,
                ResourceRef::named("Post"),
                Action::Destroy,
                Some(1.into())
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn context_resolves_actor_from_session() {
        // Anonymous session → Actor::Anonymous.
        let anon = Session::empty();
        assert_eq!(AuthzContext::new(&anon).actor, Actor::Anonymous);

        // A session carrying the user id → Actor::user(id).
        let user = Session::empty();
        user.put(USER_ID_KEY, "42");
        assert_eq!(AuthzContext::new(&user).actor, Actor::user(42));

        // An explicit actor (e.g. System) overrides resolution.
        assert_eq!(
            AuthzContext::with_actor(&anon, Actor::System).actor,
            Actor::System
        );
    }

    #[test]
    fn action_mutation_flag() {
        assert!(!Action::List.is_mutating());
        assert!(!Action::Show.is_mutating());
        assert!(Action::Create.is_mutating());
        assert!(Action::Update.is_mutating());
        assert!(Action::Destroy.is_mutating());
    }
}
