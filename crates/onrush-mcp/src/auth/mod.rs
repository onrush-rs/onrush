//! OAuth 2.1 **Resource Server** support for an MCP endpoint.
//!
//! onrush is always the Resource Server: it advertises [Protected Resource
//! Metadata](https://www.rfc-editor.org/rfc/rfc9728) (RFC 9728), challenges un-authenticated
//! requests with `401` + `WWW-Authenticate` (the discovery hook MCP clients follow), and
//! validates the Bearer token via a [`TokenVerifier`] — binding it to **this** resource
//! (audience) and enforcing scopes. The token's subject resolves to the call's
//! [`Actor`], so the existing [`Policy`](onrush_web::authz::Policy) path
//! authorizes token clients exactly as it does cookie clients. A subject is only read as an
//! internal user id when the verifier says it is first-party (onrush minted it); a foreign
//! issuer's subject needs an explicit [`OAuth::map_subject`] to name an account.
//!
//! Who *issues* the token is pluggable: [`OAuth::builtin`] uses onrush's own
//! [Authorization Server](super) (Phase 6); an external IdP plugs in via
//! [`OAuth::with_verifier`] (Phase 7).

pub mod builtin_as;
pub mod cimd;
pub mod consent;
#[cfg(feature = "oauth-external")]
pub mod external;
pub mod token;
pub mod verifier;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use onrush_core::{Actor, AnyId};
use onrush_web::AppState;

pub use cimd::{CimdError, CimdResolver, Fetched};
pub use consent::{ConsentPage, ConsentRenderer, html_escape};
pub use verifier::{AuthError, BuiltinVerifier, TokenVerifier, VerifiedToken, VerifyCtx};

/// The RFC 9728 protected-resource metadata path (served at the app origin).
const WELL_KNOWN: &str = "/.well-known/oauth-protected-resource";

/// OAuth Resource Server configuration for an MCP endpoint. Attach it with
/// [`Mcp::oauth`](crate::Mcp::oauth).
#[derive(Clone)]
pub struct OAuth {
    verifier: Arc<dyn TokenVerifier>,
    audience_override: Option<String>,
    authorization_servers: Vec<String>,
    required_scopes: Vec<String>,
    scopes_supported: Vec<String>,
    /// The mounted endpoint path — set by [`routes`](crate::Mcp::routes); used to derive the
    /// resource (audience) identifier when not overridden.
    resource_path: String,
    /// Whether onrush is itself the Authorization Server (the `/authorize` + `/token` endpoints
    /// are mounted, and the app advertises itself as the issuer).
    builtin_as: bool,
    /// Registered OAuth clients (built-in AS): the only `client_id`s + `redirect_uri`s that may
    /// obtain a code. Empty ⇒ the AS issues to no one (secure by default).
    clients: Vec<OAuthClient>,
    /// Access-token lifetime, seconds.
    access_ttl: i64,
    /// Where the built-in AS sends an un-authenticated user to sign in.
    login_path: String,
    /// Authorization codes already redeemed, with their expiries — enforces single use (best
    /// effort, node-local).
    consumed: Arc<Mutex<HashMap<String, i64>>>,
    /// Codes and refresh credentials die with the replay/revocation ledger.
    grant_epoch: String,
    /// Whether anonymous **Dynamic Client Registration** (RFC 7591, **deprecated** — see
    /// [`allow_dynamic_registration`](Self::allow_dynamic_registration)) is enabled; off by
    /// default.
    dynamic_registration: bool,
    /// Dynamically-registered clients (RFC 7591) keyed by `client_id` — node-local, bounded, and
    /// consulted alongside the static [`clients`](Self::clients) when authorizing.
    registered: Arc<Mutex<HashMap<String, (OAuthClient, i64)>>>,
    /// How to fetch a Client ID Metadata Document (CIMD) for an `https://…` `client_id` — opt-in
    /// via [`cimd_resolver`](Self::cimd_resolver); `None` means CIMD clients are not accepted (a
    /// URL-formatted `client_id` is just an unknown client).
    cimd_resolver: Option<Arc<dyn CimdResolver>>,
    cimd_slots: Arc<tokio::sync::Semaphore>,
    cimd_budget: onrush_web::ratelimit::RateLimit,
    /// CIMD resolution outcomes, cached by `client_id` URL with an expiry — node-local, bounded,
    /// so every authorization request doesn't re-fetch the document. A *failed* resolution is
    /// cached too (short TTL): otherwise a repeatedly-presented bad `client_id` triggers a fresh
    /// outbound fetch — and up to the resolver's own timeout of handler stall — on every
    /// unauthenticated `GET /authorize`.
    cimd_cache: Arc<Mutex<HashMap<String, CimdCacheEntry>>>,
    /// Whether the built-in AS issues refresh tokens (opt-in via
    /// [`allow_refresh`](Self::allow_refresh)).
    refresh_enabled: bool,
    /// Refresh-token lifetime, seconds (reset on each rotation).
    refresh_ttl: i64,
    /// Spent refresh-token ids (`jti` → expiry) — enforces single-use rotation (node-local).
    used_refresh: Arc<Mutex<HashMap<String, i64>>>,
    /// Refresh-token families revoked by reuse detection (`family` → expiry) (node-local).
    revoked_families: Arc<Mutex<HashMap<String, i64>>>,
    /// Explicit token-subject → [`Actor`] mapping (opt-in via [`map_subject`](Self::map_subject)).
    /// Required to give a foreign issuer's subject an internal identity.
    subject_map: Option<SubjectMap>,
    /// The host application's own consent-screen renderer (opt-in via
    /// [`consent_renderer`](Self::consent_renderer)); `None` serves onrush's built-in styled,
    /// localized page. See [`consent`]'s module doc.
    consent_renderer: Option<ConsentRenderer>,
}

/// An app-supplied mapping from a verified token subject to the call's [`Actor`].
type SubjectMap = Arc<dyn Fn(&str) -> Actor + Send + Sync>;

/// One [`OAuth::cimd_cache`] entry: the resolution outcome (a client, or why resolving one
/// failed) and its expiry (unix seconds).
type CimdCacheEntry = (Result<OAuthClient, CimdError>, i64);

/// A registered OAuth client for the built-in Authorization Server — statically enrolled
/// ([`OAuth::client`]), dynamically registered ([`OAuth::allow_dynamic_registration`], RFC 7591,
/// deprecated), or resolved from a Client ID Metadata Document ([`OAuth::cimd_resolver`]).
#[derive(Debug, Clone)]
pub struct OAuthClient {
    /// The `client_id` — for a CIMD client, the document's own `https://…` URL.
    pub id: String,
    /// The exact redirect URIs this client may use.
    pub redirect_uris: Vec<String>,
    /// A human-readable name to show on the consent screen, when known (CIMD's `client_name`).
    /// `None` for statically enrolled and RFC 7591-registered clients, which fall back to
    /// displaying the raw `client_id`.
    pub display_name: Option<String>,
}

impl OAuth {
    /// Use onrush's **built-in** Authorization Server: access tokens are onrush's own
    /// audience-bound HMAC [tokens](token), validated against the app secret. The app itself is
    /// advertised as the authorization server.
    pub fn builtin() -> Self {
        OAuth {
            builtin_as: true,
            ..Self::with_verifier(Arc::new(BuiltinVerifier))
        }
    }

    /// Use a custom [`TokenVerifier`] (e.g. an external-IdP JWKS verifier). Advertise the
    /// issuer(s) with [`authorization_server`](Self::authorization_server). onrush does **not**
    /// act as the Authorization Server in this mode.
    pub fn with_verifier(verifier: Arc<dyn TokenVerifier>) -> Self {
        OAuth {
            verifier,
            audience_override: None,
            authorization_servers: Vec::new(),
            required_scopes: Vec::new(),
            scopes_supported: Vec::new(),
            resource_path: String::new(),
            builtin_as: false,
            clients: Vec::new(),
            access_ttl: 3600,
            login_path: "/login".to_string(),
            consumed: Arc::new(Mutex::new(HashMap::new())),
            grant_epoch: {
                use rand::Rng;
                let mut bytes = [0u8; 32];
                rand::rng().fill_bytes(&mut bytes);
                bytes.iter().map(|b| format!("{b:02x}")).collect()
            },
            dynamic_registration: false,
            registered: Arc::new(Mutex::new(HashMap::new())),
            cimd_resolver: None,
            cimd_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            cimd_budget: onrush_web::ratelimit::RateLimit::new(
                30,
                std::time::Duration::from_secs(60),
            ),
            cimd_cache: Arc::new(Mutex::new(HashMap::new())),
            refresh_enabled: false,
            refresh_ttl: 30 * 24 * 3600,
            used_refresh: Arc::new(Mutex::new(HashMap::new())),
            revoked_families: Arc::new(Mutex::new(HashMap::new())),
            subject_map: None,
            consent_renderer: None,
        }
    }

    /// Trust tokens issued by an **external** OIDC Authorization Server (`issuer`): onrush
    /// remains a pure Resource Server and validates JWTs against the issuer's JWKS (RS256/ES256,
    /// audience-bound to this endpoint). The issuer is advertised in protected-resource
    /// discovery so clients know where to authenticate. Requires the `oauth-external` feature.
    #[cfg(feature = "oauth-external")]
    pub fn external(issuer: impl Into<String>) -> Self {
        let issuer = issuer.into();
        let verifier = Arc::new(external::JwtVerifier::oidc(&issuer));
        let mut oauth = Self::with_verifier(verifier);
        oauth.authorization_servers.push(issuer);
        oauth
    }

    /// Register an OAuth client with the built-in AS: its `client_id` and the exact redirect
    /// URIs it may use. Required for the built-in AS to issue codes (it issues to no
    /// unregistered client). Repeatable.
    pub fn client(
        mut self,
        id: impl Into<String>,
        redirect_uris: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.clients.push(OAuthClient {
            id: id.into(),
            redirect_uris: redirect_uris.into_iter().map(Into::into).collect(),
            display_name: None,
        });
        self
    }

    /// Accept **Client ID Metadata Documents** ([CIMD](cimd), draft-ietf-oauth-client-id-metadata-document-00)
    /// on the built-in AS: a `client_id` presented at `/authorize` as an `https://…/…` URL is
    /// fetched, validated, and treated as a client — no registration step, and no server-side
    /// state that grows with every caller. This is MCP's **preferred** mechanism for a client
    /// and server with no prior relationship, replacing [Dynamic Client
    /// Registration](Self::allow_dynamic_registration) (deprecated as of MCP 2026-07-28).
    ///
    /// `resolver` does the actual fetch — inject `onrush_mcp::HttpsResolver` (feature
    /// `oauth-cimd`) for a real HTTPS fetch, or a test double for tests. Resolved clients are
    /// cached node-locally and bounded, the same discipline as
    /// [dynamically-registered](Self::allow_dynamic_registration) ones.
    ///
    /// Because a CIMD client's redirect URI is self-asserted (not developer-vetted), it goes
    /// through the same interactive, CSRF-protected consent screen as a dynamically-registered
    /// client — never auto-consent (see [`allow_dynamic_registration`](Self::allow_dynamic_registration)'s
    /// doc for why).
    pub fn cimd_resolver(mut self, resolver: Arc<dyn CimdResolver>) -> Self {
        self.cimd_resolver = Some(resolver);
        self
    }

    /// Enable anonymous **Dynamic Client Registration** (RFC 7591) on the built-in AS: clients may
    /// self-register at `POST /register` to obtain a `client_id` with no out-of-band setup.
    /// Registration is open (unauthenticated), so it is **off by default**; enable it only when
    /// you want any client to be able to connect. Registered clients are public (PKCE, no
    /// secret), node-local, and bounded in number.
    ///
    /// Because a self-registered client's redirect URI is not developer-vetted, authorization for
    /// these clients is **not** auto-consented: the user is shown an interactive, CSRF-protected
    /// consent screen at `/authorize` (static [`client`](Self::client)s, with trusted redirect
    /// URIs, still auto-consent). This prevents a cross-site request from silently minting an
    /// authorization code to an attacker-registered redirect.
    #[deprecated(
        note = "Dynamic Client Registration (RFC 7591) is deprecated as of MCP 2026-07-28 — \
                prefer `OAuth::cimd_resolver` (Client ID Metadata Documents). This remains \
                available for MCP clients whose only fallback is an authorization server with no \
                CIMD support; see \
                https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration#dynamic-client-registration"
    )]
    pub fn allow_dynamic_registration(mut self) -> Self {
        self.dynamic_registration = true;
        self
    }

    /// Set the access-token lifetime (seconds; default 3600).
    pub fn access_ttl(mut self, seconds: i64) -> Self {
        self.access_ttl = seconds;
        self
    }

    /// Issue **refresh tokens** from the built-in AS (opt-in): each access token is accompanied by
    /// a refresh token the client exchanges (`grant_type=refresh_token`) for a fresh access token
    /// without re-authorizing. Refresh tokens **rotate** on every use (single-use), and presenting
    /// a spent one revokes its whole family — the OAuth 2.1 rotation + reuse-detection discipline,
    /// so a stolen-then-replayed token is caught. Default lifetime 30 days; tune with
    /// [`refresh_ttl`](Self::refresh_ttl).
    ///
    /// **Instance-local and fail-closed on restart.** Authorization codes and
    /// refresh tokens are keyed to a random instance epoch. Restarting invalidates
    /// all outstanding grants together with the in-memory replay ledger, so a
    /// spent or reuse-revoked credential cannot become usable again. Access tokens
    /// retain their normal expiry. Multi-node deployments need sticky routing or
    /// an external authorization server; grants are not portable across instances.
    pub fn allow_refresh(mut self) -> Self {
        self.refresh_enabled = true;
        self
    }

    /// Set the refresh-token lifetime in seconds (implies [`allow_refresh`](Self::allow_refresh);
    /// default 30 days).
    pub fn refresh_ttl(mut self, seconds: i64) -> Self {
        self.refresh_enabled = true;
        self.refresh_ttl = seconds;
        self
    }

    /// Resolve a verified token's subject into the call's [`Actor`] yourself — the account-linking
    /// hook for tokens from an **external** issuer.
    ///
    /// onrush never guesses an internal identity for a foreign subject. The `sub` in an external
    /// IdP's token is a name chosen by *that* IdP: if it happens to be the number `42`, it means
    /// "principal 42 at the IdP", not user `42` in your database — coercing it into
    /// [`Actor::user(42)`](Actor::user) would hand the IdP's principal that user's owner-scoped
    /// rows. So without this hook an external subject authenticates as [`Actor::Anonymous`], and
    /// only [`OAuth::builtin`]'s own tokens (whose subject onrush minted from a signed-in session)
    /// are read as internal user ids.
    ///
    /// Supply the link explicitly, namespaced by the issuer this configuration trusts:
    ///
    /// ```ignore
    /// OAuth::external("https://accounts.example.com")
    ///     .map_subject(|sub| match linked_user_id("https://accounts.example.com", sub) {
    ///         // `id` is your user model's key: an `i64` or a `Uuid` both work.
    ///         Some(id) => Actor::user(id),
    ///         None => Actor::Anonymous,
    ///     })
    /// ```
    ///
    /// The lookup should be a real account link (an `(issuer, subject) → user id` table you
    /// populate when a user connects their IdP account). Parsing the subject as a number and
    /// returning `Actor::user(n)` (or parsing it as a uuid) re-creates exactly the confusion this guards against.
    pub fn map_subject(mut self, f: impl Fn(&str) -> Actor + Send + Sync + 'static) -> Self {
        self.subject_map = Some(Arc::new(f));
        self
    }

    /// Render the built-in AS's consent screen in the host application's own shell, instead of
    /// onrush's built-in page.
    ///
    /// This page is the one surface a third party sees mid-integration — and the moment a user
    /// decides whether to grant an MCP client access to their account — so it should look like
    /// part of the product they just signed into. Without this hook it still renders styled and
    /// localized (see [`consent`]'s module doc); with it, the host owns the whole document.
    ///
    /// The closure receives a [`ConsentPage`] describing the request and returns the complete HTML
    /// document. It **must** embed [`ConsentPage::form_html`] verbatim — that blob is the form's
    /// POST target, its hidden fields, and the CSRF token that makes an approval unforgeable, so
    /// it stays under the AS's control rather than the host's. Markup that doesn't contain it is
    /// treated as a bug: onrush logs a warning and serves its built-in page for that request.
    ///
    /// Taking over the document also takes over the spec obligations onrush's own page satisfies,
    /// which nothing can check for you: display [`ConsentPage::redirect_uri`] in full (the CIMD
    /// security guidance's **MUST** — "clearly display the redirect URI hostname during
    /// authorization") and warn when [`ConsentPage::is_loopback_redirect`] is set (its **SHOULD**).
    /// A user approving a `localhost` redirect has no way to know which local program will receive
    /// the code unless the page tells them.
    ///
    /// ```ignore
    /// OAuth::builtin()
    ///     .cimd_resolver(resolver)
    ///     .consent_renderer(|page| {
    ///         // `page`'s string accessors are raw and client-controlled — escape them (a
    ///         // template engine that escapes by default does this for you).
    ///         render_template!("oauth/consent.html", page = page)
    ///     })
    /// ```
    pub fn consent_renderer(
        mut self,
        render: impl Fn(&ConsentPage) -> String + Send + Sync + 'static,
    ) -> Self {
        self.consent_renderer = Some(Arc::new(render));
        self
    }

    /// Set where the built-in AS sends an un-authenticated user to sign in (default `/login`).
    pub fn login_path(mut self, path: impl Into<String>) -> Self {
        self.login_path = path.into();
        self
    }

    /// Whether onrush is acting as the Authorization Server (internal — gates mounting the AS
    /// endpoints).
    pub(crate) fn is_builtin_as(&self) -> bool {
        self.builtin_as
    }

    /// Override the canonical resource identifier (audience). By default it is the endpoint's
    /// absolute URL (`<host><path>`).
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audience_override = Some(audience.into());
        self
    }

    /// Advertise an authorization server (issuer URL) in the discovery metadata. Repeatable.
    /// Defaults to the app's own origin (the built-in AS) when none is set.
    pub fn authorization_server(mut self, issuer: impl Into<String>) -> Self {
        self.authorization_servers.push(issuer.into());
        self
    }

    /// Require a scope on every call (and advertise it as supported). Repeatable. A call whose
    /// token lacks it gets a `403 insufficient_scope`. This gates the whole endpoint, not one
    /// tool: it cannot tell a read from a write. [`Mcp::write_scope`](crate::Mcp::write_scope)
    /// gates the write tools.
    pub fn require_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        if !self.scopes_supported.contains(&scope) {
            self.scopes_supported.push(scope.clone());
        }
        self.required_scopes.push(scope);
        self
    }

    /// Advertise a supported scope (without requiring it globally). Repeatable.
    pub fn scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        if !self.scopes_supported.contains(&scope) {
            self.scopes_supported.push(scope);
        }
        self
    }

    /// Add a scope to `scopes_supported` (internal — the builder advertises the scopes that
    /// tools need).
    pub(crate) fn advertise_scope(&mut self, scope: &str) {
        if !self.scopes_supported.iter().any(|s| s == scope) {
            self.scopes_supported.push(scope.to_string());
        }
    }

    /// Record the mounted endpoint path (internal — called by the builder's `routes`).
    pub(crate) fn set_path(&mut self, path: &str) {
        self.resource_path = path.to_string();
    }

    /// The canonical resource identifier (audience) for this endpoint.
    fn resource(&self, state: &AppState) -> String {
        self.audience_override.clone().unwrap_or_else(|| {
            format!(
                "{}{}",
                state.host().trim_end_matches('/'),
                self.resource_path
            )
        })
    }

    /// The authorization servers to advertise — the configured ones, or the app's own origin
    /// (the built-in AS) when none are set.
    fn auth_servers(&self, state: &AppState) -> Vec<String> {
        if self.authorization_servers.is_empty() {
            vec![state.host().trim_end_matches('/').to_string()]
        } else {
            self.authorization_servers.clone()
        }
    }

    /// The RFC 9728 protected-resource metadata document.
    pub(crate) fn protected_resource_metadata(&self, state: &AppState) -> Value {
        json!({
            "resource": self.resource(state),
            "authorization_servers": self.auth_servers(state),
            "scopes_supported": self.scopes_supported,
            "bearer_methods_supported": ["header"],
        })
    }

    /// Authenticate a request: extract + verify the Bearer token, enforce required scopes, and
    /// resolve the principal. On any failure, return the `401`/`403` challenge response (which
    /// carries `WWW-Authenticate` with the `resource_metadata` discovery pointer).
    pub(crate) async fn authenticate(
        &self,
        headers: &HeaderMap,
        state: &AppState,
    ) -> Result<OAuthPrincipal, Response> {
        let token = bearer_token(headers).ok_or_else(|| {
            self.challenge(
                state,
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "a Bearer access token is required",
            )
        })?;

        let resource = self.resource(state);
        let ctx = VerifyCtx {
            secrets: state.secrets(),
            audience: &resource,
        };
        let verified = self.verifier.verify(token, &ctx).await.map_err(|e| {
            self.challenge(state, StatusCode::UNAUTHORIZED, e.code(), e.description())
        })?;

        for required in &self.required_scopes {
            if !verified.scopes.iter().any(|s| s == required) {
                return Err(self.challenge(
                    state,
                    StatusCode::FORBIDDEN,
                    "insufficient_scope",
                    &format!("the token is missing the required scope `{required}`"),
                ));
            }
        }

        // Session revocation (`revoke_sessions`: log out everywhere, password change) must reach
        // a token minted before it. Only for a verifier whose tokens this app minted from a
        // session; with no `SessionAuthVerifier` installed the check is a no-op.
        if self.verifier.carries_revocation_epoch() {
            let current = match verified.subject.parse::<AnyId>() {
                Ok(id) => {
                    onrush_web::authz::token_epoch_is_current(state, id, verified.revocation_epoch)
                        .await
                }
                // A subject that isn't a user id cannot be checked: only acceptable when the
                // app has no revocation verifier at all.
                Err(_) => state
                    .get::<onrush_web::SharedSessionAuthVerifier>()
                    .is_none(),
            };
            if !current {
                return Err(self.challenge(
                    state,
                    StatusCode::UNAUTHORIZED,
                    "invalid_token",
                    "the access token has been revoked",
                ));
            }
        }

        Ok(OAuthPrincipal {
            actor: self.actor_for(&verified.subject),
            scopes: verified.scopes,
            issued_at: verified.issued_at,
            auth_time: verified.auth_time,
        })
    }

    /// Resolve a verified subject into the call's [`Actor`]: an app-supplied
    /// [`map_subject`](Self::map_subject) if there is one, else the first-party reading — but
    /// *only* for a verifier that mints its own subjects. A foreign issuer's subject names a
    /// principal in that issuer's realm, so it never stands in for an internal user id.
    fn actor_for(&self, subject: &str) -> Actor {
        match &self.subject_map {
            Some(map) => map(subject),
            None if self.verifier.subjects_are_first_party() => actor_from_subject(subject),
            None => Actor::Anonymous,
        }
    }

    /// Build a Bearer challenge response: the OAuth error as JSON plus a `WWW-Authenticate`
    /// header pointing at the protected-resource metadata (the client's discovery hook).
    fn challenge(
        &self,
        state: &AppState,
        status: StatusCode,
        error: &str,
        description: &str,
    ) -> Response {
        let metadata = format!("{}{}", state.host().trim_end_matches('/'), WELL_KNOWN);
        let header_value = format!(
            "Bearer error=\"{error}\", error_description=\"{description}\", resource_metadata=\"{metadata}\""
        );
        let mut resp = (
            status,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response();
        if let Ok(hv) = HeaderValue::from_str(&header_value) {
            resp.headers_mut().insert(header::WWW_AUTHENTICATE, hv);
        }
        resp
    }
}

/// The principal resolved from a validated token: who is calling and what they may do.
#[derive(Clone)]
pub(crate) struct OAuthPrincipal {
    pub actor: Actor,
    pub scopes: Vec<String>,
    /// The verified token's `iat`, carried through to [`McpCtx::token`](crate::McpCtx::token) —
    /// `None` when the verifier that authenticated this call didn't have one (see
    /// [`VerifiedToken::issued_at`](VerifiedToken)'s field doc).
    pub issued_at: Option<i64>,
    /// The verified token's `auth_time`, carried through to
    /// [`McpCtx::token`](crate::McpCtx::token) — `None` when the verifier didn't have one (see
    /// [`VerifiedToken::auth_time`](VerifiedToken)'s field doc).
    pub auth_time: Option<i64>,
}

/// Mount the protected-resource metadata route (`GET /.well-known/oauth-protected-resource`) at
/// the app origin. Registered with `onrush_web::routes` so introspection's `list_routes` sees it.
pub(crate) fn protected_resource_routes(oauth: Arc<OAuth>) -> Router<AppState> {
    onrush_web::routes::register(
        "GET",
        WELL_KNOWN,
        "mcp",
        "OAuth protected-resource metadata (RFC 9728)",
    );
    Router::new().route(
        WELL_KNOWN,
        get(move |State(state): State<AppState>| {
            let oauth = oauth.clone();
            async move { Json(oauth.protected_resource_metadata(&state)) }
        }),
    )
}

/// The Bearer token from an `Authorization` header, if present and non-empty.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?;
    let token = rest.trim();
    (!token.is_empty()).then_some(token)
}

/// Read a **first-party** token subject as an [`Actor`]: an integer subject, or a uuid in canonical
/// lowercase hyphenated form (exactly [`AnyId`]'s `FromStr`, the text the built-in AS writes with
/// its `Display`), is a user id; anything else, including the simple, braced, urn and uppercase uuid
/// spellings, is treated as anonymous (the trusted [`Actor::System`] is never produced from a token).
///
/// Only ever applied to a subject this app itself minted — see [`OAuth::actor_for`].
fn actor_from_subject(subject: &str) -> Actor {
    subject
        .parse::<AnyId>()
        .map(Actor::user)
        .unwrap_or(Actor::Anonymous)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_token_parsing() {
        let mut h = HeaderMap::new();
        assert_eq!(bearer_token(&h), None);
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc.def"),
        );
        assert_eq!(bearer_token(&h), Some("abc.def"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic xyz"));
        assert_eq!(bearer_token(&h), None);
    }

    #[test]
    fn subject_maps_to_actor() {
        assert_eq!(actor_from_subject("42"), Actor::user(42));
        // A canonical uuid names a uuid user; every other spelling names nobody.
        let u = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
        let id: onrush_core::uuid::Uuid = u.parse().unwrap();
        assert_eq!(actor_from_subject(u), Actor::user(id));
        for bad in [
            u.to_uppercase(),
            u.replace('-', ""),
            format!("{{{u}}}"),
            format!("urn:uuid:{u}"),
        ] {
            assert_eq!(actor_from_subject(&bad), Actor::Anonymous, "{bad}");
        }
        assert_eq!(actor_from_subject("alice"), Actor::Anonymous);
    }

    /// A verifier standing in for an external IdP: it mints no first-party subjects.
    struct ForeignVerifier;

    #[async_trait::async_trait]
    impl TokenVerifier for ForeignVerifier {
        async fn verify(
            &self,
            _token: &str,
            _ctx: &VerifyCtx<'_>,
        ) -> Result<VerifiedToken, AuthError> {
            Err(AuthError::invalid_token("unused"))
        }
    }

    #[test]
    fn a_first_party_subject_is_read_as_a_user_id() {
        assert_eq!(OAuth::builtin().actor_for("42"), Actor::user(42));
        assert_eq!(OAuth::builtin().actor_for("alice"), Actor::Anonymous);
    }

    #[test]
    fn a_foreign_subject_is_never_read_as_an_internal_user_id() {
        let oauth = OAuth::with_verifier(Arc::new(ForeignVerifier));
        // The IdP's numeric `sub` names *its* principal — not internal user 42.
        assert_eq!(oauth.actor_for("42"), Actor::Anonymous);
        assert_eq!(oauth.actor_for("auth0|alice"), Actor::Anonymous);
    }

    #[test]
    fn an_explicit_subject_map_links_a_foreign_subject_to_an_account() {
        let oauth = OAuth::with_verifier(Arc::new(ForeignVerifier)).map_subject(|sub| match sub {
            "auth0|alice" => Actor::user(7),
            _ => Actor::Anonymous,
        });
        assert_eq!(oauth.actor_for("auth0|alice"), Actor::user(7));
        // Unlinked subjects stay anonymous, numeric ones included.
        assert_eq!(oauth.actor_for("42"), Actor::Anonymous);
    }
}
