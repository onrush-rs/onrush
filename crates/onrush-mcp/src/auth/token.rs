//! The built-in MCP access token: a self-contained, audience-bound, HMAC-signed token.
//!
//! Shape: `base64url(claims_json) . base64url(hmac_sha256(secret, MAC_CONTEXT || payload))`.
//! It carries OAuth claims (subject, scopes, audience, expiry) so the [Resource
//! Server](super::verifier::BuiltinVerifier) validates it with no database round-trip. The MAC
//! is keyed by the app's `secret_key_base` under a **distinct context string** — the same
//! domain-separation discipline as the tokens of `onrush_auth`, so a
//! session cookie or a password-reset token can never be replayed as an MCP access token.
//!
//! The built-in [Authorization Server](super) (Phase 6) mints these with [`issue`]; the
//! Resource Server verifies them with [`verify_any`].

use serde::{Deserialize, Serialize};

use onrush_core::crypto::{b64_decode, b64_encode, constant_time_eq, sign_hmac_sha256};

/// Seconds since the Unix epoch.
///
/// Re-exported from [`onrush_core::crypto`] rather than implemented here — one clock
/// reading behind every `exp`/`iat`/`auth_time` in the framework. Kept `pub` under this
/// path because the crate's OAuth integration tests mint claims against it.
pub use onrush_core::crypto::now_secs_i64 as now_secs;

/// Domain separation for the MAC — distinct from sessions and onrush-auth tokens, so a token
/// signed for one purpose can't verify for another even though the key is shared.
const MAC_CONTEXT: &str = "onrush-mcp.access.v1:";

/// The claims carried by a built-in access token (a minimal OAuth/JWT-style claim set).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenClaims {
    /// The subject — the principal the token authenticates (for first-party tokens, the user id's
    /// canonical text: decimal for an integer id, a lowercase hyphenated uuid for a uuid id).
    pub sub: String,
    /// Space-delimited granted scopes (the OAuth `scope` convention).
    #[serde(default)]
    pub scope: String,
    /// The audience — the resource this token is bound to (the MCP endpoint URL). A token
    /// minted for another resource is rejected.
    pub aud: String,
    /// Expiry, epoch seconds.
    pub exp: i64,
    /// Issued-at, epoch seconds.
    #[serde(default)]
    pub iat: i64,
    /// The OIDC Core `auth_time` claim — when the end-user authentication that started this
    /// grant occurred. Unlike `iat`, this does **not** reset on refresh rotation: the built-in
    /// AS's `grant_refresh` (`auth::builtin_as`) copies it straight from the presented refresh
    /// token's own `auth_time` into both the new access token and the rotated refresh token, so
    /// it is stable across an entire refresh family, not just one token. `None` only for a
    /// refresh token issued before this claim existed (see `RefreshClaims::auth_time`'s docs for
    /// why that case must stay `None` rather than being backfilled from the rotation time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_time: Option<i64>,
    /// The OAuth client the token was issued to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// The user's session-revocation epoch at the moment they authorized this grant
    /// ([`SessionAuthVerifier::revocation_epoch`](onrush_web::authz::SessionAuthVerifier::revocation_epoch);
    /// `onrush-auth`: the session's `auth_version`), carried unchanged through refresh rotation.
    /// When the app has installed a session-revocation verifier, a token is accepted only while
    /// this is still current for `sub` — so `revoke_sessions` reaches it. `None` for a token
    /// minted with no verifier installed, or before this claim existed; with a verifier
    /// installed such a token is rejected (fail closed). Part of the signed payload, so it
    /// cannot be edited; the MAC framing is untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<i64>,
}

impl TokenClaims {
    /// The granted scopes as a list.
    pub fn scopes(&self) -> Vec<String> {
        self.scope.split_whitespace().map(str::to_string).collect()
    }
}

/// Issue a signed token for `claims`, keyed by `secret`.
pub fn issue(secret: &str, claims: &TokenClaims) -> String {
    let json = serde_json::to_vec(claims).unwrap_or_default();
    let payload = b64_encode(json);
    let mac = sign(secret, &payload);
    format!("{payload}.{mac}")
}

/// Verify a token's signature (constant-time) and expiry under `secret`, returning its claims.
/// Audience binding is the caller's job (the Resource Server checks `aud`).
pub fn verify(secret: &str, token: &str) -> Option<TokenClaims> {
    let (payload, mac) = token.split_once('.')?;
    let expected = sign(secret, payload);
    if !constant_time_eq(expected.as_bytes(), mac.as_bytes()) {
        return None;
    }
    let json = b64_decode(payload)?;
    let claims: TokenClaims = serde_json::from_slice(&json).ok()?;
    if now_secs() >= claims.exp {
        return None;
    }
    Some(claims)
}

/// Like [`verify`], but tries each secret in order (current first) — supports a
/// `SECRET_KEY_BASE` rotation, the same as the session/onrush-auth layers.
pub fn verify_any(secrets: &[&str], token: &str) -> Option<TokenClaims> {
    secrets.iter().find_map(|s| verify(s, token))
}

/// base64url HMAC-SHA256 of `payload` under `secret`, in the access-token MAC context.
fn sign(secret: &str, payload: &str) -> String {
    mac(MAC_CONTEXT, secret, payload)
}

/// base64url HMAC-SHA256 of `payload` under `secret`, in an arbitrary domain-separation
/// `context` — shared by the access token and the built-in AS's authorization codes (each with
/// its own context string), so a token of one kind can never verify as another.
pub(crate) fn mac(context: &str, secret: &str, payload: &str) -> String {
    // The framing — `context` immediately followed by `payload`, with no separator —
    // is this token's own and stays here: every context string ends in `:`, which is
    // what keeps the concatenation unambiguous. Only the primitives underneath come
    // from `onrush_core::crypto`; see that module's docs on why framing isn't shared.
    let mut input = Vec::with_capacity(context.len() + payload.len());
    input.extend_from_slice(context.as_bytes());
    input.extend_from_slice(payload.as_bytes());
    b64_encode(sign_hmac_sha256(secret.as_bytes(), &input))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "mcp-test-secret-key-base-0000000000000000";

    fn claims(exp_offset: i64) -> TokenClaims {
        TokenClaims {
            sub: "42".into(),
            scope: "mcp:read mcp:write".into(),
            aud: "https://api.example.com/mcp".into(),
            exp: now_secs() + exp_offset,
            iat: now_secs(),
            auth_time: Some(now_secs()),
            client_id: Some("cli".into()),
            rev: None,
        }
    }

    /// Pins the exact bytes the MAC covers, computed independently (Python's `hmac`
    /// over `MAC_CONTEXT || payload`, base64url-unpadded). A round-trip test cannot
    /// catch a framing change — sign and verify would both move together and every
    /// token already issued to a client would silently stop verifying. This can't.
    #[test]
    fn mac_framing_is_pinned_to_a_known_vector() {
        assert_eq!(
            mac(MAC_CONTEXT, SECRET, "PAYLOAD"),
            "wf40HdxQFCTWa9Legr2g40-Cu-VZqoL4yZUKZWCLuQY"
        );
    }

    #[test]
    fn round_trip_recovers_claims() {
        let token = issue(SECRET, &claims(3600));
        let got = verify(SECRET, &token).unwrap();
        assert!(got.auth_time.is_some());
        assert_eq!(got.sub, "42");
        assert_eq!(got.scopes(), vec!["mcp:read", "mcp:write"]);
        assert_eq!(got.aud, "https://api.example.com/mcp");
    }

    #[test]
    fn tamper_wrong_secret_and_expiry_are_rejected() {
        let token = issue(SECRET, &claims(3600));
        assert!(verify("other-secret", &token).is_none());

        let mut tampered = token.clone();
        let flip = if tampered.starts_with('A') { 'B' } else { 'A' };
        tampered.replace_range(0..1, &flip.to_string());
        assert!(verify(SECRET, &tampered).is_none());

        // exp in the past → rejected.
        let expired = issue(SECRET, &claims(-1));
        assert!(verify(SECRET, &expired).is_none());

        // Garbage never panics.
        assert!(verify(SECRET, "no-dot").is_none());
        assert!(verify(SECRET, "a.b").is_none());
    }

    #[test]
    fn rev_round_trips_and_a_legacy_payload_without_it_reads_as_none() {
        let mut c = claims(60);
        c.rev = Some(3);
        assert_eq!(verify(SECRET, &issue(SECRET, &c)).unwrap().rev, Some(3));

        // A token minted before the claim existed: the key is absent, not null.
        let legacy = serde_json::json!({
            "sub": "42", "scope": "mcp:read", "aud": "a", "exp": now_secs() + 60, "iat": 1
        });
        let payload = b64_encode(serde_json::to_vec(&legacy).unwrap());
        let token = format!("{payload}.{}", sign(SECRET, &payload));
        assert_eq!(verify(SECRET, &token).unwrap().rev, None);
    }

    #[test]
    fn verify_any_supports_rotation() {
        let token = issue("old-secret", &claims(60));
        assert_eq!(
            verify_any(&[SECRET, "old-secret"], &token).map(|c| c.sub),
            Some("42".into())
        );
        assert!(verify_any(&[SECRET], &token).is_none());
    }
}
