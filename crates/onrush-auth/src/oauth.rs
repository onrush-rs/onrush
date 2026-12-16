//! OAuth2/OIDC "social login" — sign in with Google, GitHub, or any other
//! OAuth2 provider, **alongside** this crate's password login, not instead of
//! it. Behind the `oauth` cargo feature (pulls in `reqwest`'s rustls TLS
//! stack; a password-only app has no use for it, so it's off by default).
//!
//! ## The flow
//!
//! 1. [`authorize_redirect`] — what a "Sign in with Google" link's route
//!    calls: generates a random `state` (CSRF) and a PKCE `code_verifier`,
//!    stashes both in the session, and returns a `302` to the provider's
//!    consent screen.
//! 2. The provider redirects the browser back to your callback route with
//!    `?code=...&state=...` — or `?error=access_denied&state=...` when the
//!    user cancels consent (RFC 6749 §4.1.2.1).
//! 3. [`complete_callback_params`] (or [`complete_callback`] when you already
//!    hold `code` and `state`) — verifies `state` against what was stashed
//!    (constant-time, single-use — cleared from the session either way),
//!    exchanges `code` for an access token (PKCE proves this app started the
//!    flow, without ever putting the client secret in the browser), and
//!    fetches the provider's userinfo endpoint, returning a
//!    provider-agnostic [`OAuthIdentity`]. A cancelled consent screen, a
//!    replayed or double-clicked callback and a rejected code each come back
//!    as a typed [`CallbackError`], so the route can send the user back to
//!    `/login` with a flash instead of a 500.
//! 4. [`find_or_create_user`] — resolves that identity to a local `User` row
//!    (existing OAuth login, an email-verified link to an existing account,
//!    or a new row). Your controller then logs the row in exactly the way
//!    the password flow does — `session.log_in_revocable(user.id, ...)` —
//!    OAuth users are ordinary sessions from that point on; no new route
//!    guard, no new `Actor` variant, nothing downstream needs to know how the
//!    session was established.
//!
//! ## What you implement (per app)
//!
//! A `User` with a nullable, `#[unique]` column to hold `"{provider}:{subject}"`
//! (so one column serves every provider), then a one-method [`OAuthUser`] impl:
//!
//! ```ignore
//! #[derive(Clone, toasty::Model, Resource)]
//! struct User {
//!     #[key] #[auto] id: Uuid,
//!     #[unique] #[rush(required)] email: String,
//!     #[rush(private)] password_hash: String,        // from AuthUser, if you also have password login
//!     #[unique] oauth_subject: Option<String>,
//! }
//! impl onrush_auth::oauth::OAuthUser for User {
//!     fn row_id(&self) -> Uuid { self.id }
//!     fn oauth_subject(&self) -> Option<&str> { self.oauth_subject.as_deref() }
//! }
//!
//! // The routes:
//! async fn google_login(session: Session) -> Response {
//!     let provider = OAuthProvider::google(client_id, client_secret);
//!     oauth::authorize_redirect(&provider, &session, "https://myapp.example/auth/google/callback")
//! }
//! async fn google_callback(State(state): State<AppState>, session: Session, Params(p): Params) -> Result<Response> {
//!     let provider = OAuthProvider::google(client_id, client_secret);
//!     let identity = match oauth::complete_callback_params(&provider, &session, CALLBACK_URL, &p).await {
//!         Ok(identity) => identity,
//!         // The user cancelled, or the callback was replayed: back to /login.
//!         Err(e) if e.is_user_facing() => {
//!             return Ok(redirect_with_flash(&session, "/login", Flash::Error, &e.user_message()));
//!         }
//!         Err(e) => return Err(e.into()), // provider down / misconfigured
//!     };
//!     let user: User = oauth::find_or_create_user(state.repo(), &identity).await?;
//!     // `auth_version()` is `AuthUser`'s (for `rush gen auth`-style session
//!     // revocation) — if your `User` doesn't also implement `AuthUser` for
//!     // password login, use `session.log_in(user.id)` instead.
//!     session.log_in_revocable(user.id, user.auth_version());
//!     Ok(redirect_to_dashboard())
//! }
//! ```
//!
//! ## Account linking is by **verified** email only
//!
//! [`find_or_create_user`] links only when the provider verifies its email and
//! the local row independently attests ownership through
//! [`OAuthUser::email_confirmed`]. The hook defaults to false. Implement it
//! using a persisted confirmation timestamp, never client input. Unconfirmed
//! rows require explicit account recovery; an attacker-squatted email must not
//! preserve the attacker's password under the victim's new OAuth identity.
//!
//! A row already linked to another subject is never silently overwritten.
//! Applications supporting multiple providers should use a separate identity
//! table and an authenticated, explicit linking flow.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use serde_json::Value;
use sha2::{Digest, Sha256};

use axum::response::{IntoResponse, Redirect, Response};

use onrush_core::crypto::constant_time_eq;
use onrush_core::{Error, Result};
use onrush_orm::{Changeset, FieldRef, Repo, Resource};
use onrush_web::Session;

/// The session key the flow's CSRF `state` is stashed under between
/// [`authorize_redirect`] and [`complete_callback`].
const STATE_KEY: &str = "_oauth_state";
/// The session key the PKCE `code_verifier` is stashed under.
const VERIFIER_KEY: &str = "_oauth_pkce_verifier";

/// Bound on every outbound call to a provider (token exchange, userinfo, the
/// GitHub emails fallback) — `reqwest::Client` has no timeout by default, so
/// without this a hung provider endpoint would tie up the callback handler
/// (and the caller's session) indefinitely.
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// An OAuth2/OIDC provider's endpoints, this app's registered client
/// credentials, and how to turn its userinfo response into an
/// [`OAuthIdentity`]. Built with [`OAuthProvider::google`]/
/// [`OAuthProvider::github`], or [`OAuthProvider::custom`] for any other
/// OAuth2 provider.
pub struct OAuthProvider {
    name: &'static str,
    client_id: String,
    client_secret: String,
    auth_url: String,
    token_url: String,
    userinfo_url: String,
    scope: String,
    parse_identity: fn(&Value) -> Option<OAuthIdentity>,
    /// GitHub-only: the emails-list endpoint [`complete_callback`] falls back
    /// to when `/user.email` is null. Only [`github`](Self::github) sets
    /// this; every other constructor (including [`custom`](Self::custom))
    /// leaves it `None`, and [`complete_callback`]'s fallback is itself
    /// gated on `Some` — so a non-GitHub provider never runs it regardless
    /// of `name`. Kept as a field rather than a hardcoded URL so it's
    /// redirectable in tests (and, incidentally, so a GitHub
    /// Enterprise deployment's non-`api.github.com` host could be supported
    /// by hand-building a provider with [`custom`](Self::custom) plus a
    /// small wrapper, though `custom` doesn't expose this field directly).
    emails_url: Option<String>,
}

impl OAuthProvider {
    /// Google, via its OIDC userinfo endpoint (not the legacy `oauth2/v2`
    /// one) — its `email_verified` is a real JSON boolean, not the
    /// stringly-typed `"true"`/`"false"` some older Google endpoints return.
    pub fn google(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            name: "google",
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            userinfo_url: "https://openidconnect.googleapis.com/v1/userinfo".to_string(),
            scope: "openid email profile".to_string(),
            parse_identity: parse_google_identity,
            emails_url: None,
        }
    }

    /// GitHub. Requests the `user:email` scope so [`complete_callback`] can
    /// fall back to `GET /user/emails` when `/user`'s own `email` is null —
    /// GitHub omits it there whenever the user has kept their address
    /// private, which is the common case, not an edge case.
    pub fn github(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            name: "github",
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            auth_url: "https://github.com/login/oauth/authorize".to_string(),
            token_url: "https://github.com/login/oauth/access_token".to_string(),
            userinfo_url: "https://api.github.com/user".to_string(),
            scope: "read:user user:email".to_string(),
            parse_identity: parse_github_identity,
            emails_url: Some("https://api.github.com/user/emails".to_string()),
        }
    }

    /// Any other OAuth2/OIDC provider: supply its endpoints, the scope to
    /// request, and a function that turns its userinfo JSON into an
    /// [`OAuthIdentity`] (the `provider`/`name` fields you set are
    /// overwritten with this provider's `name` — only `subject`/`email`/
    /// `email_verified`/`name` matter). Return `None` from the parser for a
    /// response you can't make sense of; [`complete_callback`] turns that
    /// into an error rather than guessing.
    ///
    /// **Get `email_verified` right.** Only report `true` when the
    /// provider itself attests the email is verified — see the module docs'
    /// "Account linking is by verified email only" section for why an
    /// unconditional `true` here is an account-takeover bug waiting to
    /// happen, not a convenience.
    ///
    /// # Panics
    ///
    /// Panics immediately if `auth_url` isn't a valid URL — a misconfigured
    /// constant is a boot-time bug, so this fails at construction rather
    /// than at the first real login attempt (which [`authorize_redirect`]
    /// would otherwise panic on instead, later and less clearly).
    #[allow(clippy::too_many_arguments)] // one arg per distinct provider endpoint/credential — a builder buys nothing a fixed OAuth2 shape doesn't already have
    pub fn custom(
        name: &'static str,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        auth_url: impl Into<String>,
        token_url: impl Into<String>,
        userinfo_url: impl Into<String>,
        scope: impl Into<String>,
        parse_identity: fn(&Value) -> Option<OAuthIdentity>,
    ) -> Self {
        let auth_url = auth_url.into();
        reqwest::Url::parse(&auth_url).unwrap_or_else(|e| {
            panic!("OAuthProvider::custom's auth_url {auth_url:?} is not a valid URL: {e}")
        });
        Self {
            name,
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            auth_url,
            token_url: token_url.into(),
            userinfo_url: userinfo_url.into(),
            scope: scope.into(),
            parse_identity,
            emails_url: None,
        }
    }

    /// The provider's short name (`"google"`, `"github"`, …) — what
    /// [`OAuthIdentity::provider`] is stamped with, and what prefixes the
    /// stored `oauth_subject` (see [`OAuthIdentity::subject_key`]).
    pub fn name(&self) -> &'static str {
        self.name
    }
}

/// The provider-agnostic identity [`complete_callback`] resolves.
///
/// `subject` is the provider's own stable, opaque user id — never the email:
/// emails can change, and some providers let a deleted account's email be
/// claimed by someone else later, so an email-keyed identity would let a
/// *new* owner of an old email silently inherit a stale user's account.
#[derive(Debug, Clone)]
pub struct OAuthIdentity {
    pub provider: &'static str,
    pub subject: String,
    pub email: Option<String>,
    /// Whether the provider itself attests `email` is verified — see the
    /// module docs. `false`/absent means [`find_or_create_user`] will not
    /// link this identity to an existing account by email, only by an exact
    /// [`subject_key`](Self::subject_key) match.
    pub email_verified: bool,
    pub name: Option<String>,
}

impl OAuthIdentity {
    /// The value stored in [`OAuthUser::OAUTH_SUBJECT_FIELD`] —
    /// `"{provider}:{subject}"`, so one column can hold identities from
    /// multiple providers without an id from one colliding with another's.
    pub fn subject_key(&self) -> String {
        format!("{}:{}", self.provider, self.subject)
    }
}

/// Start the flow: generate `state` and a PKCE `code_verifier`, stash both in
/// the session, and return a `302` to the provider's consent screen.
///
/// `redirect_uri` must be this app's own callback URL and must **exactly**
/// match what's registered with the provider (providers reject a mismatch).
/// Requires the browser pipeline (uses [`Session`], like any other
/// session-backed route).
pub fn authorize_redirect(
    provider: &OAuthProvider,
    session: &Session,
    redirect_uri: &str,
) -> Response {
    let state = random_url_safe(24);
    let verifier = random_url_safe(32);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    session.put(STATE_KEY, state.clone());
    session.put(VERIFIER_KEY, verifier);

    let mut url = reqwest::Url::parse(&provider.auth_url)
        .expect("OAuthProvider::auth_url must be a valid URL — checked at provider construction");
    url.query_pairs_mut()
        .append_pair("client_id", &provider.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &provider.scope)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");

    Redirect::to(url.as_str()).into_response()
}

/// Why [`complete_callback_params`] (or [`complete_callback`]) did not produce
/// an identity. `Into<Error>` maps every variant except
/// [`ProviderUnavailable`](Self::ProviderUnavailable) to 401 and
/// [`ProviderUnavailable`](Self::ProviderUnavailable) to 500.
///
/// Behaviour change from the pre-`CallbackError` [`complete_callback`], which
/// answered 401 for every token-endpoint failure: a token-endpoint 5xx, a 4xx
/// without an error body, `invalid_client`, `redirect_uri_mismatch` and
/// GitHub's 200-with-`error` misconfiguration replies are now
/// `ProviderUnavailable` and therefore 500. Refusals the visitor can cause
/// (`invalid_grant`, `bad_verification_code`, `invalid_request`, an empty
/// `code`) stay a 401.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackError {
    /// The provider redirected back with a user-decline `error=`
    /// (`access_denied`, or the OIDC `login_required`/`consent_required`/
    /// `interaction_required`). The stashed flow is cleared. Other `error=`
    /// codes are [`ProviderRejected`](Self::ProviderRejected) once `state`
    /// matches (a 401, never a 500: the query is attacker-controlled).
    Cancelled {
        error: String,
        description: Option<String>,
    },
    /// No flow in progress for this session: the callback was replayed or
    /// double-clicked (the flow is single-use), or the session expired.
    StateExpired,
    /// `state` did not match the stashed one, or the callback carried no
    /// `code`/`state`.
    StateMismatch,
    /// The provider refused the code exchange as a spent or expired `code`
    /// (`invalid_grant`), or the callback carried a non-cancel `error=` with a
    /// matching `state`. Other token-endpoint refusals (bad client credentials, redirect
    /// mismatch, 5xx) are [`ProviderUnavailable`](Self::ProviderUnavailable).
    ProviderRejected(String),
    /// The provider could not be reached, answered something unusable, or
    /// refused for a reason the user can't fix (server error, misconfigured
    /// client credentials or redirect URI).
    ProviderUnavailable(String),
}

impl CallbackError {
    /// True when the user (not this app or the provider) can fix it by
    /// signing in again: cancelled consent, an expired or replayed callback,
    /// a rejected code. [`ProviderUnavailable`](Self::ProviderUnavailable) is
    /// the one case worth logging and surfacing as a 500.
    pub fn is_user_facing(&self) -> bool {
        !matches!(self, CallbackError::ProviderUnavailable(_))
    }

    /// A short message safe to show in a flash. It never echoes the
    /// provider-supplied `error_description`.
    pub fn user_message(&self) -> String {
        match self {
            CallbackError::Cancelled { .. } => "Sign-in was cancelled.".to_string(),
            CallbackError::StateExpired | CallbackError::StateMismatch => {
                "That sign-in link has expired. Please try again.".to_string()
            }
            CallbackError::ProviderRejected(_) => {
                "The sign-in provider rejected the request. Please try again.".to_string()
            }
            CallbackError::ProviderUnavailable(_) => {
                "The sign-in provider is unavailable. Please try again later.".to_string()
            }
        }
    }
}

impl std::fmt::Display for CallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallbackError::Cancelled { error, description } => match description {
                Some(d) => write!(f, "the OAuth provider returned {error}: {d}"),
                None => write!(f, "the OAuth provider returned {error}"),
            },
            CallbackError::StateExpired => {
                f.write_str("no OAuth flow in progress for this session (missing or expired state)")
            }
            CallbackError::StateMismatch => {
                f.write_str("OAuth state mismatch — possible CSRF, or an expired/replayed callback")
            }
            CallbackError::ProviderRejected(m) | CallbackError::ProviderUnavailable(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for CallbackError {}

impl From<CallbackError> for Error {
    fn from(e: CallbackError) -> Self {
        match e {
            CallbackError::ProviderUnavailable(m) => Error::internal(m),
            // The provider-supplied `error`/`error_description` come from the
            // query string (attacker-controllable): never reflect them into a
            // public 401 message.
            CallbackError::Cancelled { .. } => {
                Error::unauthorized("the OAuth provider returned an error")
            }
            other => Error::unauthorized(other),
        }
    }
}

/// True for token-endpoint errors that mean this app's client credentials or
/// redirect URI are wrong (RFC 6749 §5.2 `invalid_client`,
/// `unauthorized_client`, `unsupported_grant_type`, plus
/// `redirect_uri_mismatch` and GitHub's `incorrect_client_credentials`).
/// Everything else (`invalid_grant`, `bad_verification_code`,
/// `invalid_request`, ...) can be caused by the visitor, who controls `code`,
/// and is a 401.
fn token_error_is_misconfiguration(error: &str) -> bool {
    matches!(
        error,
        "invalid_client"
            | "unauthorized_client"
            | "unsupported_grant_type"
            | "redirect_uri_mismatch"
            | "incorrect_client_credentials"
    )
}

/// Keep provider-supplied text only when it is RFC 6749 §4.1.2.1 safe
/// (`%x20-21 / %x23-5B / %x5D-7E`, so no control characters, quotes or
/// backslashes), non-empty and short; otherwise drop it.
fn sanitize_provider_text(s: &str) -> Option<String> {
    let ok = |c: char| matches!(c, '\u{20}'..='\u{21}' | '\u{23}'..='\u{5B}' | '\u{5D}'..='\u{7E}');
    (!s.is_empty() && s.len() <= 200 && s.chars().all(ok)).then(|| s.to_string())
}

/// The callback `error=` code if it is a registered one, else a fixed
/// placeholder, so attacker text never reaches an error message or log.
fn known_error_code(error: &str) -> &str {
    const KNOWN: &[&str] = &[
        "invalid_request",
        "unauthorized_client",
        "access_denied",
        "unsupported_response_type",
        "invalid_scope",
        "server_error",
        "temporarily_unavailable",
        "redirect_uri_mismatch",
        "invalid_client",
        "login_required",
        "consent_required",
        "interaction_required",
    ];
    KNOWN
        .iter()
        .find(|k| **k == error)
        .copied()
        .unwrap_or("an unrecognised error")
}

/// True for callback `error=` codes that mean the user declined or walked
/// away (RFC 6749 `access_denied`, plus the OIDC interaction codes).
fn error_is_user_cancel(error: &str) -> bool {
    matches!(
        error,
        "access_denied" | "login_required" | "consent_required" | "interaction_required"
    )
}

/// The shared outbound client: built once (connection pool and TLS config
/// reused across callbacks) with [`HTTP_TIMEOUT`] applied.
fn http_client() -> std::result::Result<reqwest::Client, CallbackError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| {
            CallbackError::ProviderUnavailable(format!(
                "could not build the OAuth HTTP client: {e}"
            ))
        })?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

/// Complete the flow from the callback's raw query parameters: handle the
/// provider's `error=` redirect (RFC 6749 §4.1.2.1 — the user cancelled
/// consent), then verify and exchange like [`complete_callback`], with every
/// failure a typed [`CallbackError`] instead of a panic on a missing `code`.
///
/// The stashed flow is cleared on every path, `error=` included, so a
/// double-clicked or back-button callback gets
/// [`CallbackError::StateExpired`] rather than a CSRF-looking 401.
pub async fn complete_callback_params(
    provider: &OAuthProvider,
    session: &Session,
    redirect_uri: &str,
    params: &BTreeMap<String, String>,
) -> std::result::Result<OAuthIdentity, CallbackError> {
    if let Some(error) = params.get("error") {
        let stored_state = session.get(STATE_KEY);
        session.delete(STATE_KEY);
        session.delete(VERIFIER_KEY);
        let description = params
            .get("error_description")
            .and_then(|d| sanitize_provider_text(d));
        if error_is_user_cancel(error) {
            return Err(CallbackError::Cancelled {
                error: error.clone(),
                description,
            });
        }
        // Any other code (`redirect_uri_mismatch`, `server_error`,
        // `invalid_scope`, ...) is a misconfiguration or an outage, not
        // something the user did. Only believe it when the callback carries
        // our `state`: a forged `?error=x` stays a user-facing mismatch
        // instead of a 500 anyone can trigger.
        let Some(stored_state) = stored_state else {
            return Err(CallbackError::StateExpired);
        };
        let state_ok = params
            .get("state")
            .is_some_and(|s| constant_time_eq(stored_state.as_bytes(), s.as_bytes()));
        if !state_ok {
            return Err(CallbackError::StateMismatch);
        }
        // The query is still attacker-chosen (anyone can start their own flow
        // and so hold a matching `state`), so this is a user-facing 401 and
        // never an error-level 500; the code is echoed only when it is one of
        // the RFC 6749 §4.1.2.1 / OIDC codes, and the description is dropped.
        let _ = description;
        Err(CallbackError::ProviderRejected(format!(
            "the OAuth provider returned {}",
            known_error_code(error)
        )))
    } else {
        exchange_from_params(provider, session, redirect_uri, params).await
    }
}

async fn exchange_from_params(
    provider: &OAuthProvider,
    session: &Session,
    redirect_uri: &str,
    params: &BTreeMap<String, String>,
) -> std::result::Result<OAuthIdentity, CallbackError> {
    let (Some(code), Some(state)) = (params.get("code"), params.get("state")) else {
        session.delete(STATE_KEY);
        session.delete(VERIFIER_KEY);
        return Err(CallbackError::StateMismatch);
    };
    exchange_callback(provider, session, redirect_uri, code, state).await
}

/// Complete the flow: verify `state` against what [`authorize_redirect`]
/// stashed (constant-time; cleared from the session either way, so a
/// callback can't be replayed), exchange `code` for an access token, and
/// fetch + parse the provider's identity.
///
/// Call this from your callback route (`GET {redirect_uri}?code=..&state=..`),
/// then pass the result to [`find_or_create_user`] and log the resolved row
/// in yourself (`session.log_in_revocable(...)`) — this function never
/// touches session login state beyond clearing the two flow-scoped keys.
///
/// Behaviour change: misconfiguration-class token-endpoint failures
/// (5xx, 4xx without an error body, `invalid_client`, `redirect_uri_mismatch`,
/// ...) return 500 here, not 401 as before. Visitor-caused refusals
/// (`invalid_grant`, `invalid_request`, an empty `code`) stay 401.
///
/// Prefer [`complete_callback_params`], which also handles the provider's
/// `error=` redirect and returns a typed [`CallbackError`].
pub async fn complete_callback(
    provider: &OAuthProvider,
    session: &Session,
    redirect_uri: &str,
    code: &str,
    state: &str,
) -> Result<OAuthIdentity> {
    exchange_callback(provider, session, redirect_uri, code, state)
        .await
        .map_err(Error::from)
}

async fn exchange_callback(
    provider: &OAuthProvider,
    session: &Session,
    redirect_uri: &str,
    code: &str,
    state: &str,
) -> std::result::Result<OAuthIdentity, CallbackError> {
    let stored_state = session.get(STATE_KEY);
    let stored_verifier = session.get(VERIFIER_KEY);
    session.delete(STATE_KEY);
    session.delete(VERIFIER_KEY);

    let (Some(stored_state), Some(verifier)) = (stored_state, stored_verifier) else {
        return Err(CallbackError::StateExpired);
    };
    if !constant_time_eq(stored_state.as_bytes(), state.as_bytes()) {
        return Err(CallbackError::StateMismatch);
    }
    // The visitor controls `code`: an empty one would only earn an
    // `invalid_request` from the provider, so refuse it before any request.
    if code.is_empty() {
        return Err(CallbackError::StateMismatch);
    }

    let client = http_client()?;
    let token_resp = client
        .post(&provider.token_url)
        .header("accept", "application/json")
        .form(&[
            ("client_id", provider.client_id.as_str()),
            ("client_secret", provider.client_secret.as_str()),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|e| {
            CallbackError::ProviderUnavailable(format!("OAuth token exchange request failed: {e}"))
        })?;
    let token_status = token_resp.status();
    let token_body = token_resp.text().await.map_err(|e| {
        CallbackError::ProviderUnavailable(format!("OAuth token response couldn't be read: {e}"))
    })?;
    let token_json = serde_json::from_str::<Value>(&token_body);

    // GitHub's `/login/oauth/access_token` answers a bad or already-used code
    // with `200 OK` and an `{"error": "..."}` body, while RFC 6749 §5.2
    // providers use a 4xx with the same body. Either way, only a known
    // misconfiguration code (`invalid_client`, `redirect_uri_mismatch`, ...),
    // a 5xx or an unusable body is this app's or the provider's fault; every
    // other refusal (`invalid_grant`, `invalid_request`, ...) can be caused by
    // the visitor's own `code` and is a 401.
    if let Ok(body) = &token_json
        && let Some(error) = body.get("error").and_then(Value::as_str)
    {
        {
            let description = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or(error);
            let message =
                format!("the OAuth provider rejected the code exchange: {error}: {description}");
            return Err(
                if token_error_is_misconfiguration(error) || token_status.is_server_error() {
                    CallbackError::ProviderUnavailable(message)
                } else {
                    CallbackError::ProviderRejected(message)
                },
            );
        }
    }
    if !token_status.is_success() {
        return Err(CallbackError::ProviderUnavailable(format!(
            "the OAuth token endpoint answered {token_status}"
        )));
    }
    let token_res: Value = token_json.map_err(|e| {
        CallbackError::ProviderUnavailable(format!("OAuth token response wasn't valid JSON: {e}"))
    })?;

    let access_token = token_res
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            CallbackError::ProviderUnavailable("OAuth token response had no access_token".into())
        })?;

    let userinfo: Value = client
        .get(&provider.userinfo_url)
        .bearer_auth(access_token)
        .header("user-agent", "onrush-auth-oauth")
        .send()
        .await
        .map_err(|e| {
            CallbackError::ProviderUnavailable(format!("OAuth userinfo request failed: {e}"))
        })?
        .error_for_status()
        .map_err(|e| {
            CallbackError::ProviderUnavailable(format!(
                "the OAuth provider rejected the userinfo request: {e}"
            ))
        })?
        .json()
        .await
        .map_err(|e| {
            CallbackError::ProviderUnavailable(format!(
                "OAuth userinfo response wasn't valid JSON: {e}"
            ))
        })?;

    let mut identity = (provider.parse_identity)(&userinfo).ok_or_else(|| {
        CallbackError::ProviderUnavailable(
            "could not parse the OAuth provider's userinfo response".into(),
        )
    })?;
    identity.provider = provider.name;

    // GitHub omits `email` from `/user` whenever it's kept private (the
    // common case) — fall back to the emails endpoint, which needs the
    // `user:email` scope `OAuthProvider::github` already requests.
    if identity.email.is_none()
        && let Some(emails_url) = &provider.emails_url
        && let Some((email, verified)) =
            github_primary_email(&client, emails_url, access_token).await
    {
        identity.email = Some(email);
        identity.email_verified = verified;
    }

    Ok(identity)
}

fn parse_google_identity(json: &Value) -> Option<OAuthIdentity> {
    Some(OAuthIdentity {
        provider: "google",
        subject: json.get("sub")?.as_str()?.to_string(),
        email: json.get("email").and_then(Value::as_str).map(String::from),
        email_verified: json
            .get("email_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        name: json.get("name").and_then(Value::as_str).map(String::from),
    })
}

fn parse_github_identity(json: &Value) -> Option<OAuthIdentity> {
    // GitHub's `/user.id` is a JSON number, not a string like Google's `sub`.
    let subject = json.get("id")?.as_u64()?.to_string();
    // A public `email` on `/user` is, per GitHub's own docs, always one of
    // the account's verified addresses — GitHub doesn't let an unverified
    // address be set as the public-facing one.
    let email = json.get("email").and_then(Value::as_str).map(String::from);
    let email_verified = email.is_some();
    Some(OAuthIdentity {
        provider: "github",
        subject,
        email,
        email_verified,
        name: json
            .get("name")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| json.get("login").and_then(Value::as_str).map(String::from)),
    })
}

/// GitHub's `GET /user/emails` fallback for when `/user.email` is null.
/// Returns `(email, verified)` for the primary, verified address — `None` if
/// the app never requested `user:email`, the call fails, or (rare) the
/// account somehow has no verified primary.
async fn github_primary_email(
    client: &reqwest::Client,
    emails_url: &str,
    access_token: &str,
) -> Option<(String, bool)> {
    #[derive(serde::Deserialize)]
    struct GithubEmail {
        email: String,
        primary: bool,
        verified: bool,
    }
    let emails: Vec<GithubEmail> = client
        .get(emails_url)
        .bearer_auth(access_token)
        .header("user-agent", "onrush-auth-oauth")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    emails
        .into_iter()
        .find(|e| e.primary && e.verified)
        .map(|e| (e.email, true))
}

/// A resource reachable via OAuth: exposes the column that stores
/// `"{provider}:{subject}"` (see [`OAuthIdentity::subject_key`]). Implement
/// it on your `User` model alongside (or instead of) [`crate::AuthUser`] — an
/// app can support both password and OAuth login on the very same row.
pub trait OAuthUser: Resource {
    /// This row's primary key — needed to `update_with` when
    /// [`find_or_create_user`] links an existing account by email. Named
    /// `row_id` rather than `id`: `toasty::Model`'s own derive already
    /// generates an inherent `id()` on the model struct, and a same-named
    /// trait method would be ambiguous at every call site.
    /// (The type is the user model's key: `i64`, `Uuid`, ...; an existing `-> i64` impl on an
    /// `i64`-keyed model still compiles.)
    fn row_id(&self) -> <Self as Resource>::Id;

    /// This row's stored `oauth_subject`, if any — only read back for
    /// diagnostics; lookup goes through [`OAUTH_SUBJECT_FIELD`](Self::OAUTH_SUBJECT_FIELD)
    /// directly, it doesn't compare this getter's value.
    fn oauth_subject(&self) -> Option<&str>;

    /// Whether this local account proved ownership of its email. Defaults to
    /// false: applications must explicitly opt in to automatic email linking.
    fn email_confirmed(&self) -> bool {
        false
    }

    /// The `#[unique]` column [`find_or_create_user`] looks identities up by
    /// and links onto. Defaults to `"oauth_subject"`.
    const OAUTH_SUBJECT_FIELD: FieldRef<Self, Option<String>> = FieldRef::new("oauth_subject");

    /// The `#[unique]` column used to find/link an account by email.
    /// Defaults to `"email"`.
    const EMAIL_FIELD: FieldRef<Self, String> = FieldRef::new("email");
}

/// Resolve `identity` to a local `User` row — see the module docs' "Account
/// linking is by verified email only" section for the linking policy this
/// implements. In order:
///
/// 1. An existing row with a matching [`OAuthUser::OAUTH_SUBJECT_FIELD`] is
///    returned as-is (a returning OAuth login).
/// 2. Failing that, if `identity.email_verified` and an existing row's
///    [`OAuthUser::EMAIL_FIELD`] matches and `email_confirmed()` is true, that row is **linked**: its
///    `oauth_subject` is stamped with this identity's
///    [`subject_key`](OAuthIdentity::subject_key) and returned (a
///    password-registered account signing in with OAuth for the first time).
/// 3. Failing that, if `identity.email_verified` and an email is present, a
///    **new** row is created with both columns set.
/// 4. Otherwise (no verified email, and no `oauth_subject` match) — an
///    error: there's nothing safe to link to and nothing to create a
///    meaningful account from.
pub async fn find_or_create_user<U: OAuthUser>(repo: &Repo, identity: &OAuthIdentity) -> Result<U> {
    let subject_key = identity.subject_key();
    if let Some(user) = repo.find_by(U::OAUTH_SUBJECT_FIELD, &subject_key).await? {
        return Ok(user);
    }

    if identity.email_verified
        && let Some(email) = &identity.email
        && let Some(user) = repo.find_by(U::EMAIL_FIELD, email).await?
    {
        if !user.email_confirmed() || user.oauth_subject().is_some() {
            return Err(Error::unauthorized(
                "confirm the local email before linking OAuth",
            ));
        }
        let id = user.row_id();
        return repo
            .update_with::<U>(
                id,
                Changeset::new().put(U::OAUTH_SUBJECT_FIELD, subject_key),
            )
            .await;
    }

    let Some(email) = identity.email.as_ref().filter(|_| identity.email_verified) else {
        return Err(Error::unauthorized(
            "this OAuth provider did not confirm a verified email address, and no existing \
             linked account was found — cannot safely create or link an account",
        ));
    };

    match repo
        .create_with::<U>(
            Changeset::new()
                .put(U::OAUTH_SUBJECT_FIELD, subject_key.clone())
                .put(U::EMAIL_FIELD, email.clone()),
        )
        .await
    {
        Ok(user) => Ok(user),
        // A concurrent request for this *same new* identity (a double-clicked
        // "Sign in with Google," or a callback fired twice) can race here: both
        // miss the lookups above and both attempt `create_with`, and the
        // `#[unique] oauth_subject` constraint lets exactly one through. The
        // loser isn't wrong, just late — re-fetch by the subject key the
        // winner just claimed and log in as that row, instead of surfacing a
        // conflict on what the user experiences as an ordinary sign-in.
        Err(Error::Conflict(_)) => repo
            .find_by(U::OAUTH_SUBJECT_FIELD, &subject_key)
            .await?
            .ok_or_else(|| {
                Error::internal(
                    "OAuth account creation conflicted, but no row now matches the \
                         subject that conflict implies — this shouldn't be reachable",
                )
            }),
        Err(e) => Err(e),
    }
}

fn random_url_safe(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::Form;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    // --- Pure functions: no network, no session -----------------------------

    #[test]
    fn subject_key_combines_provider_and_subject() {
        let identity = OAuthIdentity {
            provider: "google",
            subject: "1234567890".to_string(),
            email: None,
            email_verified: false,
            name: None,
        };
        assert_eq!(identity.subject_key(), "google:1234567890");
    }

    #[test]
    fn parses_google_userinfo() {
        let json = json!({
            "sub": "111",
            "email": "ada@example.com",
            "email_verified": true,
            "name": "Ada Lovelace",
        });
        let identity = parse_google_identity(&json).unwrap();
        assert_eq!(identity.subject, "111");
        assert_eq!(identity.email.as_deref(), Some("ada@example.com"));
        assert!(identity.email_verified);
        assert_eq!(identity.name.as_deref(), Some("Ada Lovelace"));
    }

    #[test]
    fn google_userinfo_without_a_sub_does_not_parse() {
        assert!(parse_google_identity(&json!({"email": "a@b.com"})).is_none());
    }

    #[test]
    fn parses_github_userinfo_with_a_public_email() {
        let json = json!({"id": 222, "email": "grace@example.com", "login": "ghopper"});
        let identity = parse_github_identity(&json).unwrap();
        assert_eq!(identity.subject, "222");
        assert_eq!(identity.email.as_deref(), Some("grace@example.com"));
        assert!(
            identity.email_verified,
            "a public GitHub email is always one of the account's verified addresses"
        );
        assert_eq!(
            identity.name.as_deref(),
            Some("ghopper"),
            "falls back to login when name is absent"
        );
    }

    #[test]
    fn parses_github_userinfo_with_no_public_email() {
        let json =
            json!({"id": 333, "email": Value::Null, "login": "torvalds", "name": "Linus Torvalds"});
        let identity = parse_github_identity(&json).unwrap();
        assert_eq!(identity.email, None);
        assert!(!identity.email_verified);
        assert_eq!(identity.name.as_deref(), Some("Linus Torvalds"));
    }

    // `constant_time_eq`'s own cases now live next to the one implementation, in
    // `onrush_core::crypto`. The `state` check that uses it here is still covered
    // end-to-end by the callback tests below.

    // --- authorize_redirect --------------------------------------------------

    fn query_params(url: &str) -> HashMap<String, String> {
        reqwest::Url::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[test]
    fn authorize_redirect_stashes_state_and_pkce_and_builds_a_valid_url() {
        let provider = OAuthProvider::google("client-id", "client-secret");
        let session = Session::empty();
        let resp = authorize_redirect(
            &provider,
            &session,
            "https://app.example/auth/google/callback",
        );

        assert!(resp.status().is_redirection());
        let location = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let params = query_params(location);

        assert_eq!(params.get("client_id").unwrap(), "client-id");
        assert_eq!(
            params.get("redirect_uri").unwrap(),
            "https://app.example/auth/google/callback"
        );
        assert_eq!(params.get("response_type").unwrap(), "code");
        assert_eq!(params.get("code_challenge_method").unwrap(), "S256");

        let stashed_state = session.get(STATE_KEY).unwrap();
        let stashed_verifier = session.get(VERIFIER_KEY).unwrap();
        assert_eq!(params.get("state").unwrap(), &stashed_state);

        let expected_challenge =
            URL_SAFE_NO_PAD.encode(Sha256::digest(stashed_verifier.as_bytes()));
        assert_eq!(params.get("code_challenge").unwrap(), &expected_challenge);
    }

    #[test]
    fn authorize_redirect_generates_a_fresh_state_and_verifier_each_call() {
        let provider = OAuthProvider::google("id", "secret");
        let s1 = Session::empty();
        let s2 = Session::empty();
        authorize_redirect(&provider, &s1, "https://app.example/cb");
        authorize_redirect(&provider, &s2, "https://app.example/cb");
        assert_ne!(s1.get(STATE_KEY), s2.get(STATE_KEY));
        assert_ne!(s1.get(VERIFIER_KEY), s2.get(VERIFIER_KEY));
    }

    // --- complete_callback: rejection paths (no network involved) -----------

    #[tokio::test]
    async fn complete_callback_without_a_prior_authorize_call_is_rejected() {
        let provider = OAuthProvider::google("id", "secret");
        let session = Session::empty(); // nothing stashed
        let err = complete_callback(
            &provider,
            &session,
            "https://app.example/cb",
            "some-code",
            "some-state",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status_code(), 401);
    }

    #[tokio::test]
    async fn complete_callback_rejects_a_state_mismatch_and_clears_the_stashed_flow_either_way() {
        let provider = OAuthProvider::google("id", "secret");
        let session = Session::empty();
        session.put(STATE_KEY, "expected-state");
        session.put(VERIFIER_KEY, "some-verifier");

        let err = complete_callback(
            &provider,
            &session,
            "https://app.example/cb",
            "code",
            "wrong-state",
        )
        .await
        .unwrap_err();
        assert_eq!(err.status_code(), 401);
        // Single-use: a failed attempt still consumes the flow — no replay window.
        assert_eq!(session.get(STATE_KEY), None);
        assert_eq!(session.get(VERIFIER_KEY), None);
    }

    fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn complete_callback_params_reports_a_cancelled_consent_and_clears_the_flow() {
        let provider = OAuthProvider::google("id", "secret");
        let session = Session::empty();
        session.put(STATE_KEY, "expected-state");
        session.put(VERIFIER_KEY, "some-verifier");

        let err = complete_callback_params(
            &provider,
            &session,
            "https://app.example/cb",
            &params(&[
                ("error", "access_denied"),
                ("error_description", "The user denied access"),
                ("state", "expected-state"),
            ]),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            CallbackError::Cancelled {
                error: "access_denied".to_string(),
                description: Some("The user denied access".to_string()),
            }
        );
        assert!(err.is_user_facing());
        assert!(!err.user_message().contains("denied access"));
        let public = Error::from(err);
        assert_eq!(public.status_code(), 401);
        assert!(!public.to_string().contains("denied access"));
        assert!(!public.to_string().contains("access_denied"));
        assert_eq!(session.get(STATE_KEY), None);
        assert_eq!(session.get(VERIFIER_KEY), None);
    }

    #[tokio::test]
    async fn complete_callback_params_provider_misconfig_error_is_not_a_cancel() {
        let provider = OAuthProvider::github("id", "secret");
        for code in ["redirect_uri_mismatch", "server_error", "invalid_scope"] {
            let session = Session::empty();
            session.put(STATE_KEY, "expected-state");
            session.put(VERIFIER_KEY, "v");
            let err = complete_callback_params(
                &provider,
                &session,
                "https://app.example/cb",
                &params(&[("error", code), ("state", "expected-state")]),
            )
            .await
            .unwrap_err();
            assert!(matches!(err, CallbackError::ProviderRejected(_)), "{code}");
            assert!(err.to_string().contains(code));
            assert_eq!(Error::from(err).status_code(), 401);
            assert_eq!(session.get(STATE_KEY), None);
        }
    }

    #[tokio::test]
    async fn complete_callback_params_never_echoes_attacker_text() {
        let provider = OAuthProvider::github("id", "secret");
        let evil = "x\r\nFORGED log line \u{1b}[31m";
        for (error, desc) in [
            (evil, evil),
            ("access_denied", evil),
            ("server_error", "ok description"),
        ] {
            let session = Session::empty();
            session.put(STATE_KEY, "expected-state");
            session.put(VERIFIER_KEY, "v");
            let err = complete_callback_params(
                &provider,
                &session,
                "https://app.example/cb",
                &params(&[
                    ("error", error),
                    ("error_description", desc),
                    ("state", "expected-state"),
                ]),
            )
            .await
            .unwrap_err();
            assert!(err.is_user_facing(), "{err:?}");
            let text = format!("{err} {err:?}");
            assert!(!text.contains("FORGED") && !text.contains('\r') && !text.contains('\n'));
            assert_eq!(Error::from(err).status_code(), 401);
        }
    }

    #[tokio::test]
    async fn complete_callback_params_forged_error_without_state_is_a_mismatch() {
        let provider = OAuthProvider::github("id", "secret");
        let session = Session::empty();
        session.put(STATE_KEY, "expected-state");
        session.put(VERIFIER_KEY, "v");
        let err = complete_callback_params(
            &provider,
            &session,
            "https://app.example/cb",
            &params(&[("error", "server_error")]),
        )
        .await
        .unwrap_err();
        assert_eq!(err, CallbackError::StateMismatch);
        assert!(err.is_user_facing());
        assert_eq!(session.get(STATE_KEY), None);
    }

    #[tokio::test]
    async fn complete_callback_params_without_a_code_is_an_error_not_a_panic() {
        let provider = OAuthProvider::google("id", "secret");
        let session = Session::empty();
        session.put(STATE_KEY, "expected-state");
        session.put(VERIFIER_KEY, "some-verifier");
        let err = complete_callback_params(
            &provider,
            &session,
            "https://app.example/cb",
            &params(&[("state", "expected-state")]),
        )
        .await
        .unwrap_err();
        assert_eq!(err, CallbackError::StateMismatch);
        assert_eq!(session.get(STATE_KEY), None);
    }

    #[tokio::test]
    async fn complete_callback_params_replayed_callback_is_state_expired() {
        let provider = OAuthProvider::google("id", "secret");
        let session = Session::empty(); // flow already consumed by the first click
        let err = complete_callback_params(
            &provider,
            &session,
            "https://app.example/cb",
            &params(&[("code", "c"), ("state", "s")]),
        )
        .await
        .unwrap_err();
        assert_eq!(err, CallbackError::StateExpired);
        assert_eq!(Error::from(err).status_code(), 401);
    }

    #[test]
    fn callback_error_maps_provider_unavailable_to_a_500() {
        let err = CallbackError::ProviderUnavailable("down".to_string());
        assert!(!err.is_user_facing());
        assert_eq!(Error::from(err).status_code(), 500);
        assert!(CallbackError::ProviderRejected("no".to_string()).is_user_facing());
    }

    // --- complete_callback: happy path, against a real local fake provider ---

    type CapturedForm = Arc<Mutex<Option<HashMap<String, String>>>>;

    /// Spins up a tiny real HTTP server (a bound TCP socket, not a mock
    /// crate — none exists in this workspace) standing in for a provider's
    /// `/token` + `/userinfo` endpoints, so `complete_callback`'s actual
    /// `reqwest` calls exercise the real request/response round trip: PKCE
    /// verifier submission, bearer-auth on the userinfo call, JSON
    /// deserialization — not a hand-stubbed shortcut around any of it.
    async fn spawn_fake_provider(
        token_json: Value,
        userinfo_json: Value,
    ) -> (String, CapturedForm) {
        let captured: CapturedForm = Arc::new(Mutex::new(None));
        let expected_access_token = token_json
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        let capture = captured.clone();
        let token_route = post(move |Form(body): Form<HashMap<String, String>>| {
            let capture = capture.clone();
            let resp = token_json.clone();
            async move {
                *capture.lock().unwrap() = Some(body);
                axum::Json(resp)
            }
        });

        let userinfo_route = get(move |headers: HeaderMap| {
            let resp = userinfo_json.clone();
            let expected = expected_access_token.clone();
            async move {
                let auth = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth != format!("Bearer {expected}") {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(json!({"error": "bad bearer token"})),
                    )
                        .into_response();
                }
                axum::Json(resp).into_response()
            }
        });

        let router = Router::new()
            .route("/token", token_route)
            .route("/userinfo", userinfo_route);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{addr}"), captured)
    }

    #[tokio::test]
    async fn complete_callback_exchanges_the_code_and_fetches_the_identity() {
        let token_json = json!({"access_token": "fake-access-token", "token_type": "bearer"});
        let userinfo_json = json!({
            "sub": "999",
            "email": "grace@example.com",
            "email_verified": true,
            "name": "Grace Hopper",
        });
        let (base_url, captured_token_body) = spawn_fake_provider(token_json, userinfo_json).await;

        let mut provider = OAuthProvider::google("client-id", "client-secret");
        provider.token_url = format!("{base_url}/token");
        provider.userinfo_url = format!("{base_url}/userinfo");

        let session = Session::empty();
        let redirect_resp = authorize_redirect(&provider, &session, "https://app.example/cb");
        let location = redirect_resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let state = query_params(location).remove("state").unwrap();
        let stashed_verifier = session.get(VERIFIER_KEY).unwrap();

        let identity = complete_callback(
            &provider,
            &session,
            "https://app.example/cb",
            "the-code",
            &state,
        )
        .await
        .unwrap();

        assert_eq!(identity.provider, "google");
        assert_eq!(identity.subject, "999");
        assert_eq!(identity.email.as_deref(), Some("grace@example.com"));
        assert!(identity.email_verified);
        assert_eq!(identity.name.as_deref(), Some("Grace Hopper"));

        // The exchange sent the *original* PKCE verifier this session generated,
        // not a re-derived or empty one — proves the session round trip, not
        // just that some string made it into the request.
        let sent = captured_token_body.lock().unwrap().clone().unwrap();
        assert_eq!(sent.get("code_verifier"), Some(&stashed_verifier));
        assert_eq!(sent.get("code"), Some(&"the-code".to_string()));
        assert_eq!(
            sent.get("grant_type"),
            Some(&"authorization_code".to_string())
        );
        assert_eq!(sent.get("client_id"), Some(&"client-id".to_string()));
        assert_eq!(
            sent.get("client_secret"),
            Some(&"client-secret".to_string())
        );
        assert_eq!(
            sent.get("redirect_uri"),
            Some(&"https://app.example/cb".to_string())
        );

        // Single-use: gone from the session after a successful exchange too.
        assert_eq!(session.get(STATE_KEY), None);
        assert_eq!(session.get(VERIFIER_KEY), None);
    }

    #[tokio::test]
    async fn github_falls_back_to_the_emails_endpoint_when_the_profile_email_is_private() {
        let token_json = json!({"access_token": "gh-token"});
        let userinfo_json = json!({"id": 555, "email": Value::Null, "login": "octocat"});
        let emails_json = json!([
            {"email": "not-primary@example.com", "primary": false, "verified": true},
            {"email": "primary@example.com", "primary": true, "verified": true},
        ]);

        let (base_url, _captured) = spawn_fake_provider(token_json, userinfo_json).await;
        // Reuse the same fake server's listener for the emails endpoint too by
        // mounting a second server — simpler than threading a third route
        // through `spawn_fake_provider`'s shared signature.
        let emails_route = get(move || {
            let resp = emails_json.clone();
            async move { axum::Json(resp) }
        });
        let emails_router = Router::new().route("/emails", emails_route);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emails_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, emails_router).await.unwrap();
        });

        let mut provider = OAuthProvider::github("client-id", "client-secret");
        provider.token_url = format!("{base_url}/token");
        provider.userinfo_url = format!("{base_url}/userinfo");
        provider.emails_url = Some(format!("http://{emails_addr}/emails"));

        let session = Session::empty();
        let redirect_resp = authorize_redirect(&provider, &session, "https://app.example/cb");
        let location = redirect_resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let state = query_params(location).remove("state").unwrap();

        let identity = complete_callback(
            &provider,
            &session,
            "https://app.example/cb",
            "code",
            &state,
        )
        .await
        .unwrap();

        assert_eq!(identity.provider, "github");
        assert_eq!(identity.subject, "555");
        assert_eq!(identity.email.as_deref(), Some("primary@example.com"));
        assert!(identity.email_verified);
    }

    /// GitHub's `/login/oauth/access_token` answers a bad or already-used
    /// code with `200 OK` and an `{"error": "..."}` body, not an HTTP 4xx —
    /// so `error_for_status()` alone can't catch it. This must surface as
    /// the same `401`-class rejection a real 4xx would, not fall through to
    /// the generic "no access_token" `500` (which would misreport the
    /// caller's expired/replayed code as our own server error).
    #[tokio::test]
    async fn a_200_ok_token_response_carrying_an_error_field_is_rejected_not_a_500() {
        let error_json = json!({
            "error": "bad_verification_code",
            "error_description": "The code passed is incorrect or expired.",
        });
        let token_route = post(move || {
            let resp = error_json.clone();
            async move { axum::Json(resp) }
        });
        let router = Router::new().route("/token", token_route);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let mut provider = OAuthProvider::github("client-id", "client-secret");
        provider.token_url = format!("http://{addr}/token");

        let session = Session::empty();
        let redirect_resp = authorize_redirect(&provider, &session, "https://app.example/cb");
        let location = redirect_resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let state = query_params(location).remove("state").unwrap();

        let err = complete_callback(
            &provider,
            &session,
            "https://app.example/cb",
            "bad-code",
            &state,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.status_code(),
            401,
            "a provider-reported code-exchange error must read as unauthorized, not a 500"
        );
    }

    /// Runs a callback against a fake `/token` answering `status` + `body`.
    async fn token_exchange_error(status: u16, body: &'static str) -> CallbackError {
        let token_route = post(move || async move {
            (
                axum::http::StatusCode::from_u16(status).unwrap(),
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body,
            )
        });
        let router = Router::new().route("/token", token_route);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut provider = OAuthProvider::github("client-id", "client-secret");
        provider.token_url = format!("http://{addr}/token");
        let session = Session::empty();
        let resp = authorize_redirect(&provider, &session, "https://app.example/cb");
        let location = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let state = query_params(location).remove("state").unwrap();
        complete_callback_params(
            &provider,
            &session,
            "https://app.example/cb",
            &params(&[("code", "c"), ("state", state.as_str())]),
        )
        .await
        .unwrap_err()
    }

    #[tokio::test]
    async fn token_endpoint_5xx_is_provider_unavailable() {
        let err = token_exchange_error(503, "upstream down").await;
        assert!(
            matches!(err, CallbackError::ProviderUnavailable(_)),
            "{err:?}"
        );
        assert!(!err.is_user_facing());
    }

    #[tokio::test]
    async fn token_endpoint_misconfiguration_is_provider_unavailable() {
        let err = token_exchange_error(401, r#"{"error":"invalid_client"}"#).await;
        assert!(
            matches!(err, CallbackError::ProviderUnavailable(_)),
            "{err:?}"
        );
        let err = token_exchange_error(400, r#"{"error":"redirect_uri_mismatch"}"#).await;
        assert!(
            matches!(err, CallbackError::ProviderUnavailable(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn token_endpoint_visitor_caused_errors_are_provider_rejected() {
        let err = token_exchange_error(
            400,
            r#"{"error":"invalid_request","error_description":"Malformed code"}"#,
        )
        .await;
        assert!(matches!(err, CallbackError::ProviderRejected(_)), "{err:?}");
        let err = token_exchange_error(200, r#"{"error":"bad_verification_code"}"#).await;
        assert!(matches!(err, CallbackError::ProviderRejected(_)), "{err:?}");
        let err = token_exchange_error(200, r#"{"error":"incorrect_client_credentials"}"#).await;
        assert!(
            matches!(err, CallbackError::ProviderUnavailable(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_code_is_refused_without_a_token_request() {
        // Unroutable token_url: any request would be ProviderUnavailable.
        let mut provider = OAuthProvider::github("client-id", "client-secret");
        provider.token_url = "http://127.0.0.1:1/token".to_string();
        let session = Session::empty();
        let resp = authorize_redirect(&provider, &session, "https://app.example/cb");
        let location = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let state = query_params(location).remove("state").unwrap();
        let err = complete_callback_params(
            &provider,
            &session,
            "https://app.example/cb",
            &params(&[("code", ""), ("state", state.as_str())]),
        )
        .await
        .unwrap_err();
        assert_eq!(err, CallbackError::StateMismatch);
        assert!(err.is_user_facing());
    }

    #[tokio::test]
    async fn token_endpoint_invalid_grant_is_provider_rejected() {
        let err = token_exchange_error(400, r#"{"error":"invalid_grant"}"#).await;
        assert!(matches!(err, CallbackError::ProviderRejected(_)), "{err:?}");
        assert!(err.is_user_facing());
    }

    /// `custom()` is the escape hatch for any OAuth2/OIDC provider that isn't
    /// `google`/`github` — exercise it end to end (not just construct one and
    /// never call it), including that its `parse_identity` function is what
    /// actually runs, not a built-in parser silently substituted for it.
    fn parse_widget_identity(json: &Value) -> Option<OAuthIdentity> {
        Some(OAuthIdentity {
            provider: "widget", // overwritten by complete_callback regardless
            subject: json.get("widget_id")?.as_str()?.to_string(),
            email: json.get("mail").and_then(Value::as_str).map(String::from),
            email_verified: json
                .get("mail_confirmed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            name: None,
        })
    }

    #[tokio::test]
    async fn a_custom_provider_uses_its_own_parser_and_endpoints() {
        let token_json = json!({"access_token": "widget-token"});
        // A deliberately non-google/non-github JSON shape — proves the custom
        // parser (not `parse_google_identity`/`parse_github_identity`) ran.
        let userinfo_json =
            json!({"widget_id": "w-1", "mail": "w@example.com", "mail_confirmed": true});
        let (base_url, _captured) = spawn_fake_provider(token_json, userinfo_json).await;

        let provider = OAuthProvider::custom(
            "widget",
            "client-id",
            "client-secret",
            "https://widget.example/authorize",
            format!("{base_url}/token"),
            format!("{base_url}/userinfo"),
            "widget:profile",
            parse_widget_identity,
        );
        // `custom` doesn't expose `emails_url`; confirm the emails fallback
        // stays inert (`complete_callback` gates it on `emails_url.is_some()`).
        assert!(provider.emails_url.is_none());

        let session = Session::empty();
        let redirect_resp = authorize_redirect(&provider, &session, "https://app.example/cb");
        let location = redirect_resp
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let params = query_params(location);
        assert_eq!(params.get("scope").unwrap(), "widget:profile");
        let state = params.get("state").unwrap().clone();

        let identity = complete_callback(
            &provider,
            &session,
            "https://app.example/cb",
            "code",
            &state,
        )
        .await
        .unwrap();

        assert_eq!(identity.provider, "widget");
        assert_eq!(identity.subject, "w-1");
        assert_eq!(identity.email.as_deref(), Some("w@example.com"));
        assert!(identity.email_verified);
    }

    // --- find_or_create_user, against a real in-memory SQLite repo ----------

    mod find_or_create {
        use super::*;
        use onrush_orm::{Changeset, Repo, toasty};
        use std::collections::BTreeMap;

        #[derive(Clone, toasty::Model, Resource)]
        struct User {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            email: String,
            #[unique]
            oauth_subject: Option<String>,
            confirmed_at: Option<i64>,
        }
        impl OAuthUser for User {
            fn row_id(&self) -> i64 {
                self.id
            }
            fn email_confirmed(&self) -> bool {
                self.confirmed_at.is_some()
            }
            fn oauth_subject(&self) -> Option<&str> {
                self.oauth_subject.as_deref()
            }
        }

        async fn repo() -> Option<Repo> {
            let repo =
                crate::test_support::connect_i64(|| Repo::builder().register::<User>()).await?;
            crate::test_support::reset(&repo, &["users"]).await;
            Some(repo)
        }

        fn identity(subject: &str, email: Option<&str>, verified: bool) -> OAuthIdentity {
            OAuthIdentity {
                provider: "google",
                subject: subject.to_string(),
                email: email.map(String::from),
                email_verified: verified,
                name: None,
            }
        }

        #[tokio::test]
        async fn creates_a_new_user_from_a_verified_identity() {
            let Some(repo) = repo().await else { return };
            let user: User = find_or_create_user(&repo, &identity("1", Some("a@b.com"), true))
                .await
                .unwrap();
            assert_eq!(user.email, "a@b.com");
            assert_eq!(user.oauth_subject.as_deref(), Some("google:1"));
        }

        #[tokio::test]
        async fn a_returning_login_matches_by_oauth_subject_without_touching_email() {
            let Some(repo) = repo().await else { return };
            let created: User = find_or_create_user(&repo, &identity("2", Some("a@b.com"), true))
                .await
                .unwrap();
            // Same subject, a completely different (and unverified) email claim
            // this time — the subject match must win outright; the row's own
            // stored email must not change to the new claim.
            let found: User =
                find_or_create_user(&repo, &identity("2", Some("different@b.com"), false))
                    .await
                    .unwrap();
            assert_eq!(found.id, created.id);
            assert_eq!(found.email, "a@b.com");
        }

        #[tokio::test]
        async fn refuses_linking_an_unconfirmed_local_account() {
            let Some(repo) = repo().await else { return };
            let mut params = BTreeMap::new();
            params.insert("email".to_string(), "existing@b.com".to_string());
            let existing: User = repo
                .create_with::<User>(Changeset::new().cast(&params, User::EMAIL))
                .await
                .unwrap();
            assert!(existing.oauth_subject.is_none());

            assert!(
                find_or_create_user::<User>(&repo, &identity("3", Some("existing@b.com"), true))
                    .await
                    .is_err()
            );
            let unchanged = repo.fetch::<User>(existing.id).await.unwrap().unwrap();
            assert!(unchanged.oauth_subject.is_none());
        }

        #[tokio::test]
        async fn confirmed_local_email_can_link_but_existing_subject_cannot_be_overwritten() {
            let Some(repo) = repo().await else { return };
            let user = repo
                .create_with::<User>(
                    Changeset::new()
                        .put(User::EMAIL, "confirmed@example.test")
                        .put(User::CONFIRMED_AT, 1_i64),
                )
                .await
                .unwrap();
            let linked = find_or_create_user::<User>(
                &repo,
                &identity("confirmed", Some("confirmed@example.test"), true),
            )
            .await
            .unwrap();
            assert_eq!(linked.id, user.id);
            assert!(
                find_or_create_user::<User>(
                    &repo,
                    &identity("different", Some("confirmed@example.test"), true)
                )
                .await
                .is_err()
            );
        }

        #[tokio::test]
        async fn does_not_link_on_an_unverified_email_claim() {
            let Some(repo) = repo().await else { return };
            let mut params = BTreeMap::new();
            params.insert("email".to_string(), "victim@b.com".to_string());
            repo.create_with::<User>(Changeset::new().cast(&params, User::EMAIL))
                .await
                .unwrap();

            let err =
                find_or_create_user::<User>(&repo, &identity("4", Some("victim@b.com"), false))
                    .await
                    .unwrap_err();
            assert_eq!(err.status_code(), 401);

            // The existing account is untouched — no oauth_subject was stamped
            // from an unverified claim.
            let victim = repo
                .find_by_column::<User>("email", "victim@b.com")
                .await
                .unwrap()
                .unwrap();
            assert!(victim.oauth_subject.is_none());
        }

        #[tokio::test]
        async fn no_email_at_all_and_no_subject_match_is_an_error_not_a_bare_account() {
            let Some(repo) = repo().await else { return };
            let err = find_or_create_user::<User>(&repo, &identity("5", None, false))
                .await
                .unwrap_err();
            assert_eq!(err.status_code(), 401);
        }

        /// `find_or_create_user`'s race-loser recovery (see its doc comment)
        /// only fires on `Error::Conflict` specifically — this pins the
        /// assumption it depends on: a duplicate `#[unique] oauth_subject`
        /// really does surface as that exact variant, not some other error
        /// shape the `match` wouldn't catch. (The actual concurrent-request
        /// race that recovery handles isn't reproducible deterministically in
        /// a unit test — both callers would need to reach `create_with`
        /// before either's write lands, a timing window a single-threaded
        /// test can't force — so this pins the premise the recovery logic
        /// relies on instead.)
        #[tokio::test]
        async fn a_duplicate_oauth_subject_create_conflicts_the_way_the_race_recovery_expects() {
            let Some(repo) = repo().await else { return };
            let cs = |email: &str| {
                Changeset::new()
                    .put(User::OAUTH_SUBJECT, "google:racer")
                    .put(User::EMAIL, email)
            };
            repo.create_with::<User>(cs("first@b.com")).await.unwrap();
            let err = repo
                .create_with::<User>(cs("second@b.com"))
                .await
                .unwrap_err();
            assert!(
                matches!(err, onrush_core::Error::Conflict(_)),
                "unexpected error shape: {err:?}"
            );
        }
    }

    // --- Overridden column consts: lookup, link and create go through them -----------------------

    mod renamed_columns {
        use super::*;
        use onrush_orm::{Changeset, FieldRef, Repo, toasty};

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "rn_oauth_users"]
        struct User {
            #[key]
            #[auto]
            id: i64,
            #[unique]
            #[rush(required)]
            mail: String,
            #[unique]
            provider_key: Option<String>,
            confirmed_at: Option<i64>,
        }
        impl OAuthUser for User {
            const OAUTH_SUBJECT_FIELD: FieldRef<Self, Option<String>> =
                FieldRef::new("provider_key");
            const EMAIL_FIELD: FieldRef<Self, String> = FieldRef::new("mail");
            fn row_id(&self) -> i64 {
                self.id
            }
            fn email_confirmed(&self) -> bool {
                self.confirmed_at.is_some()
            }
            fn oauth_subject(&self) -> Option<&str> {
                self.provider_key.as_deref()
            }
        }

        fn identity(subject: &str, email: &str) -> OAuthIdentity {
            OAuthIdentity {
                provider: "google",
                subject: subject.to_string(),
                email: Some(email.to_string()),
                email_verified: true,
                name: None,
            }
        }

        #[tokio::test]
        async fn create_find_and_link_through_renamed_columns() {
            let Some(repo) =
                crate::test_support::connect_i64(|| Repo::builder().register::<User>()).await
            else {
                return;
            };
            crate::test_support::reset(&repo, &["rn_oauth_users"]).await;
            // Create: both renamed columns are written.
            let created: User = find_or_create_user(&repo, &identity("1", "a@b.com"))
                .await
                .unwrap();
            assert_eq!(created.mail, "a@b.com");
            assert_eq!(created.provider_key.as_deref(), Some("google:1"));
            // Find by the renamed subject column.
            let found: User = find_or_create_user(&repo, &identity("1", "other@b.com"))
                .await
                .unwrap();
            assert_eq!(found.id, created.id);
            // Link a confirmed local account by the renamed email column.
            let local = repo
                .create_with::<User>(
                    Changeset::new()
                        .put(User::MAIL, "local@b.com")
                        .put(User::CONFIRMED_AT, 1_i64),
                )
                .await
                .unwrap();
            let linked: User = find_or_create_user(&repo, &identity("2", "local@b.com"))
                .await
                .unwrap();
            assert_eq!(linked.id, local.id);
            assert_eq!(linked.provider_key.as_deref(), Some("google:2"));
        }
    }

    // --- K8: the same linking policy over a `Uuid`-keyed user ------------------------------------

    mod find_or_create_uuid {
        use super::*;
        use onrush_orm::uuid::Uuid;
        use onrush_orm::{Changeset, Repo, toasty};

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "k8_oauth_users"]
        struct UUser {
            #[key]
            #[auto]
            id: Uuid,
            #[unique]
            #[rush(required)]
            email: String,
            #[unique]
            oauth_subject: Option<String>,
            confirmed_at: Option<i64>,
        }
        impl OAuthUser for UUser {
            fn row_id(&self) -> Uuid {
                self.id
            }
            fn email_confirmed(&self) -> bool {
                self.confirmed_at.is_some()
            }
            fn oauth_subject(&self) -> Option<&str> {
                self.oauth_subject.as_deref()
            }
        }

        async fn repo() -> Option<Repo> {
            let repo =
                crate::test_support::connect_uuid(|| Repo::builder().register::<UUser>()).await?;
            crate::test_support::reset(&repo, &["k8_oauth_users"]).await;
            Some(repo)
        }

        fn identity(subject: &str, email: Option<&str>, verified: bool) -> OAuthIdentity {
            OAuthIdentity {
                provider: "google",
                subject: subject.to_string(),
                email: email.map(String::from),
                email_verified: verified,
                name: None,
            }
        }

        #[tokio::test]
        async fn creates_a_user_and_a_returning_login_finds_it_by_subject() {
            let Some(repo) = repo().await else { return };
            let created: UUser = find_or_create_user(&repo, &identity("1", Some("a@b.com"), true))
                .await
                .unwrap();
            assert_eq!(created.oauth_subject.as_deref(), Some("google:1"));
            let found: UUser =
                find_or_create_user(&repo, &identity("1", Some("other@b.com"), false))
                    .await
                    .unwrap();
            assert_eq!(found.id, created.id);
            assert_eq!(found.row_id(), created.id);
        }

        #[tokio::test]
        async fn an_unconfirmed_or_unverified_claim_never_links_a_uuid_account() {
            let Some(repo) = repo().await else { return };
            let existing = repo
                .create_with::<UUser>(Changeset::new().put(UUser::EMAIL, "victim@b.com"))
                .await
                .unwrap();
            // Unconfirmed local email: refused.
            assert!(
                find_or_create_user::<UUser>(&repo, &identity("3", Some("victim@b.com"), true))
                    .await
                    .is_err()
            );
            // Unverified provider claim: 401, and nothing is stamped.
            let err =
                find_or_create_user::<UUser>(&repo, &identity("4", Some("victim@b.com"), false))
                    .await
                    .unwrap_err();
            assert_eq!(err.status_code(), 401);
            let unchanged = repo.fetch::<UUser>(existing.id).await.unwrap().unwrap();
            assert!(unchanged.oauth_subject.is_none());
        }

        #[tokio::test]
        async fn link_by_verified_email_stamps_the_uuid_row_and_cannot_be_overwritten() {
            let Some(repo) = repo().await else { return };
            let user = repo
                .create_with::<UUser>(
                    Changeset::new()
                        .put(UUser::EMAIL, "confirmed@example.test")
                        .put(UUser::CONFIRMED_AT, 1_i64),
                )
                .await
                .unwrap();
            let linked = find_or_create_user::<UUser>(
                &repo,
                &identity("confirmed", Some("confirmed@example.test"), true),
            )
            .await
            .unwrap();
            assert_eq!(linked.id, user.id);
            assert_eq!(linked.oauth_subject.as_deref(), Some("google:confirmed"));
            // A second provider identity cannot take over the linked row.
            assert!(
                find_or_create_user::<UUser>(
                    &repo,
                    &identity("different", Some("confirmed@example.test"), true)
                )
                .await
                .is_err()
            );
        }
    }
}
