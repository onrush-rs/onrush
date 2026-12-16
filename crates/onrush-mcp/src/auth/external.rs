//! External-IdP token verification (feature `oauth-external`).
//!
//! [`JwtVerifier`] validates JWT access tokens issued by an external OAuth 2.1 / OIDC
//! Authorization Server against its **JWKS** (RS256/ES256), checking the signature, issuer,
//! audience, and expiry. It implements [`TokenVerifier`], so onrush stays a pure Resource
//! Server — `OAuth::external(issuer)` wires it in, and the protected-resource metadata
//! advertises the external issuer for client discovery.
//!
//! The JWKS is discovered from the issuer's `/.well-known/openid-configuration` (or a JWKS URI
//! set directly), fetched over HTTPS (rustls, via `reqwest`), and cached; an unknown `kid`
//! triggers a refetch (key rotation).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;

#[cfg(test)]
use super::token::now_secs;
use super::verifier::{AuthError, TokenVerifier, VerifiedToken, VerifyCtx};

/// kid → decoding key.
type Keys = HashMap<String, Arc<DecodingKey>>;

/// The cached JWKS plus when it was last fetched (to bound refetch frequency).
struct Jwks {
    keys: Keys,
    fetched_at: Option<Instant>,
    attempted_at: Option<Instant>,
}

/// Verifies JWT access tokens from an external IdP against its JWKS.
pub struct JwtVerifier {
    issuer: String,
    /// Audience override; when `None`, the endpoint's own resource id (`VerifyCtx::audience`).
    audience: Option<String>,
    jwks_uri: Option<String>,
    discovery_uri: Option<String>,
    algorithms: Vec<Algorithm>,
    jwks: Arc<Mutex<Jwks>>,
    refresh: tokio::sync::Mutex<()>,
    max_age: Duration,
    refresh_backoff: Duration,
}

impl JwtVerifier {
    /// Verify tokens from an OIDC `issuer`: its `/.well-known/openid-configuration` is fetched
    /// to discover the JWKS endpoint.
    pub fn oidc(issuer: impl Into<String>) -> Self {
        let issuer = issuer.into();
        let discovery_uri = Some(format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        ));
        JwtVerifier {
            issuer,
            audience: None,
            jwks_uri: None,
            discovery_uri,
            algorithms: vec![Algorithm::RS256, Algorithm::ES256],
            jwks: Arc::new(Mutex::new(Jwks {
                keys: HashMap::new(),
                fetched_at: None,
                attempted_at: None,
            })),
            refresh: tokio::sync::Mutex::new(()),
            max_age: Duration::from_secs(300),
            refresh_backoff: Duration::from_secs(60),
        }
    }

    /// Point straight at a JWKS URI (skipping OIDC discovery).
    pub fn jwks_uri(mut self, uri: impl Into<String>) -> Self {
        self.jwks_uri = Some(uri.into());
        self.discovery_uri = None;
        self
    }

    /// Require a specific audience (default: the endpoint's resource id).
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// Restrict the accepted signing algorithms (default: RS256 + ES256).
    pub fn algorithms(mut self, algorithms: Vec<Algorithm>) -> Self {
        self.algorithms = algorithms;
        self
    }

    /// Maximum trusted age of fetched keys (default five minutes). After this
    /// age verification fails closed until refresh succeeds, even for known kids.
    /// A shorter value tightens key-retirement latency at an availability cost.
    pub fn max_key_age(mut self, age: Duration) -> Self {
        self.max_age = age.max(Duration::from_millis(1));
        self
    }

    /// Minimum interval between refresh attempts, including failures (default 60s).
    pub fn refresh_backoff(mut self, backoff: Duration) -> Self {
        self.refresh_backoff = backoff.max(Duration::from_millis(1));
        self
    }

    fn cached_key(&self, kid: &str) -> Option<Arc<DecodingKey>> {
        let cache = self.jwks.lock().unwrap_or_else(|e| e.into_inner());
        if cache.fetched_at?.elapsed() >= self.max_age {
            return None;
        }
        cache.keys.get(kid).cloned()
    }

    async fn key_for(&self, kid: &str) -> Result<Arc<DecodingKey>, AuthError> {
        if let Some(key) = self.cached_key(kid) {
            return Ok(key);
        }
        // Do not enqueue an unbounded set of refresh waiters during an IdP outage.
        let _refresh = self
            .refresh
            .try_lock()
            .map_err(|_| AuthError::invalid_token("JWKS refresh in progress; retry"))?;
        if let Some(key) = self.cached_key(kid) {
            return Ok(key);
        }
        {
            let mut cache = self.jwks.lock().unwrap_or_else(|e| e.into_inner());
            if cache
                .attempted_at
                .is_some_and(|t| t.elapsed() < self.refresh_backoff)
            {
                return Err(AuthError::invalid_token(
                    "JWKS refresh backoff; retry later",
                ));
            }
            // Stamp before I/O, including malformed/failed/cancelled requests.
            cache.attempted_at = Some(Instant::now());
        }
        let fetched_at = Instant::now();
        let keys = tokio::time::timeout(Duration::from_secs(10), async {
            let uri = match &self.jwks_uri {
                Some(uri) => uri.clone(),
                None => self.discover_jwks_uri().await?,
            };
            parse_jwks(&http_get(&uri).await?)
        })
        .await
        .map_err(|_| AuthError::invalid_token("identity provider deadline exceeded"))??;
        {
            let mut cache = self.jwks.lock().unwrap_or_else(|e| e.into_inner());
            cache.keys = keys;
            cache.fetched_at = Some(fetched_at);
        }
        self.cached_key(kid)
            .ok_or_else(|| AuthError::invalid_token("no trusted signing key"))
    }

    async fn discover_jwks_uri(&self) -> Result<String, AuthError> {
        let disco = self
            .discovery_uri
            .as_ref()
            .ok_or_else(|| AuthError::invalid_token("no JWKS source configured"))?;
        let body = http_get(disco).await?;
        let doc: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| AuthError::invalid_token(format!("invalid discovery document: {e}")))?;
        doc.get("jwks_uri")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| AuthError::invalid_token("discovery document has no jwks_uri"))
    }
}

#[async_trait]
impl TokenVerifier for JwtVerifier {
    async fn verify(&self, token: &str, ctx: &VerifyCtx<'_>) -> Result<VerifiedToken, AuthError> {
        let header = decode_header(token)
            .map_err(|e| AuthError::invalid_token(format!("malformed token header: {e}")))?;
        let kid = header
            .kid
            .ok_or_else(|| AuthError::invalid_token("token header has no `kid`"))?;
        if !self.algorithms.contains(&header.alg) {
            return Err(AuthError::invalid_token(
                "unsupported token signing algorithm",
            ));
        }
        let key = self.key_for(&kid).await?;

        let audience = self.audience.as_deref().unwrap_or(ctx.audience);
        let mut validation = Validation::new(header.alg);
        // The header algorithm already passed the configured allowlist above.
        // jsonwebtoken requires this list to match the decoding key family.
        validation.algorithms = vec![header.alg];
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.set_audience(&[audience]);

        let data = decode::<Claims>(token, key.as_ref(), &validation)
            .map_err(|e| AuthError::invalid_token(format!("token validation failed: {e}")))?;
        let scopes = data.claims.scopes();
        // `iat` is an OPTIONAL claim in RFC 7519 — an external IdP may not send one. Passing it
        // straight through as `Option` (never a default like `0`) is the whole point: it's the
        // verified value or nothing, never a guess. Same rule for `auth_time` (OIDC Core, also
        // OPTIONAL) — never defaulted to `iat` or "now": either would silently defeat the reason
        // an app reaches for `auth_time` instead of `iat` in the first place (issue #182).
        Ok(VerifiedToken::new(data.claims.sub, scopes)
            .with_issued_at(data.claims.iat)
            .with_auth_time(data.claims.auth_time))
    }
}

/// The token claims onrush reads (jsonwebtoken validates `iss`/`aud`/`exp` itself).
#[derive(Debug, Deserialize)]
struct Claims {
    sub: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    scp: Option<Vec<String>>,
    /// Issued-at — optional per RFC 7519 §4.1.6, unlike the `exp`/`aud`/`iss` this verifier
    /// already requires `jsonwebtoken` to validate. Left `None` rather than defaulted to `0`
    /// when absent, so a caller downstream (`McpCtx::token`) can't mistake "the IdP didn't say"
    /// for "issued at the Unix epoch".
    #[serde(default)]
    iat: Option<i64>,
    /// The OIDC Core `auth_time` claim (time of end-user authentication) — OPTIONAL there too,
    /// same as `iat` is in RFC 7519. Left `None` when absent rather than defaulted to `iat` or
    /// the current time: either default would make `McpCtx::token`'s `authorized_at()` lie about
    /// having a real answer, which is worse than admitting there isn't one (see
    /// `TokenInfo::authorized_at`'s docs).
    #[serde(default)]
    auth_time: Option<i64>,
}

impl Claims {
    /// Granted scopes — the space-delimited `scope` string or the `scp` array (both are used in
    /// the wild).
    fn scopes(&self) -> Vec<String> {
        if let Some(scope) = &self.scope {
            scope.split_whitespace().map(str::to_string).collect()
        } else if let Some(scp) = &self.scp {
            scp.clone()
        } else {
            Vec::new()
        }
    }
}

/// One JWK (RSA only for now; EC support is a follow-on).
#[derive(Debug, Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwksDoc {
    keys: Vec<Jwk>,
}

/// Parse a JWKS document into decoding keys (skips non-RSA / incomplete entries).
fn parse_jwks(body: &str) -> Result<Keys, AuthError> {
    let doc: JwksDoc = serde_json::from_str(body)
        .map_err(|e| AuthError::invalid_token(format!("invalid JWKS: {e}")))?;
    let mut keys = Keys::new();
    for jwk in doc.keys {
        if jwk.kty != "RSA" {
            continue;
        }
        if let (Some(kid), Some(n), Some(e)) = (jwk.kid, jwk.n, jwk.e) {
            let key = DecodingKey::from_rsa_components(&n, &e)
                .map_err(|err| AuthError::invalid_token(format!("invalid RSA JWK: {err}")))?;
            keys.insert(kid, Arc::new(key));
        }
    }
    Ok(keys)
}

/// Fetch a URL's body over HTTPS (rustls). Used for OIDC discovery + JWKS.
async fn http_get(url: &str) -> Result<String, AuthError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| AuthError::invalid_token("invalid identity provider URL"))?;
    // HTTP is allowed only on loopback for local IdP integration tests/development.
    let loopback = parsed.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && loopback) {
        return Err(AuthError::invalid_token("identity provider must use HTTPS"));
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| AuthError::invalid_token("identity provider client failed"))?;
    let mut response = client
        .get(parsed)
        .send()
        .await
        .map_err(|_| AuthError::invalid_token("identity provider unavailable"))?;
    if !response.status().is_success() {
        return Err(AuthError::invalid_token(
            "identity provider returned an error",
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AuthError::invalid_token("identity provider response failed"))?
    {
        if body.len().saturating_add(chunk.len()) > 256 * 1024 {
            return Err(AuthError::invalid_token(
                "identity provider response too large",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|_| AuthError::invalid_token("identity provider response invalid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header};
    use serde::Serialize;

    // A throwaway RSA-2048 keypair generated for this test only (never used elsewhere).
    const PRIV_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAlQzR0xV0RKNEI29vFsqE37dzdHyuPohoXfmFCG6tP87IJkeM\nrzBWgxt2d0pWe0NeDybnUDr2mxyH4mgdETWwm34Bl4BblldXWNwLWXbJBXp5R8cR\nA/uNbFGFbH6oOckFPQWz18iKxzUPsj7s7TUkIAjLeq9kAlfDoOhCAcMOWdlKlhSW\n0zs8ydMrcZjhv3GuRoog0LorCupflOq2S1giml+m0E3b2Y190jlovVRgwmKfNFOc\nPn4PDjqfTFauigtNFW/1b5QnLWbw08LUPK6sj6CQs4svyrMz1EgV7lLBkw5yBLr0\n0QZVbVL9TDlOrZ5bH6v1ykws5SxbjoYqw/DTBQIDAQABAoIBABIn2Js8vsfpl1A1\nr7N4Ac16fC7RTSxC02u3DDRlvubJ2mmHR6TDX5ZizwBi5rvnDdsMoxqLxCRKymaS\nxg+lmZinNaxtrzpV80bYru074eqv63wJzJHOn4B1Qapglz9KtD+lpS2AuR7g4MOW\nlKekVH0udRLBsI30gNjl0byDNQlOlgb3bgpDsc5QxQytDMSwuUpTKGHJaiiGmZGl\ndQZ/XGk+PwfGmte+rkgoDdUWGvCr+uBwBiHK/nF/CAiROA93jCY3+PDJkP7svvUW\nIjaFvNm4f+Qer1BEWiOp7gwhrbApS6Bhm+8E8gcmbtnQWFuvb+RKXy2uJqaLhO2c\npaXuKpUCgYEAxV5Exdvk/LoZuhD9kdqNRbxsX0mRYc12ziwDE9MnWZFP9VGTQrqK\njDh545wzrMBBp1oJAsJADeR+5B+CvF8Lt0b0O7xZGSVnXhml8j+88bildywnafzL\nWSfaVdqKCCG5YJxwELSBP5shLOnlWmX9bjaIxDZbhKMgPe93Mz7j2pcCgYEAwVP8\nKpMJSNDR/tDPWC0P1Elz1hXefGgcHXm9YR22xNjftetznIqNH+FQPnJbvWEeABSw\n0IUnMk7J89IAuZwdhF53InFAEHwX4nQrVf1Upeqo00eeqv80hB8Bh5I80R031CKy\ndgiLl/NWmJwTjk1X40RUsRx5xSELM99WLo/tfsMCgYAk9TILmtGWQYLvxJ624SXz\nGQVyEmSW29KTaMpqu+9yZjOCzHO22xd2ilzIskc64gVpQQLO8XDtKQxZy0y/2Uxo\nVXEGfo5wlwB0LnlUk3reCKVzW2FGB4BMgZnw2atfOnFsFd8mQaayMmpT7rhz5QU/\nzhZuJ3+bprAy6NR5VB12oQKBgQCsY759HEXwJzzJ8tqhLvVpf+IJ6dBNsOw5IGBN\npBhg6V56sqyRzz5OSjSqqoDBm0MMIWcVWVZ9VqJgh0dcOyha631iOgg9atpFdP9b\nmx0LIfdPBxMmOZFTqu5LPIx8j4hD4niuJaqMYVE7nhkWEEOphTncAJ9Yt8FsjN8l\nf/PvzwKBgA19ZWCe3vBKoKXClqoXXI7nHJxg+UDGBCylPDqTKXVhPvdmo5B2oYqE\n2BRtjjdoEKSyiaw1pJi30E5BwBTw5JA/paRLMKw7bdek3D7lBTKRQxChi4rpLJRJ\nkK9DKYobyq86fNYdAh4uNkHdbfkkKa0gzqkQ6FnKsjfPH7alCU58\n-----END RSA PRIVATE KEY-----\n";

    const JWKS_N: &str = "lQzR0xV0RKNEI29vFsqE37dzdHyuPohoXfmFCG6tP87IJkeMrzBWgxt2d0pWe0NeDybnUDr2mxyH4mgdETWwm34Bl4BblldXWNwLWXbJBXp5R8cRA_uNbFGFbH6oOckFPQWz18iKxzUPsj7s7TUkIAjLeq9kAlfDoOhCAcMOWdlKlhSW0zs8ydMrcZjhv3GuRoog0LorCupflOq2S1giml-m0E3b2Y190jlovVRgwmKfNFOcPn4PDjqfTFauigtNFW_1b5QnLWbw08LUPK6sj6CQs4svyrMz1EgV7lLBkw5yBLr00QZVbVL9TDlOrZ5bH6v1ykws5SxbjoYqw_DTBQ";

    const ISSUER: &str = "https://idp.example";
    const AUD: &str = "https://api.example.com/mcp";
    const KID: &str = "test-key";

    #[derive(Serialize)]
    struct TestClaims {
        sub: String,
        scope: String,
        iss: String,
        aud: String,
        exp: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        iat: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        auth_time: Option<i64>,
    }

    fn jwks_json() -> String {
        format!(
            r#"{{ "keys": [ {{ "kty": "RSA", "kid": "{KID}", "use": "sig", "alg": "RS256", "n": "{JWKS_N}", "e": "AQAB" }} ] }}"#
        )
    }

    /// A verifier seeded from the JWKS JSON (no network).
    fn verifier() -> JwtVerifier {
        let keys = parse_jwks(&jwks_json()).unwrap();
        JwtVerifier {
            issuer: ISSUER.into(),
            audience: None,
            jwks_uri: None,
            discovery_uri: None,
            algorithms: vec![Algorithm::RS256],
            jwks: Arc::new(Mutex::new(Jwks {
                keys,
                fetched_at: Some(Instant::now()),
                attempted_at: None,
            })),
            refresh: tokio::sync::Mutex::new(()),
            max_age: Duration::from_secs(300),
            refresh_backoff: Duration::from_secs(60),
        }
    }

    fn sign(iss: &str, aud: &str, scope: &str, exp_offset: i64) -> String {
        sign_with_iat(iss, aud, scope, exp_offset, Some(now_secs()))
    }

    /// Like [`sign`], with control over whether the token carries `iat` at all — an external IdP
    /// legitimately may not send one (RFC 7519 §4.1.6 makes it OPTIONAL). Never sets `auth_time`
    /// (see [`sign_with_claims`] for a token that does).
    fn sign_with_iat(
        iss: &str,
        aud: &str,
        scope: &str,
        exp_offset: i64,
        iat: Option<i64>,
    ) -> String {
        sign_with_claims(iss, aud, scope, exp_offset, iat, None)
    }

    /// Like [`sign_with_iat`], with control over `auth_time` too — an external IdP legitimately
    /// may not send this one either (OIDC Core makes it OPTIONAL, same as `iat` in RFC 7519).
    fn sign_with_claims(
        iss: &str,
        aud: &str,
        scope: &str,
        exp_offset: i64,
        iat: Option<i64>,
        auth_time: Option<i64>,
    ) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(KID.into());
        let claims = TestClaims {
            sub: "42".into(),
            scope: scope.into(),
            iss: iss.into(),
            aud: aud.into(),
            exp: now_secs() + exp_offset,
            iat,
            auth_time,
        };
        let key = EncodingKey::from_rsa_pem(PRIV_PEM.as_bytes()).unwrap();
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    fn ctx() -> VerifyCtx<'static> {
        VerifyCtx {
            secrets: vec![],
            audience: AUD,
        }
    }

    #[test]
    fn jwks_parses_into_a_key() {
        let keys = parse_jwks(&jwks_json()).unwrap();
        assert!(keys.contains_key(KID));
    }

    #[tokio::test]
    async fn a_valid_jwt_verifies_with_subject_and_scopes() {
        let v = verifier();
        let token = sign(ISSUER, AUD, "mcp:read mcp:write", 600);
        let result = v.verify(&token, &ctx()).await.unwrap();
        assert_eq!(result.subject, "42");
        assert_eq!(result.scopes, vec!["mcp:read", "mcp:write"]);
        assert!(result.issued_at.is_some());
    }

    #[tokio::test]
    async fn a_jwt_with_no_iat_verifies_with_issued_at_none() {
        // RFC 7519 §4.1.6 makes `iat` OPTIONAL — an IdP that omits it isn't malformed, and this
        // verifier must not paper over the gap with a `0` (Unix-epoch) default. That default
        // would compare as "older than everything", which is a fail-open bug in the opposite
        // direction of the one epoch binding exists to close.
        let v = verifier();
        let token = sign_with_iat(ISSUER, AUD, "mcp:read", 600, None);
        let result = v.verify(&token, &ctx()).await.unwrap();
        assert_eq!(result.subject, "42");
        assert_eq!(result.issued_at, None);
        // `sign_with_iat` never sets `auth_time` either — confirms this verifier doesn't invent
        // one from `iat`/`now` when the token is silent on both.
        assert_eq!(result.auth_time, None);
    }

    #[tokio::test]
    async fn a_jwt_with_auth_time_verifies_with_the_claim() {
        // The standard OIDC `auth_time` claim, read straight through — the whole point of the
        // external verifier's half of issue #182.
        let v = verifier();
        let auth_time = now_secs() - 999;
        let token = sign_with_claims(
            ISSUER,
            AUD,
            "mcp:read",
            600,
            Some(now_secs()),
            Some(auth_time),
        );
        let result = v.verify(&token, &ctx()).await.unwrap();
        assert_eq!(result.auth_time, Some(auth_time));
    }

    #[tokio::test]
    async fn a_jwt_with_iat_but_no_auth_time_verifies_with_authorized_at_none() {
        // `auth_time` is OPTIONAL in OIDC Core even when `iat` is present — an IdP can send one
        // without the other. This verifier must not fall back to `iat`: that would silently
        // reintroduce exactly the "auth_time == iat" bug #182 exists to close, just at the
        // external-verifier boundary instead of the built-in AS's refresh path.
        let v = verifier();
        let token = sign_with_claims(ISSUER, AUD, "mcp:read", 600, Some(now_secs()), None);
        let result = v.verify(&token, &ctx()).await.unwrap();
        assert!(result.issued_at.is_some());
        assert_eq!(result.auth_time, None);
    }

    #[tokio::test]
    async fn wrong_audience_issuer_and_expiry_are_rejected() {
        let v = verifier();
        assert!(
            v.verify(&sign(ISSUER, "https://evil/mcp", "mcp:read", 600), &ctx())
                .await
                .is_err()
        );
        assert!(
            v.verify(&sign("https://evil-idp", AUD, "mcp:read", 600), &ctx())
                .await
                .is_err()
        );
        // Past the default 60s exp leeway.
        assert!(
            v.verify(&sign(ISSUER, AUD, "mcp:read", -3600), &ctx())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_unknown_kid_has_no_key() {
        // The seeded verifier can't refetch in tests, so a token signed under an unknown kid
        // (here: a garbage token) fails to find a key.
        let v = verifier();
        assert!(v.verify("not.a.jwt", &ctx()).await.is_err());
    }
    #[tokio::test]
    async fn real_network_refresh_retires_known_keys_and_recovers_with_bounds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let body = Arc::new(Mutex::new(jwks_json()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (served, counted) = (body.clone(), calls.clone());
        let app = axum::Router::new().route(
            "/jwks",
            axum::routing::get(move || {
                let (served, counted) = (served.clone(), counted.clone());
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    served.lock().unwrap().clone()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let v = Arc::new(
            JwtVerifier::oidc(ISSUER)
                .jwks_uri(format!("http://{addr}/jwks"))
                .max_key_age(Duration::from_secs(5))
                .refresh_backoff(Duration::from_secs(60)),
        );
        let token = sign(ISSUER, AUD, "mcp:read", 600);
        v.verify(&token, &ctx()).await.unwrap();
        *body.lock().unwrap() = r#"{"keys":[]}"#.into();
        {
            let mut cache = v.jwks.lock().unwrap();
            cache.fetched_at = Some(Instant::now() - Duration::from_secs(6));
            cache.attempted_at = None;
        }
        assert!(
            v.verify(&token, &ctx()).await.is_err(),
            "retired known kid must expire"
        );
        let count = calls.load(Ordering::SeqCst);
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let (v, token) = (v.clone(), token.clone());
            tasks.push(tokio::spawn(async move { v.verify(&token, &ctx()).await }));
        }
        for task in tasks {
            assert!(task.await.unwrap().is_err());
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            count,
            "backoff covers an empty JWKS"
        );
        *body.lock().unwrap() = jwks_json();
        v.jwks.lock().unwrap().attempted_at = None;
        v.verify(&token, &ctx()).await.unwrap();
        *body.lock().unwrap() = "malformed".into();
        {
            let mut cache = v.jwks.lock().unwrap();
            cache.fetched_at = Some(Instant::now() - Duration::from_secs(6));
            cache.attempted_at = None;
        }
        assert!(
            v.verify(&token, &ctx()).await.is_err(),
            "no stale fallback on refresh failure"
        );
        *body.lock().unwrap() = "x".repeat(256 * 1024 + 1);
        v.jwks.lock().unwrap().attempted_at = None;
        assert!(http_get(&format!("http://{addr}/jwks")).await.is_err());
        server.abort();
    }

    // Independent acceptance: let real monotonic time expire the cache, rather
    // than editing fetched_at inside the verifier under test.
    #[tokio::test]
    async fn real_elapsed_key_age_rejects_a_retired_known_kid() {
        let body = Arc::new(Mutex::new(jwks_json()));
        let served = body.clone();
        let app = axum::Router::new().route(
            "/jwks",
            axum::routing::get(move || {
                let body = served.clone();
                async move { body.lock().unwrap().clone() }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // Warm the HTTP/TLS runtime before measuring the short cache lifetime.
        http_get(&format!("http://{addr}/jwks")).await.unwrap();
        let v = JwtVerifier::oidc(ISSUER)
            .jwks_uri(format!("http://{addr}/jwks"))
            .max_key_age(Duration::from_millis(250))
            .refresh_backoff(Duration::from_millis(1));
        let token = sign(ISSUER, AUD, "mcp:read", 600);
        v.verify(&token, &ctx()).await.unwrap();
        *body.lock().unwrap() = r#"{"keys":[]}"#.into();
        v.verify(&token, &ctx()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(v.verify(&token, &ctx()).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn real_network_deadline_and_redirect_are_enforced() {
        let app = axum::Router::new()
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    "{}"
                }),
            )
            .route(
                "/redirect",
                axum::routing::get(|| async { axum::response::Redirect::temporary("/slow") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(http_get(&format!("http://{addr}/redirect")).await.is_err());
        let started = Instant::now();
        assert!(http_get(&format!("http://{addr}/slow")).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(8));
        server.abort();
    }
}
