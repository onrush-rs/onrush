//! [`TokenVerifier`] — how a Bearer token is validated into a principal.
//!
//! The Resource Server is transport- and issuer-agnostic: it extracts the Bearer token and
//! hands it to a verifier. [`BuiltinVerifier`] validates onrush's own [HMAC tokens](super::token)
//! against the app secret; the external-IdP verifiers (JWKS / introspection, Phase 7) implement
//! the same trait behind the `oauth-external` feature.

use async_trait::async_trait;

use super::token;

/// The outcome of validating a Bearer token: who it authenticates and what it may do.
///
/// `#[non_exhaustive]`, and built through [`new`](Self::new) +
/// [`with_issued_at`](Self::with_issued_at) rather than a struct literal — deliberately, because
/// this type is public *and* app-constructed: [`OAuth::with_verifier`](super::OAuth::with_verifier)
/// and the `oauth-external` JWT verifier are exactly this crate's own [`TokenVerifier`]
/// implementations, and a third-party one looks the same. A plain `pub` field added later (`exp`,
/// `client_id`, whatever a future claim turns out to be) would silently break every such impl's
/// struct literal — "missing field" in someone else's crate, on someone else's schedule. Going
/// through a constructor now means it only ever breaks once: the `issued_at` field, added for
/// issue #180, *does* require an existing literal-constructing `TokenVerifier` to switch to
/// `VerifiedToken::new(...)` (E0639), and a destructuring pattern
/// `let VerifiedToken { subject, scopes } = …` now needs a `..` rest pattern (E0638) — each a
/// one-line fix, and no field added after this one forces either change again. `auth_time`
/// (issue #182) is exactly that promise being kept: a new builder method
/// ([`with_auth_time`](Self::with_auth_time)), no new break — confirmed by an out-of-crate
/// `TokenVerifier` written against the #180-era API (`VerifiedToken::new(...).with_issued_at(...)`,
/// no `with_auth_time` call) still compiling unchanged.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VerifiedToken {
    /// The token subject (a user id string for first-party tokens).
    pub subject: String,
    /// The granted scopes.
    pub scopes: Vec<String>,
    /// When the token was issued (`iat`, epoch seconds) — `None` when the issuer legitimately
    /// doesn't say. An external JWT may omit `iat` entirely; a verifier that can't supply a real
    /// value must leave this `None` rather than invent one (see
    /// [`McpCtx::token`](crate::McpCtx::token)
    /// for what a tool does with it — credential-epoch binding, the reason this field exists).
    pub issued_at: Option<i64>,
    /// The OIDC Core `auth_time` claim — when the end-user authentication occurred, as opposed
    /// to when *this particular token* was minted. Added for issue #182: `issued_at` alone can't
    /// bound a refresh chain, because a refresh grant re-stamps `iat` on every rotation. A
    /// verifier that carries `auth_time` through rotation unchanged (the built-in AS does, via
    /// `RefreshClaims::auth_time`) lets an app compare *this* against a password-change epoch
    /// instead, and the whole family dies with the password. `None` — same rule as
    /// `issued_at` — when the issuer genuinely doesn't say: `auth_time` is OPTIONAL in OIDC Core,
    /// and a legacy refresh token issued before this field existed has none to carry forward.
    pub auth_time: Option<i64>,
    /// The session-revocation epoch the token was minted at (see
    /// [`TokenClaims::rev`](super::token::TokenClaims::rev)). Only meaningful for a verifier
    /// whose [`carries_revocation_epoch`](TokenVerifier::carries_revocation_epoch) is `true`.
    pub revocation_epoch: Option<i64>,
}

impl VerifiedToken {
    /// Build a verified token for `subject` and its granted `scopes`, with no issued-at or
    /// auth-time claim. Attach them with [`with_issued_at`](Self::with_issued_at) /
    /// [`with_auth_time`](Self::with_auth_time) when the verifier has them.
    pub fn new(subject: impl Into<String>, scopes: Vec<String>) -> Self {
        VerifiedToken {
            subject: subject.into(),
            scopes,
            issued_at: None,
            auth_time: None,
            revocation_epoch: None,
        }
    }

    /// Attach the session-revocation epoch the token was minted at. Only the built-in
    /// verifier sets it; see [`TokenVerifier::carries_revocation_epoch`].
    pub fn with_revocation_epoch(mut self, epoch: Option<i64>) -> Self {
        self.revocation_epoch = epoch;
        self
    }

    /// Attach the token's issued-at claim (`iat`, epoch seconds) — `None` if the verifier
    /// doesn't have one, which is a legitimate answer, not a caller error.
    pub fn with_issued_at(mut self, issued_at: Option<i64>) -> Self {
        self.issued_at = issued_at;
        self
    }

    /// Attach the token's `auth_time` claim (epoch seconds) — `None` if the verifier doesn't
    /// have one. Never derive this from `issued_at`/`exp`/"now": a fabricated value defeats the
    /// whole point (see the field's own docs).
    pub fn with_auth_time(mut self, auth_time: Option<i64>) -> Self {
        self.auth_time = auth_time;
        self
    }
}

/// Why a token was rejected — shaped after the OAuth 2.0 Bearer error codes (RFC 6750).
#[derive(Debug, Clone)]
pub enum AuthError {
    /// The token is missing, malformed, expired, or for the wrong audience → `401`.
    InvalidToken(String),
}

impl AuthError {
    /// An `invalid_token` rejection.
    pub fn invalid_token(msg: impl Into<String>) -> Self {
        AuthError::InvalidToken(msg.into())
    }

    /// The OAuth error code for the `WWW-Authenticate` challenge.
    pub fn code(&self) -> &'static str {
        match self {
            AuthError::InvalidToken(_) => "invalid_token",
        }
    }

    /// The human-readable description.
    pub fn description(&self) -> &str {
        match self {
            AuthError::InvalidToken(m) => m,
        }
    }
}

/// What a verifier needs from the request to validate a token: the secret ring (for HMAC
/// verification + rotation) and the expected audience (this resource).
pub struct VerifyCtx<'a> {
    /// The app's accepted signing secrets, current first.
    pub secrets: Vec<&'a str>,
    /// The canonical resource identifier a token must be bound to.
    pub audience: &'a str,
}

/// Validates a Bearer token into a [`VerifiedToken`]. Implementations decide the issuer model
/// (built-in HMAC, external JWKS, token introspection).
#[async_trait]
pub trait TokenVerifier: Send + Sync {
    /// Validate `token`, returning the authenticated principal or an [`AuthError`].
    async fn verify(&self, token: &str, ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError>;

    /// Whether this verifier's subjects are **first-party user ids**: the subject was minted by
    /// this app from an authenticated app session, so one in the canonical user-id text (an
    /// integer, or a lowercase hyphenated uuid: [`AnyId`](onrush_core::AnyId)'s `Display`) may be
    /// trusted as an internal user id ([`Actor::User`](onrush_core::Actor::User)).
    ///
    /// Defaults to `false`, which is the only safe answer for a foreign issuer: an external IdP
    /// picks its own `sub` values, and one that happens to be numeric (or a uuid) names *its*
    /// principal, not user `n` in this app's database. Leaving it `false` keeps such a token from being
    /// authorized as an internal user; link external identities to accounts explicitly with
    /// [`OAuth::map_subject`](super::OAuth::map_subject).
    fn subjects_are_first_party(&self) -> bool {
        false
    }

    /// Whether this verifier's tokens carry the app's session-revocation epoch
    /// ([`VerifiedToken::revocation_epoch`]), so that — when the app installed a
    /// [`SessionAuthVerifier`](onrush_web::authz::SessionAuthVerifier) — the Resource Server must
    /// check it and reject a token whose epoch is missing or stale. `false` (the default) is
    /// right for any verifier whose tokens aren't minted from this app's sessions: an external
    /// IdP's tokens are not reached by `revoke_sessions` (revoke them at the IdP, or via
    /// introspection / [`OAuth::map_subject`](super::OAuth::map_subject) account state).
    fn carries_revocation_epoch(&self) -> bool {
        false
    }
}

/// Validates onrush's own [HMAC access tokens](super::token) against the app secret, enforcing
/// the signature, expiry, and **audience binding**.
pub struct BuiltinVerifier;

#[async_trait]
impl TokenVerifier for BuiltinVerifier {
    async fn verify(&self, token: &str, ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError> {
        let claims = token::verify_any(&ctx.secrets, token)
            .ok_or_else(|| AuthError::invalid_token("the access token is invalid or expired"))?;
        // Audience binding: a token minted for another resource must not be accepted here.
        if claims.aud != ctx.audience {
            return Err(AuthError::invalid_token(
                "the access token was issued for a different resource",
            ));
        }
        // The built-in AS always stamps a real `iat` at mint time (see `builtin_as`'s issuance
        // code) — this is never a guess. `auth_time` is passed through exactly as the AS set it:
        // `Some` for every token whose grant originated after issue #182, `None` only for an
        // access token rotated from a refresh token that predates it (see
        // `builtin_as::RefreshClaims::auth_time`'s docs) — never backfilled from `iat`.
        Ok(VerifiedToken::new(claims.sub.clone(), claims.scopes())
            .with_issued_at(Some(claims.iat))
            .with_auth_time(claims.auth_time)
            .with_revocation_epoch(claims.rev))
    }

    /// These tokens are onrush's own: the subject is the app user id the built-in AS recorded
    /// from the signed-in session (the session's canonical id text, unchanged), so it *is* a
    /// first-party user id.
    fn subjects_are_first_party(&self) -> bool {
        true
    }

    /// The built-in AS stamps the user's session epoch into every token it mints.
    fn carries_revocation_epoch(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::token::{TokenClaims, issue, now_secs};
    use super::*;

    const SECRET: &str = "verifier-test-secret-key-base-00000000000";
    const AUD: &str = "https://api.example.com/mcp";

    fn token_with(aud: &str, scope: &str) -> String {
        token_with_auth_time(aud, scope, Some(now_secs()))
    }

    /// Like [`token_with`], with control over the raw `auth_time` claim — for asserting that the
    /// verifier passes it through unchanged, `None` included (the legacy-refresh-token case).
    fn token_with_auth_time(aud: &str, scope: &str, auth_time: Option<i64>) -> String {
        issue(
            SECRET,
            &TokenClaims {
                sub: "7".into(),
                scope: scope.into(),
                aud: aud.into(),
                exp: now_secs() + 600,
                iat: now_secs(),
                auth_time,
                client_id: None,
                rev: None,
            },
        )
    }

    #[tokio::test]
    async fn builtin_accepts_a_valid_audience_bound_token() {
        let ctx = VerifyCtx {
            secrets: vec![SECRET],
            audience: AUD,
        };
        let v = BuiltinVerifier
            .verify(&token_with(AUD, "mcp:read"), &ctx)
            .await
            .unwrap();
        assert_eq!(v.subject, "7");
        assert_eq!(v.scopes, vec!["mcp:read"]);
        // The built-in verifier passes `auth_time` through exactly as the token claims it.
        assert!(v.auth_time.is_some());
        // The built-in verifier always knows `iat` — it minted the token.
        assert!(v.issued_at.is_some());
    }

    #[tokio::test]
    async fn builtin_never_backfills_a_missing_auth_time() {
        // Stands in for an access token rotated from a legacy (pre-#182) refresh token, whose
        // `RefreshClaims` has no `auth_time` to carry forward. `iat` is still real (this token
        // was still minted just now); `auth_time` must stay `None`, never defaulted to `iat`,
        // `now`, or anything else that would quietly resurrect the bug #182 closes.
        let ctx = VerifyCtx {
            secrets: vec![SECRET],
            audience: AUD,
        };
        let v = BuiltinVerifier
            .verify(&token_with_auth_time(AUD, "mcp:read", None), &ctx)
            .await
            .unwrap();
        assert!(v.issued_at.is_some());
        assert_eq!(v.auth_time, None);
    }

    #[tokio::test]
    async fn builtin_rejects_wrong_audience_and_bad_token() {
        let ctx = VerifyCtx {
            secrets: vec![SECRET],
            audience: AUD,
        };
        // Wrong audience.
        assert!(
            BuiltinVerifier
                .verify(&token_with("https://evil/mcp", "mcp:read"), &ctx)
                .await
                .is_err()
        );
        // Garbage.
        assert!(BuiltinVerifier.verify("nonsense", &ctx).await.is_err());
    }
}
