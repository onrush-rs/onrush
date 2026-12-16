//! The built-in OAuth 2.1 **Authorization Server**: `/authorize` + `/token` + RFC 8414 metadata.
//!
//! Enabled by [`OAuth::builtin`](super::OAuth::builtin). It runs the authorization-code flow
//! with **mandatory PKCE**, reusing the onrush session for login (the user must be signed in to
//! the app) and minting the same audience-bound [access tokens](super::token) the Resource
//! Server validates. Authorization codes are short-lived, single-use, and bind the client,
//! redirect URI, PKCE challenge, scope, and user.
//!
//! Supports the authorization-code + PKCE flow for registered clients ([`OAuth::client`]),
//! [Client ID Metadata Documents](OAuth::cimd_resolver) (CIMD, MCP's *preferred* mechanism for a
//! client with no prior relationship), the now-**deprecated**
//! [dynamic client registration](OAuth::allow_dynamic_registration) (RFC 7591, kept for
//! back-compat clients whose only fallback is a CIMD-less AS), and, opt-in, [refresh
//! tokens](OAuth::allow_refresh) (rotation + reuse detection). Statically enrolled clients
//! (trusted redirect URIs) auto-consent for the signed-in user; CIMD and dynamically-registered
//! clients go through an interactive, CSRF-protected consent screen, since their redirect URI is
//! self-asserted (not developer-vetted) and silent auto-consent would be a cross-site
//! code-injection vector.
//!
//! Every authorization response — success or error — carries `iss` (the issuer identifier,
//! [RFC 9207](https://www.rfc-editor.org/rfc/rfc9207)), and the AS metadata advertises
//! `authorization_response_iss_parameter_supported: true`. This is the authorization-server half
//! of the RFC 9207 mix-up mitigation; the client half (recording the expected issuer before the
//! redirect and rejecting a mismatched or missing `iss` before redeeming the code) is an MCP
//! **client** responsibility — onrush ships no MCP client, so that validation has no home in
//! this crate. An app building an MCP client on top of onrush's HTTP stack must implement it
//! itself; see the spec's [Authorization Response
//! Validation](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization#authorization-response-validation).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::{Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use onrush_web::error::ErrorLocale;
use onrush_web::middleware::session_from_state;
use onrush_web::{AppState, actor_from_session_checked};

use super::consent::{self, ConsentPage, html_escape};
use onrush_core::crypto::constant_time_eq;

use super::token::{self, mac, now_secs};
use super::{OAuth, OAuthClient, cimd};

/// Domain separation for the authorization code's MAC (distinct from the access token's).
const CODE_CONTEXT: &str = "onrush-mcp.code.v1:";
/// Domain separation for a dynamically-registered client's id MAC (RFC 7591) — an HMAC over a
/// fresh nonce, so a `client_id` can't be predicted or squatted.
const CLIENT_ID_CONTEXT: &str = "onrush-mcp.dcr-client.v1:";
/// Domain separation for a refresh token's MAC (distinct from the access token + code).
const REFRESH_CONTEXT: &str = "onrush-mcp.refresh.v1:";
/// Domain separation for the consent-form CSRF token's MAC. The token binds the signed-in user to
/// the exact authorization request, so a cross-site POST can't forge an approval.
const CONSENT_CONTEXT: &str = "onrush-mcp.consent.v1:";
/// Authorization codes are short-lived.
const CODE_TTL_SECS: i64 = 600;
/// Cap on node-local dynamically-registered clients, so open registration can't grow memory
/// without bound. (v1 keeps them in memory, lost on restart; a production deployment would
/// persist + rate-limit.)
const MAX_DYNAMIC_CLIENTS: usize = 1000;
/// Cap on redirect URIs per registered client (each is also length-bounded), so one registration
/// can't amplify memory use within the client cap.
const MAX_REDIRECT_URIS: usize = 10;
/// Backstop on the node-local spent-refresh-token set, so a client looping `refresh` can't grow
/// memory without bound. At this many live spent tokens the node sheds new rotations (fail-closed,
/// never forgetting a spent id) — a deployment that hits it should front a shared refresh store.
const MAX_SPENT_REFRESH: usize = 200_000;
/// Cap on cached CIMD-resolved clients, so an authorization server fielding many distinct
/// `client_id` URLs can't grow memory without bound (mirrors [`MAX_DYNAMIC_CLIENTS`]).
const MAX_CIMD_CACHE: usize = 1000;
/// Default TTL for a resolved CIMD document when the [`Fetched`](cimd::Fetched) the resolver
/// returned carries no `max_age` (a resolver with no HTTP-header visibility, e.g. a test double),
/// **and** the ceiling on a resolver-supplied `max_age` — the spec's "cache respecting HTTP cache
/// headers" is honoured (see `resolve_cimd`), but a compromised or misconfigured document host
/// shouldn't be able to pin a stale document in this AS's cache indefinitely by asserting a huge
/// `max-age`.
const CIMD_CACHE_TTL_SECS: i64 = 300;
/// TTL for a *failed* CIMD resolution (fetch error, oversized/malformed document, or metadata that
/// fails validation) — short, so a transient failure or a since-fixed document heals quickly, but
/// long enough that a `client_id` repeatedly presented by an unauthenticated caller is answered
/// from cache rather than triggering a fresh outbound fetch (and up to `HttpsResolver`'s own
/// timeout of handler stall) on every single `/authorize` request. Counted against the same
/// [`MAX_CIMD_CACHE`] bound as successful resolutions.
const CIMD_NEGATIVE_CACHE_TTL_SECS: i64 = 30;

/// The outcome of trying to spend a refresh token's id (single-use rotation).
enum Spend {
    /// First use — accepted and recorded.
    Fresh,
    /// Already spent — a reuse (triggers family revocation).
    Reused,
    /// The node-local spent-token set is full — shed this rotation rather than grow unbounded.
    AtCapacity,
}

const AS_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
const AUTHORIZE_PATH: &str = "/authorize";
const TOKEN_PATH: &str = "/token";
const REGISTER_PATH: &str = "/register";
const CONSENT_PATH: &str = "/authorize/consent";

/// Mount the AS endpoints at the app origin. Called by the builder when [`OAuth::builtin`] is
/// used. The routes are registered with `onrush_web::routes` so introspection can see them.
pub(crate) fn routes(oauth: Arc<OAuth>) -> Router<AppState> {
    onrush_web::routes::register(
        "GET",
        AS_METADATA_PATH,
        "mcp",
        "OAuth authorization-server metadata (RFC 8414)",
    );
    onrush_web::routes::register("GET", AUTHORIZE_PATH, "mcp", "OAuth authorization endpoint");
    onrush_web::routes::register("POST", TOKEN_PATH, "mcp", "OAuth token endpoint");

    let dcr = oauth.dynamic_registration;
    // The interactive consent screen is needed by *any* non-developer-vetted client — a
    // dynamically-registered one, or one resolved from a Client ID Metadata Document — so it's
    // mounted whenever either is enabled, not just DCR.
    let needs_consent = dcr || oauth.cimd_resolver.is_some();
    let (meta, authz, tok, reg, consent) = (
        oauth.clone(),
        oauth.clone(),
        oauth.clone(),
        oauth.clone(),
        oauth,
    );
    let mut router = Router::new()
        .route(
            AS_METADATA_PATH,
            get(move |State(state): State<AppState>| {
                let oauth = meta.clone();
                async move { Json(metadata(&oauth, &state)) }
            }),
        )
        .route(
            AUTHORIZE_PATH,
            get(
                move |State(state): State<AppState>,
                      headers: HeaderMap,
                      Query(params): Query<AuthorizeParams>,
                      RawQuery(raw): RawQuery| {
                    let oauth = authz.clone();
                    async move {
                        oauth
                            .handle_authorize(&state, &headers, params, raw.as_deref())
                            .await
                    }
                },
            ),
        )
        .route(
            TOKEN_PATH,
            post(
                move |State(state): State<AppState>, Form(params): Form<TokenParams>| {
                    let oauth = tok.clone();
                    async move { oauth.handle_token(&state, params).await }
                },
            ),
        );

    // Dynamic client registration (deprecated) is mounted only when explicitly enabled (it's
    // open/anonymous).
    if dcr {
        onrush_web::routes::register(
            "POST",
            REGISTER_PATH,
            "mcp",
            "OAuth dynamic client registration (RFC 7591, deprecated)",
        );
        let registration = Router::new()
            .route(
                REGISTER_PATH,
                post(
                    move |State(state): State<AppState>, Json(body): Json<Value>| {
                        let oauth = reg.clone();
                        async move { oauth.handle_register(&state, body).await }
                    },
                ),
            )
            .layer(axum::middleware::from_fn_with_state(
                onrush_web::ratelimit::RateLimit::new(10, std::time::Duration::from_secs(60)),
                onrush_web::ratelimit::rate_limit_layer,
            ));
        router = router.merge(registration);
    }
    // The interactive consent POST exists whenever a non-developer-vetted client type is on
    // (DCR and/or CIMD): only such clients are routed through consent; static clients auto-consent.
    if needs_consent {
        onrush_web::routes::register("POST", CONSENT_PATH, "mcp", "OAuth consent approval");
        router = router.route(
            CONSENT_PATH,
            post(
                move |State(state): State<AppState>,
                      headers: HeaderMap,
                      Form(params): Form<ConsentParams>| {
                    let oauth = consent.clone();
                    async move { oauth.handle_consent(&state, &headers, params).await }
                },
            ),
        );
    }
    router
}

/// The issuer identifier this AS asserts — the same string in the `issuer` field of its own
/// metadata document, the RFC 9207 `iss` on every authorization response, and what an MCP client
/// is expected to compare both against.
fn issuer(state: &AppState) -> String {
    state.host().trim_end_matches('/').to_string()
}

/// The RFC 8414 authorization-server metadata document.
pub(crate) fn metadata(oauth: &OAuth, state: &AppState) -> Value {
    let issuer = issuer(state);
    let grant_types: Value = if oauth.refresh_enabled {
        json!(["authorization_code", "refresh_token"])
    } else {
        json!(["authorization_code"])
    };
    let mut doc = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}{AUTHORIZE_PATH}"),
        "token_endpoint": format!("{issuer}{TOKEN_PATH}"),
        "response_types_supported": ["code"],
        "grant_types_supported": grant_types,
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": oauth.scopes_supported,
        // Every authorization response carries `iss` (RFC 9207) — see `issue_code_redirect` and
        // `redirect_error`. Advertising this is itself a MUST once a server emits `iss`
        // (RFC 9207 §2.3): a client that doesn't see it can't tell "this AS never sends iss" from
        // "iss was stripped in transit", which is exactly the ambiguity RFC 9207 exists to close.
        "authorization_response_iss_parameter_supported": true,
    });
    // Advertise the registration endpoint only when (deprecated) dynamic registration is enabled.
    if oauth.dynamic_registration {
        doc["registration_endpoint"] = json!(format!("{issuer}{REGISTER_PATH}"));
    }
    // Advertise CIMD support (draft-ietf-oauth-client-id-metadata-document-00) only when a
    // resolver is configured — otherwise a URL-formatted client_id is just an unknown client.
    if oauth.cimd_resolver.is_some() {
        doc["client_id_metadata_document_supported"] = json!(true);
    }
    doc
}

/// `GET /authorize` query parameters (all optional at the wire level so a missing one is an
/// OAuth error, not an extractor rejection).
#[derive(Debug, Deserialize)]
pub(crate) struct AuthorizeParams {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    scope: Option<String>,
    state: Option<String>,
}

/// `POST /token` form parameters.
#[derive(Debug, Deserialize)]
pub(crate) struct TokenParams {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
}

/// Why [`OAuth::find_client`] couldn't produce a client — distinguishes "no such client" from "a
/// Client ID Metadata Document was found and fetched, but specifically rejected", so `/authorize`
/// and `/authorize/consent` can report *why*, not fold every CIMD failure mode into the same
/// "unknown client_id" a client that was never even reached would also produce.
enum ClientLookupError {
    /// No static, dynamically-registered, or CIMD client matches this id — including a
    /// `client_id` that isn't an eligible CIMD URL at all, or CIMD isn't configured.
    Unknown,
    /// `id` *is* an eligible CIMD URL and a fetch was attempted, but resolution failed — see
    /// [`cimd::CimdError`].
    Cimd(cimd::CimdError),
}

impl ClientLookupError {
    /// The `error_description` to report — a specific reason for a rejected CIMD document,
    /// otherwise the generic "unknown client_id".
    fn description(&self) -> String {
        match self {
            ClientLookupError::Unknown => "unknown client_id".to_string(),
            ClientLookupError::Cimd(e) => e.description(),
        }
    }
}

/// `POST /authorize/consent` form parameters — the authorization request echoed from the consent
/// page, plus the user's `decision` and the session-bound `csrf` token that authenticates it.
#[derive(Debug, Deserialize)]
pub(crate) struct ConsentParams {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    scope: String,
    state: Option<String>,
    csrf: String,
    decision: Option<String>,
}

impl OAuth {
    fn supports_scope(&self, scope: &str) -> bool {
        scope
            .split_whitespace()
            .all(|scope| self.scopes_supported.iter().any(|s| s == scope))
    }

    /// Handle the authorization request: validate the client + PKCE, resolve the signed-in
    /// user, auto-consent, and redirect back with a single-use authorization code.
    pub(crate) async fn handle_authorize(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        p: AuthorizeParams,
        raw_query: Option<&str>,
    ) -> Response {
        if p.response_type.as_deref() != Some("code") {
            return error_page(
                StatusCode::BAD_REQUEST,
                "unsupported_response_type",
                "only response_type=code is supported",
            );
        }
        let (Some(client_id), Some(redirect_uri)) = (p.client_id, p.redirect_uri) else {
            return error_page(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "client_id and redirect_uri are required",
            );
        };

        let session = session_from_state(headers, state);
        if cimd::is_cimd_url(&client_id)
            && !self.clients.iter().any(|c| c.id == client_id)
            && actor_from_session_checked(&session, state)
                .await
                .user_any_id()
                .is_none()
        {
            return self.redirect_to_login(state, raw_query);
        }

        // Validate the client + redirect URI (static, CIMD-resolved, or dynamically-registered).
        // An invalid redirect must NOT be redirected to.
        let client = match self.find_client(&client_id).await {
            Ok(c) => c,
            Err(e) => {
                return error_page(StatusCode::BAD_REQUEST, "invalid_client", &e.description());
            }
        };
        if !client.redirect_uris.iter().any(|u| u == &redirect_uri) {
            return error_page(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "redirect_uri is not registered for this client",
            );
        }

        let issuer = issuer(state);

        // PKCE is mandatory.
        let Some(code_challenge) = p.code_challenge else {
            return redirect_error(
                &redirect_uri,
                &issuer,
                p.state.as_deref(),
                "invalid_request",
                "code_challenge (PKCE) is required",
            );
        };
        let method = p
            .code_challenge_method
            .unwrap_or_else(|| "S256".to_string());
        if method != "S256" {
            return redirect_error(
                &redirect_uri,
                &issuer,
                p.state.as_deref(),
                "invalid_request",
                "code_challenge_method must be S256",
            );
        }

        // The user must be signed in to the app; otherwise send them to log in and come back.
        // `_checked` also rejects a session an installed `SharedSessionAuthVerifier` reports
        // revoked (e.g. `onrush_auth`'s `auth_version`, bumped on a password change) — see
        // issue #187. With no verifier installed, this is exactly `actor_from_session_unchecked`.
        let session = session_from_state(headers, state);
        let Some(user_id) = actor_from_session_checked(&session, state)
            .await
            .user_any_id()
        else {
            return self.redirect_to_login(state, raw_query);
        };

        let scope = p
            .scope
            .clone()
            .unwrap_or_else(|| self.scopes_supported.join(" "));
        if !self.supports_scope(&scope) {
            return redirect_error(
                &redirect_uri,
                &issuer,
                p.state.as_deref(),
                "invalid_scope",
                "a requested scope is not supported",
            );
        }
        // One instant for both `exp` and `auth_time`: the moment this AS confirmed the signed-in
        // session for this request — see `CodeClaims::auth_time`'s docs for why that's the
        // honest anchor rather than the later code-exchange time.
        let now = now_secs();
        let claims = CodeClaims {
            client_id,
            redirect_uri,
            code_challenge,
            code_challenge_method: method,
            scope,
            sub: user_id.to_string(),
            exp: now + CODE_TTL_SECS,
            nonce: next_nonce(),
            auth_time: now,
            rev: onrush_web::authz::session_revocation_epoch(&session, state),
        };

        // A *static*, developer-enrolled client has a trusted redirect URI, so auto-consent is
        // safe: a CSRF-forged code lands at that trusted callback (unreadable to an attacker) and
        // is useless without the matching PKCE verifier. A CIMD-resolved or
        // dynamically-registered client's redirect URI is self-asserted, so silently
        // auto-consenting on a cross-site GET would hand the attacker a code for the victim's
        // account — instead require an explicit, CSRF-protected approval that a cross-site
        // request cannot forge.
        if self.is_static_client(&claims.client_id) {
            self.issue_code_redirect(state, &claims, p.state.as_deref())
        } else {
            self.consent_page(
                state,
                headers,
                raw_query,
                &claims,
                client.display_name.as_deref(),
                p.state.as_deref(),
            )
        }
    }

    /// Issue an authorization code and redirect it back to the client (echoing `state` and, per
    /// RFC 9207, this AS's `iss`).
    fn issue_code_redirect(
        &self,
        state: &AppState,
        claims: &CodeClaims,
        state_param: Option<&str>,
    ) -> Response {
        let grant_secret = mac(
            "onrush.oauth.grant-epoch",
            state.secret(),
            &self.grant_epoch,
        );
        let code = issue_code(&grant_secret, claims);
        let issuer = issuer(state);
        let mut params = vec![("code", code.as_str()), ("iss", issuer.as_str())];
        if let Some(s) = state_param {
            params.push(("state", s));
        }
        redirect_to(&claims.redirect_uri, &params)
    }

    /// Whether `id` is a statically enrolled client ([`OAuth::client`]) — as opposed to a
    /// dynamically-registered one, whose redirect URI is not developer-vetted.
    fn is_static_client(&self, id: &str) -> bool {
        self.clients.iter().any(|c| c.id == id)
    }

    /// Render the interactive consent page for a CIMD-resolved or dynamically-registered client:
    /// an HTML form whose approval POST carries a session-bound CSRF token, so only the
    /// signed-in user who was shown the page (not a cross-site forger) can complete the
    /// authorization. `client_name` (CIMD's own `client_name`, when known) is shown alongside the
    /// raw `client_id` where available.
    ///
    /// The document around that form is onrush's own styled, localized page, or the host's when it
    /// installed a [`consent_renderer`](OAuth::consent_renderer) — see [`consent`]'s module doc.
    /// The form itself is built here either way.
    fn consent_page(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        raw_query: Option<&str>,
        claims: &CodeClaims,
        client_name: Option<&str>,
        state_param: Option<&str>,
    ) -> Response {
        let csrf = consent_csrf(state.secret(), claims);
        let locale = consent::locale_for(state, headers, raw_query);
        let form = render_consent_form(claims, state_param, &csrf, &locale);
        let page = ConsentPage::new(
            client_name.unwrap_or(&claims.client_id),
            &claims.client_id,
            &claims.redirect_uri,
            &claims.scope,
            is_loopback_redirect_uri(&claims.redirect_uri),
            locale,
            form,
        );
        let html = page.finish(self.consent_renderer.as_ref());
        let mut resp = (StatusCode::OK, Html(html)).into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp
    }

    /// Handle the consent approval POST: re-derive the signed-in user, verify the CSRF token binds
    /// this exact request to them, then (on approval) issue the code. A cross-site request cannot
    /// produce a valid token, so it cannot mint a code for the victim.
    pub(crate) async fn handle_consent(
        &self,
        state: &AppState,
        headers: &HeaderMap,
        p: ConsentParams,
    ) -> Response {
        // The user must still be signed in; bind the decision to the *current* session's
        // identity. `_checked` catches a revocation that happened between rendering the
        // consent page and approving it, same as it does for the auto-consent path above.
        let session = session_from_state(headers, state);
        let Some(user_id) = actor_from_session_checked(&session, state)
            .await
            .user_any_id()
        else {
            return error_page(
                StatusCode::UNAUTHORIZED,
                "access_denied",
                "you must be signed in to authorize",
            );
        };
        if !self.supports_scope(&p.scope) {
            return error_page(
                StatusCode::BAD_REQUEST,
                "invalid_scope",
                "a requested scope is not supported",
            );
        }
        // Same anchor as the auto-consent path: the moment this AS re-confirms the signed-in
        // session at approval time (not the earlier `handle_authorize` call that rendered the
        // consent page, and not the later code-exchange time) — see `CodeClaims::auth_time`.
        let now = now_secs();
        let claims = CodeClaims {
            client_id: p.client_id,
            redirect_uri: p.redirect_uri,
            code_challenge: p.code_challenge,
            code_challenge_method: p.code_challenge_method,
            scope: p.scope,
            sub: user_id.to_string(),
            exp: now + CODE_TTL_SECS,
            nonce: next_nonce(),
            auth_time: now,
            rev: onrush_web::authz::session_revocation_epoch(&session, state),
        };
        if claims.code_challenge_method != "S256" {
            return error_page(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "code_challenge_method must be S256",
            );
        }
        // The CSRF token binds the signed-in user + client + redirect + PKCE (challenge + method) +
        // scope, and is only ever revealed in that user's own consent page — so a cross-site POST
        // can't forge it, and tampering with any bound field invalidates it.
        let expected = consent_csrf(state.secret(), &claims);
        if !constant_time_eq(expected.as_bytes(), p.csrf.as_bytes()) {
            return error_page(
                StatusCode::FORBIDDEN,
                "access_denied",
                "invalid or missing consent token",
            );
        }
        // The client + redirect must still validate (defence in depth; the token already binds them).
        let client = match self.find_client(&claims.client_id).await {
            Ok(c) => c,
            Err(e) => {
                return error_page(StatusCode::BAD_REQUEST, "invalid_client", &e.description());
            }
        };
        if !client
            .redirect_uris
            .iter()
            .any(|u| u == &claims.redirect_uri)
        {
            return error_page(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "redirect_uri is not registered for this client",
            );
        }
        let state_param = p.state.as_deref().filter(|s| !s.is_empty());
        if p.decision.as_deref() != Some("approve") {
            return redirect_error(
                &claims.redirect_uri,
                &issuer(state),
                state_param,
                "access_denied",
                "the user denied the request",
            );
        }
        self.issue_code_redirect(state, &claims, state_param)
    }

    /// Handle the token request, dispatching on `grant_type`: `authorization_code` (always) and
    /// `refresh_token` (when [`allow_refresh`](OAuth::allow_refresh) is set).
    pub(crate) async fn handle_token(&self, state: &AppState, p: TokenParams) -> Response {
        match p.grant_type.as_deref() {
            Some("authorization_code") => self.grant_authorization_code(state, p).await,
            Some("refresh_token") if self.refresh_enabled => self.grant_refresh(state, p).await,
            _ => token_error(
                "unsupported_grant_type",
                "this endpoint supports the authorization_code grant (and refresh_token when enabled)",
            ),
        }
    }

    /// The `authorization_code` grant: exchange a valid, PKCE-proven, single-use code for an
    /// audience-bound access token (plus a refresh token when enabled).
    async fn grant_authorization_code(&self, state: &AppState, p: TokenParams) -> Response {
        let (Some(code), Some(verifier)) = (p.code, p.code_verifier) else {
            return token_error(
                "invalid_request",
                "code and code_verifier (PKCE) are required",
            );
        };

        let grant_secret = mac(
            "onrush.oauth.grant-epoch",
            state.secret(),
            &self.grant_epoch,
        );
        let secrets = [&*grant_secret];
        let Some(claims) = verify_code(&secrets, &code) else {
            return token_error(
                "invalid_grant",
                "the authorization code is invalid or expired",
            );
        };

        if p.client_id.as_deref() != Some(claims.client_id.as_str()) {
            return token_error("invalid_grant", "client_id does not match the code");
        }
        if p.redirect_uri.as_deref() != Some(claims.redirect_uri.as_str()) {
            return token_error("invalid_grant", "redirect_uri does not match the code");
        }
        if !verify_pkce(
            &claims.code_challenge,
            &claims.code_challenge_method,
            &verifier,
        ) {
            return token_error("invalid_grant", "PKCE verification failed");
        }
        // The user's sessions may have been revoked since they authorized.
        if !revocation_current(state, &claims.sub, claims.rev).await {
            return token_error(
                "invalid_grant",
                "the authorization has been revoked; sign in and authorize again",
            );
        }
        // Single use: a code may be redeemed at most once.
        if !self.consume_code(&claims.nonce, claims.exp) {
            return token_error(
                "invalid_grant",
                "the authorization code has already been used",
            );
        }

        // A code grant starts a new refresh-token family, seeded with this grant's `auth_time`.
        self.token_response(
            state,
            &claims.sub,
            &claims.scope,
            &claims.client_id,
            None,
            GrantEpochs {
                auth_time: Some(claims.auth_time),
                rev: claims.rev,
            },
        )
    }

    /// The `refresh_token` grant: validate + rotate a refresh token, returning a fresh access (and
    /// refresh) token. Rotation is single-use; replaying a spent token revokes its whole family.
    async fn grant_refresh(&self, state: &AppState, p: TokenParams) -> Response {
        let Some(refresh) = p.refresh_token else {
            return token_error("invalid_request", "refresh_token is required");
        };
        let grant_secret = mac(
            "onrush.oauth.grant-epoch",
            state.secret(),
            &self.grant_epoch,
        );
        let secrets = [&*grant_secret];
        let Some(claims) = verify_refresh(&secrets, &refresh) else {
            return token_error("invalid_grant", "the refresh token is invalid or expired");
        };
        // Bind the token to this resource and the presenting client.
        if claims.aud != self.resource(state) {
            return token_error(
                "invalid_grant",
                "the refresh token was issued for another resource",
            );
        }
        if p.client_id.as_deref() != Some(claims.client_id.as_str()) {
            return token_error(
                "invalid_grant",
                "client_id does not match the refresh token",
            );
        }
        // `revoke_sessions` ends the family: checked before the token is spent, so a revoked
        // token neither mints nor burns anything.
        if !revocation_current(state, &claims.sub, claims.rev).await {
            return token_error(
                "invalid_grant",
                "the refresh token has been revoked; sign in and authorize again",
            );
        }
        // A family killed by an earlier reuse is dead — including the legitimate latest token.
        if self.family_revoked(&claims.family) {
            return token_error("invalid_grant", "the refresh token has been revoked");
        }
        // Single-use rotation: a spent token presented again is a reuse → revoke the whole family.
        match self.consume_refresh(&claims.jti, claims.exp) {
            Spend::Fresh => {}
            Spend::Reused => {
                // Revoke for the *family's* worst-case remaining life, not the spent token's
                // expiry: rotation resets expiry, so a later-issued (possibly stolen) token in the
                // family outlives this one — pinning the revocation to `claims.exp` would let the
                // lineage resurrect once the spent token expires.
                self.revoke_family(&claims.family, now_secs() + self.refresh_ttl);
                return token_error("invalid_grant", "the refresh token has already been used");
            }
            Spend::AtCapacity => {
                return token_error(
                    "temporarily_unavailable",
                    "the server's refresh-token capacity is reached; re-authorize",
                );
            }
        }
        // Rotate within the same family, carrying `auth_time` forward from the presented refresh
        // token *unchanged* — never recomputed as `now_secs()` here. This is the whole fix: an
        // access token minted from a rotation keeps the original grant's authentication time, so
        // `TokenInfo::authorized_at()` still reflects when the user actually authenticated, not
        // when this particular rotation happened.
        self.token_response(
            state,
            &claims.sub,
            &claims.scope,
            &claims.client_id,
            Some(claims.family),
            GrantEpochs {
                auth_time: claims.auth_time,
                rev: claims.rev,
            },
        )
    }

    /// Build the `/token` success response: a fresh access token, plus (when refresh is enabled) a
    /// rotated refresh token — a new `family` for a code grant, the same `family` for a rotation.
    ///
    /// `auth_time` is stamped onto *both* tokens exactly as the caller passes it — this function
    /// never derives it from `now`. That is what makes it survive rotation: `grant_refresh` passes
    /// through the presented refresh token's own `auth_time`, so the value a leaked refresh token
    /// carries at the start of its family is the value every access token minted from it — no
    /// matter how many rotations later — still carries.
    fn token_response(
        &self,
        state: &AppState,
        sub: &str,
        scope: &str,
        client_id: &str,
        family: Option<String>,
        epochs: GrantEpochs,
    ) -> Response {
        let GrantEpochs { auth_time, rev } = epochs;
        let now = now_secs();
        let resource = self.resource(state);
        let access = token::issue(
            state.secret(),
            &token::TokenClaims {
                sub: sub.to_string(),
                scope: scope.to_string(),
                aud: resource.clone(),
                exp: now + self.access_ttl,
                iat: now,
                auth_time,
                client_id: Some(client_id.to_string()),
                rev,
            },
        );
        let mut body = json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": self.access_ttl,
            "scope": scope,
        });
        if self.refresh_enabled {
            let grant_secret = mac(
                "onrush.oauth.grant-epoch",
                state.secret(),
                &self.grant_epoch,
            );
            let refresh = issue_refresh(
                &grant_secret,
                &RefreshClaims {
                    sub: sub.to_string(),
                    scope: scope.to_string(),
                    aud: resource,
                    client_id: client_id.to_string(),
                    family: family.unwrap_or_else(next_nonce),
                    jti: next_nonce(),
                    exp: now + self.refresh_ttl,
                    auth_time,
                    rev,
                },
            );
            body["refresh_token"] = json!(refresh);
        }
        let mut resp = (StatusCode::OK, Json(body)).into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp
    }

    /// Redirect an un-authenticated user to the app's login page, with a `return_to` back to
    /// this authorization request so the flow resumes after sign-in.
    fn redirect_to_login(&self, state: &AppState, raw_query: Option<&str>) -> Response {
        let issuer = state.host().trim_end_matches('/');
        let return_to = match raw_query {
            Some(q) => format!("{issuer}{AUTHORIZE_PATH}?{q}"),
            None => format!("{issuer}{AUTHORIZE_PATH}"),
        };
        redirect_to(&self.login_path, &[("return_to", return_to.as_str())])
    }

    /// Record an authorization code as redeemed (single use), pruning expired entries. Returns
    /// `false` if it was already redeemed (a replay).
    fn consume_code(&self, nonce: &str, exp: i64) -> bool {
        let mut guard = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_secs();
        guard.retain(|_, e| *e > now);
        if guard.contains_key(nonce) {
            false
        } else {
            guard.insert(nonce.to_string(), exp);
            true
        }
    }

    /// Record a refresh-token id as spent (single-use rotation), pruning expired entries first.
    /// Distinguishes a fresh token, a reuse (already spent), and the node-local capacity backstop.
    fn consume_refresh(&self, jti: &str, exp: i64) -> Spend {
        let mut guard = self.used_refresh.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_secs();
        guard.retain(|_, e| *e > now);
        if guard.contains_key(jti) {
            Spend::Reused
        } else if guard.len() >= MAX_SPENT_REFRESH {
            // Fail *closed* (never forget a spent jti) rather than grow without bound; a deployment
            // this busy needs a shared refresh store (see `OAuth::allow_refresh`).
            Spend::AtCapacity
        } else {
            guard.insert(jti.to_string(), exp);
            Spend::Fresh
        }
    }

    /// Whether a refresh-token family has been revoked (by an earlier reuse), pruning expired
    /// entries.
    fn family_revoked(&self, family: &str) -> bool {
        let mut guard = self
            .revoked_families
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = now_secs();
        guard.retain(|_, e| *e > now);
        guard.contains_key(family)
    }

    /// Revoke a refresh-token family (reuse detected) until `exp`, so every token in it — including
    /// the legitimate latest one — stops working.
    fn revoke_family(&self, family: &str, exp: i64) {
        self.revoked_families
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(family.to_string(), exp);
    }

    /// Find a client by id — a static [`client`](OAuth::client) first, then a
    /// dynamically-registered one (RFC 7591), then (only if it takes a network fetch) a Client ID
    /// Metadata Document. Static and dynamic lookups are synchronous and checked first so a
    /// well-behaved client never pays a network round trip for them.
    async fn find_client(&self, id: &str) -> Result<OAuthClient, ClientLookupError> {
        if let Some(c) = self.clients.iter().find(|c| c.id == id) {
            return Ok(c.clone());
        }
        if let Some(c) = self
            .registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .filter(|(_, exp)| *exp > now_secs())
            .map(|(client, _)| client.clone())
        {
            return Ok(c);
        }
        match self.resolve_cimd(id).await {
            Ok(Some(c)) => Ok(c),
            Ok(None) => Err(ClientLookupError::Unknown),
            Err(e) => Err(ClientLookupError::Cimd(e)),
        }
    }

    /// Resolve `id` as a Client ID Metadata Document, if a [`CimdResolver`](super::CimdResolver)
    /// is configured and `id` is an eligible `https://…` URL — cache hit first, otherwise fetch +
    /// validate the document and cache the outcome (success *or* failure — see
    /// [`CIMD_NEGATIVE_CACHE_TTL_SECS`]). `Ok(None)` means `id` was never even attempted as a CIMD
    /// client (no resolver configured, or `id` isn't an eligible CIMD URL) — the caller reports
    /// plain "unknown client_id". `Err` means `id` *was* fetched (or a fetch was attempted) and
    /// specifically rejected — the caller reports why, via [`CimdError::description`].
    async fn resolve_cimd(&self, id: &str) -> Result<Option<OAuthClient>, cimd::CimdError> {
        let Some(resolver) = self.cimd_resolver.as_ref() else {
            return Ok(None);
        };
        if !cimd::is_cimd_url(id) {
            return Ok(None);
        }
        {
            let mut cache = self.cimd_cache.lock().unwrap_or_else(|e| e.into_inner());
            let now = now_secs();
            cache.retain(|_, (_, exp)| *exp > now);
            if let Some((outcome, _)) = cache.get(id) {
                return outcome.clone().map(Some);
            }
        }
        // A URL-space cache is not admission control. Bound all cache misses,
        // including unique URLs and slow custom resolvers, before starting IO.
        if self.cimd_budget.check("resolution").is_some() {
            return Err(cimd::CimdError::FetchFailed(
                "resolution budget exhausted".into(),
            ));
        }
        let _permit = self
            .cimd_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| cimd::CimdError::FetchFailed("resolution busy".into()))?;
        let fetched = tokio::time::timeout(std::time::Duration::from_secs(10), resolver.fetch(id))
            .await
            .map_err(|_| cimd::CimdError::FetchFailed("resolution timed out".into()))?;
        let (outcome, ttl) = match fetched {
            Ok(fetched) => match cimd::validate_document(id, &fetched.body) {
                Ok(client) => {
                    // Respect a resolver-supplied `Cache-Control: max-age`, clamped to
                    // `CIMD_CACHE_TTL_SECS` (never negative, never longer than our own default) —
                    // see the const's doc for why a resolver-asserted value doesn't pass straight
                    // through.
                    let ttl = fetched
                        .max_age
                        .map(|max_age| max_age.clamp(0, CIMD_CACHE_TTL_SECS))
                        .unwrap_or(CIMD_CACHE_TTL_SECS);
                    (Ok(client), ttl)
                }
                Err(e) => (Err(e), CIMD_NEGATIVE_CACHE_TTL_SECS),
            },
            Err(e) => (Err(e), CIMD_NEGATIVE_CACHE_TTL_SECS),
        };
        if let Err(ref e) = outcome {
            // The operator's only visibility into a rejected CIMD document: the party who
            // controls the document already sees everything this reveals (it's their own host and
            // their own response), so there's no channel-suppression reason to stay silent.
            tracing::warn!(
                client_id = %id,
                reason = %e.description(),
                "CIMD client_id metadata document resolution failed"
            );
        }
        let mut cache = self.cimd_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_CIMD_CACHE
            && let Some(key) = cache
                .iter()
                .min_by_key(|(_, (_, exp))| *exp)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&key);
        }
        cache.insert(id.to_string(), (outcome.clone(), now_secs() + ttl));
        outcome.map(Some)
    }

    /// Handle RFC 7591 dynamic client registration — **deprecated** as of MCP 2026-07-28 in favor
    /// of [Client ID Metadata Documents](OAuth::cimd_resolver); kept for clients whose only
    /// fallback is an AS with no CIMD support. Validates the requested metadata, mints a
    /// **public** (PKCE, no-secret) client bound to its redirect URIs, and returns its
    /// `client_id`. Only mounted when [`allow_dynamic_registration`](OAuth::allow_dynamic_registration)
    /// is set.
    pub(crate) async fn handle_register(&self, state: &AppState, body: Value) -> Response {
        // `redirect_uris` is required and non-empty; each must be an acceptable redirect target.
        let Some(arr) = body.get("redirect_uris").and_then(Value::as_array) else {
            return register_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uris is required",
            );
        };
        if arr.is_empty() {
            return register_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uris must not be empty",
            );
        }
        if arr.len() > MAX_REDIRECT_URIS {
            return register_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "too many redirect_uris",
            );
        }
        let mut redirect_uris = Vec::with_capacity(arr.len());
        for v in arr {
            let Some(uri) = v.as_str() else {
                return register_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_redirect_uri",
                    "each redirect_uri must be a string",
                );
            };
            if !is_valid_redirect_uri(uri) {
                return register_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_redirect_uri",
                    "each redirect_uri must be an absolute https, loopback-http, or private-use-scheme URI",
                );
            }
            redirect_uris.push(uri.to_string());
        }
        // Only public clients (PKCE, no secret) are supported.
        if let Some(method) = body
            .get("token_endpoint_auth_method")
            .and_then(Value::as_str)
            && method != "none"
        {
            return register_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "only token_endpoint_auth_method=none (a public client using PKCE) is supported",
            );
        }
        // Only the authorization_code grant (and refresh_token, when enabled) is supported.
        if let Some(grants) = body.get("grant_types").and_then(Value::as_array)
            && grants.iter().any(|g| {
                !matches!(
                    g.as_str(),
                    Some("authorization_code") | Some("refresh_token")
                )
            })
        {
            return register_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "only the authorization_code and refresh_token grant_types are supported",
            );
        }
        // `application_type` (OpenID Connect Dynamic Client Registration 1.0) tells an
        // OIDC-capable AS whether to expect native-app-style redirect URIs ("native": loopback
        // http, private-use schemes) or browser-hosted ones ("web": https only). The MCP spec
        // is explicit that clients MUST send an appropriate value (omitting it defaults to "web"
        // under OIDC and can silently conflict with a native app's redirect URIs) *and* that
        // "non-OIDC servers safely ignore the parameter". onrush's built-in AS does **not**
        // implement OpenID Connect (its redirect-URI rules above are the same for every client
        // regardless of this field), so it takes the spec at its word: any string value is
        // accepted and echoed back unexamined, rather than hard-failing a client that sent a
        // value this AS was never going to act on. Only a non-string value is rejected, since
        // that's a malformed request rather than an application type this AS doesn't recognize.
        let application_type = match body.get("application_type") {
            None => None,
            Some(v) => match v.as_str() {
                Some(t) => Some(t.to_string()),
                None => {
                    return register_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_client_metadata",
                        "application_type must be a string",
                    );
                }
            },
        };

        let Some(client) = self.register_client(state.secret(), redirect_uris) else {
            return register_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "the dynamic client registration limit has been reached",
            );
        };

        // RFC 7591 §3.2.1 client information response (echo the granted metadata).
        let grant_types: Value = if self.refresh_enabled {
            json!(["authorization_code", "refresh_token"])
        } else {
            json!(["authorization_code"])
        };
        let mut body = json!({
            "client_id": client.id,
            "redirect_uris": client.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": grant_types,
            "response_types": ["code"],
        });
        if let Some(t) = application_type {
            body["application_type"] = json!(t);
        }
        let mut resp = (StatusCode::CREATED, Json(body)).into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp
    }

    /// Register a new public client (bounded; `None` when the cap is reached). The `client_id` is
    /// an HMAC over a fresh nonce, so it is unique and unguessable (it can't be predicted or
    /// squatted).
    fn register_client(&self, secret: &str, redirect_uris: Vec<String>) -> Option<OAuthClient> {
        let mut reg = self.registered.lock().unwrap_or_else(|e| e.into_inner());
        reg.retain(|_, (_, exp)| *exp > now_secs());
        if reg.len() >= MAX_DYNAMIC_CLIENTS {
            return None;
        }
        let id = format!("dcr_{}", mac(CLIENT_ID_CONTEXT, secret, &next_nonce()));
        let client = OAuthClient {
            id: id.clone(),
            redirect_uris,
            display_name: None,
        };
        reg.insert(id, (client.clone(), now_secs() + 24 * 3600));
        Some(client)
    }
}

/// The two epochs a grant carries unchanged through every token minted from it.
struct GrantEpochs {
    /// The OIDC `auth_time` (see [`RefreshClaims::auth_time`]).
    auth_time: Option<i64>,
    /// The session-revocation epoch (see [`RefreshClaims::rev`]).
    rev: Option<i64>,
}

/// The claims an authorization code carries (signed; never stored server-side).
#[derive(Serialize, Deserialize)]
struct CodeClaims {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    scope: String,
    sub: String,
    exp: i64,
    nonce: String,
    /// The OIDC `auth_time` this grant will carry into its access token (and, when refresh is
    /// enabled, every token rotated from it) — see `token_response`'s docs for exactly how.
    ///
    /// Stamped at code issuance (in `handle_authorize` for an auto-consented static client, in
    /// `handle_consent` for the interactive approval a CIMD/dynamic client goes through), **not**
    /// at code exchange: onrush's `Session` carries no record of when the user actually logged
    /// in (it's a generic signed k/v store — see `onrush_web::session`), so the true OIDC
    /// "time when the end-user authentication occurred" isn't recoverable here. The moment this
    /// AS confirms an authenticated session for *this* authorization request is the closest
    /// recoverable value, and it is fixed once per grant rather than re-derived every time a
    /// token is minted from it.
    ///
    /// **This does not "never overstate freshness" on its own.** Measured against the
    /// code-exchange time, this value is always ≤ it (by up to `CODE_TTL_SECS`, usually far
    /// less) — but that is the wrong baseline. Measured against the OIDC definition this claim
    /// is supposed to carry — the *real* moment the end user authenticated — this value could,
    /// before issue #187, be arbitrarily ≥ it: `actor_from_session_unchecked` (called by both
    /// `handle_authorize` and `handle_consent`, above) reads the signed session cookie and does
    /// **not** re-verify that the login it names is still current, so a stolen, pre-
    /// password-change session cookie could stamp a fresh `auth_time` here indefinitely.
    ///
    /// Both call sites now resolve through `actor_from_session_checked` instead, which — when
    /// the app has installed a `SharedSessionAuthVerifier` (`onrush_auth::SessionRevocationVerifier`
    /// checks `onrush_auth`'s `auth_version`, bumped by `revoke_sessions` on a password change) —
    /// rejects the session outright before either function ever reaches the code where this
    /// struct is built, so a revoked session mints **no** `CodeClaims` at all, falsely-fresh
    /// `auth_time` or otherwise. That installation is opt-in: with none installed,
    /// `actor_from_session_checked` is `actor_from_session_unchecked`, and the overstatement above is
    /// exactly as possible as it always was. This is the reason the guarantee is scoped, not
    /// just described, at `TokenInfo::authorized_at`'s rustdoc and in `docs/src/mcp.md`'s
    /// `auth_time` section — read those for what a caller can actually rely on; this comment is
    /// implementation detail that never renders for one.
    auth_time: i64,
    /// The user's session-revocation epoch when they authorized (see
    /// [`TokenClaims::rev`](super::token::TokenClaims::rev)); `None` with no verifier installed.
    /// `#[serde(default)]` so a code minted before this field existed still parses (it then
    /// yields tokens without an epoch, which a verifier-equipped app rejects).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rev: Option<i64>,
}

/// Issue a signed authorization code.
fn issue_code(secret: &str, claims: &CodeClaims) -> String {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap_or_default());
    let sig = mac(CODE_CONTEXT, secret, &payload);
    format!("{payload}.{sig}")
}

/// Verify an authorization code's signature (constant-time, rotation-aware) and expiry.
fn verify_code(secrets: &[&str], code: &str) -> Option<CodeClaims> {
    let (payload, sig) = code.split_once('.')?;
    let signed = secrets
        .iter()
        .any(|s| constant_time_eq(mac(CODE_CONTEXT, s, payload).as_bytes(), sig.as_bytes()));
    if !signed {
        return None;
    }
    let json = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: CodeClaims = serde_json::from_slice(&json).ok()?;
    (now_secs() < claims.exp).then_some(claims)
}

/// The claims a refresh token carries (signed; never stored server-side). `family` is stable
/// across rotations (so reuse detection can revoke the lineage); `jti` is unique per token (so
/// single-use rotation can mark it spent). Audience-bound like the access token.
#[derive(Serialize, Deserialize)]
struct RefreshClaims {
    sub: String,
    scope: String,
    aud: String,
    client_id: String,
    family: String,
    jti: String,
    exp: i64,
    /// The original grant's OIDC `auth_time`, copied here from the `CodeClaims` that started
    /// this family (or, on rotation, from the *presented* refresh token's own `auth_time` —
    /// `grant_refresh` never recomputes this). This is the field issue #182 exists for: without
    /// it, `token_response` had nothing but "now" to stamp on a rotated access token's `iat`, so
    /// a leaked refresh token could mint a fresh-looking access token indefinitely.
    ///
    /// `#[serde(default)]` so a refresh token issued *before* this field existed deserializes as
    /// `None` rather than failing to parse — deliberately: `None` reads as "stale" to the
    /// fail-closed epoch check `TokenInfo::authorized_at()`'s docs show, which is the safe
    /// direction. The alternative — treating a legacy token's rotation time as its `auth_time` —
    /// is exactly the bypass this issue closes, just moved one step later. Rotation does **not**
    /// heal this: this field is copied verbatim (see above), so a family that starts `None` stays
    /// `None` through every rotation — only a fresh authorization-code grant (a new family) gets a
    /// real value. See the CHANGELOG entry for the full migration consequence.
    #[serde(default)]
    auth_time: Option<i64>,
    /// The session-revocation epoch of the grant that started this family, copied verbatim on
    /// every rotation (never re-read from anything the refresher controls). Checked at refresh
    /// time, so `revoke_sessions` ends the family. `#[serde(default)]`: a refresh token issued
    /// before this field existed parses with `None` and is refused by an app that has a
    /// revocation verifier installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rev: Option<i64>,
}

/// Is a grant minted for `sub` at revocation epoch `rev` still current? `true` when the app
/// installed no session-revocation verifier; otherwise delegates (fail closed: a missing epoch
/// or an unparseable subject is refused).
async fn revocation_current(state: &AppState, sub: &str, rev: Option<i64>) -> bool {
    match sub.parse::<onrush_core::AnyId>() {
        Ok(id) => onrush_web::authz::token_epoch_is_current(state, id, rev).await,
        Err(_) => state
            .get::<onrush_web::SharedSessionAuthVerifier>()
            .is_none(),
    }
}

/// Issue a signed refresh token.
fn issue_refresh(secret: &str, claims: &RefreshClaims) -> String {
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap_or_default());
    let sig = mac(REFRESH_CONTEXT, secret, &payload);
    format!("{payload}.{sig}")
}

/// Verify a refresh token's signature (constant-time, rotation-aware) and expiry.
fn verify_refresh(secrets: &[&str], token: &str) -> Option<RefreshClaims> {
    let (payload, sig) = token.split_once('.')?;
    let signed = secrets
        .iter()
        .any(|s| constant_time_eq(mac(REFRESH_CONTEXT, s, payload).as_bytes(), sig.as_bytes()));
    if !signed {
        return None;
    }
    let json = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: RefreshClaims = serde_json::from_slice(&json).ok()?;
    (now_secs() < claims.exp).then_some(claims)
}

/// Verify a PKCE `code_verifier` against the stored `code_challenge`.
///
/// Only `S256` is accepted. The `plain` method is the identity transform, so the challenge in the
/// authorization request *is* the verifier — anyone who observes that request (logs, browser
/// history, `Referer`, proxies) can redeem an intercepted code. OAuth 2.1 requires `S256`.
fn verify_pkce(challenge: &str, method: &str, verifier: &str) -> bool {
    match method {
        "S256" => URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == challenge,
        _ => false,
    }
}

/// A monotonically-increasing nonce for code single-use tracking (uniqueness, not secrecy — the
/// code's unforgeability comes from its HMAC).
pub(super) fn next_nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", now_secs(), COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// A `302` redirect to `base` with `params` appended as a query string (correctly encoded).
fn redirect_to(base: &str, params: &[(&str, &str)]) -> Response {
    let query = serde_urlencoded::to_string(params).unwrap_or_default();
    let sep = if base.contains('?') { '&' } else { '?' };
    let location = format!("{base}{sep}{query}");
    let mut resp = StatusCode::FOUND.into_response();
    if let Ok(hv) = HeaderValue::from_str(&location) {
        resp.headers_mut().insert(header::LOCATION, hv);
    }
    resp
}

/// A redirect carrying an OAuth error back to the client (used when the redirect URI is valid).
/// Carries `iss` (RFC 9207) like every other authorization response — the spec's client-side
/// mitigation depends on `iss` being present on *error* responses too, not just successful ones.
fn redirect_error(
    redirect_uri: &str,
    issuer: &str,
    state: Option<&str>,
    error: &str,
    description: &str,
) -> Response {
    let mut params = vec![
        ("error", error),
        ("error_description", description),
        ("iss", issuer),
    ];
    if let Some(s) = state {
        params.push(("state", s));
    }
    redirect_to(redirect_uri, &params)
}

/// An error page shown directly (used when the client/redirect URI itself is invalid, so a
/// redirect can't be trusted).
fn error_page(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response()
}

/// A CSRF token binding the signed-in user to the *exact* authorization request being consented
/// to. It is an HMAC over every request field (so tampering with any of them invalidates it) and
/// is only ever revealed in that user's own consent page, so a cross-site request cannot reproduce
/// it. Fields are length-prefixed so no two distinct requests can share a canonical encoding (a
/// raw join could collide once attacker-controlled fields can contain the separator).
fn consent_csrf(secret: &str, claims: &CodeClaims) -> String {
    let mut canonical = String::new();
    for field in [
        claims.sub.as_str(),
        claims.client_id.as_str(),
        claims.redirect_uri.as_str(),
        claims.code_challenge.as_str(),
        claims.code_challenge_method.as_str(),
        claims.scope.as_str(),
    ] {
        canonical.push_str(&field.len().to_string());
        canonical.push(':');
        canonical.push_str(field);
    }
    mac(CONSENT_CONTEXT, secret, &canonical)
}

/// Render the consent form — the part of the page the AS owns outright, whatever renders around
/// it (see [`consent`]'s module doc): the POST target, every hidden field echoing the
/// authorization request, the session-bound CSRF token that makes an approval unforgeable, and the
/// approve/deny buttons. Every reflected value is HTML-escaped: a CIMD or dynamically-registered
/// client controls its own `client_id`/`redirect_uri`/`scope`, so none of them is trusted as HTML.
///
/// The buttons' labels are localized through the same [`ErrorLocale`] the surrounding page uses,
/// so a host that supplies only chrome still gets translated actions.
fn render_consent_form(
    claims: &CodeClaims,
    state_param: Option<&str>,
    csrf: &str,
    locale: &ErrorLocale,
) -> String {
    let client_id = html_escape(&claims.client_id);
    let redirect = html_escape(&claims.redirect_uri);
    let challenge = html_escape(&claims.code_challenge);
    let method = html_escape(&claims.code_challenge_method);
    let scope = html_escape(&claims.scope);
    let state = html_escape(state_param.unwrap_or(""));
    let csrf = html_escape(csrf);
    let approve = html_escape(&locale.t("oauth_consent_approve", "Approve"));
    let deny = html_escape(&locale.t("oauth_consent_deny", "Deny"));
    format!(
        "<form class=\"onrush-consent-form\" method=\"post\" action=\"{CONSENT_PATH}\">\
<input type=\"hidden\" name=\"client_id\" value=\"{client_id}\">\
<input type=\"hidden\" name=\"redirect_uri\" value=\"{redirect}\">\
<input type=\"hidden\" name=\"code_challenge\" value=\"{challenge}\">\
<input type=\"hidden\" name=\"code_challenge_method\" value=\"{method}\">\
<input type=\"hidden\" name=\"scope\" value=\"{scope}\">\
<input type=\"hidden\" name=\"state\" value=\"{state}\">\
<input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
<button class=\"onrush-consent-approve\" type=\"submit\" name=\"decision\" value=\"approve\">\
{approve}</button>\
<button class=\"onrush-consent-deny\" type=\"submit\" name=\"decision\" value=\"deny\">\
{deny}</button>\
</form>"
    )
}

/// Whether `uri` is an acceptable registered redirect URI: an absolute `https` URI, a loopback
/// `http` URI (a native app on localhost), or a private-use (reverse-DNS) scheme such as
/// `com.example.app:/cb`. Rejects schemeless URIs, `http` to a non-loopback host, and dangerous
/// schemes like `javascript:` / `data:` (no dot, not http/https).
///
/// The single source of truth for the spec's Communication Security **MUST** ("all redirect URIs
/// MUST be either `localhost` or use HTTPS") — every path that accepts a client-declared
/// `redirect_uris` list calls this, not just [`handle_register`](OAuth::handle_register)'s: DCR
/// registration here, and [`cimd::validate_document`](super::cimd::validate_document) for a
/// Client ID Metadata Document's `redirect_uris`. A self-hosted CIMD document is exactly as
/// untrusted as a DCR registration body — both are asserted by the client, not vetted by the
/// deployer — so both must clear the same bar.
pub(crate) fn is_valid_redirect_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > 2048 {
        return false;
    }
    if uri.chars().any(|c| c.is_whitespace() || c == '#') {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    match scheme {
        // Any https origin (the client asserts its own; PKCE + exact-match bind the code to it).
        "https" => rest.starts_with("//") && rest.len() > 2,
        // Plain http only to a loopback host (RFC 8252 native-app redirect). The host must match
        // *exactly* — a prefix test would accept `localhost.evil.com` or `127.0.0.1@evil.com` and
        // hand the code to a remote host in cleartext.
        "http" => is_loopback_authority(rest),
        // A private-use (reverse-DNS) scheme for native apps, e.g. `com.example.app:/redirect`.
        other => other.contains('.') && !other.contains('/'),
    }
}

/// Whether `rest` (everything after `http:`) addresses a loopback host *exactly*. Parses the
/// authority out of `//host[:port]/path…`, rejects embedded userinfo (`user@host`), strips the
/// port, and requires an exact match — so look-alikes (`localhost.evil.com`) and userinfo tricks
/// (`127.0.0.1@evil.com`) are refused rather than treated as loopback.
fn is_loopback_authority(rest: &str) -> bool {
    let Some(after) = rest.strip_prefix("//") else {
        return false;
    };
    // The authority ends at the first `/` or `?` (a `#` was already rejected by the caller).
    let authority = after.split(['/', '?']).next().unwrap_or("");
    if authority.contains('@') {
        return false; // userinfo could disguise the real host
    }
    // Strip an optional `:port`. A bracketed IPv6 literal keeps its inner colons, so only treat a
    // colon *after* the closing bracket as the port separator.
    let host = if authority.ends_with(']') {
        authority
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// Whether `uri` is a loopback `http` redirect URI — used only to decide whether
/// [`render_consent`] shows the extra `localhost` warning, never for redirect-URI acceptance
/// (that's [`is_valid_redirect_uri`], which this delegates the actual host check to via
/// [`is_loopback_authority`]).
fn is_loopback_redirect_uri(uri: &str) -> bool {
    uri.strip_prefix("http:").is_some_and(is_loopback_authority)
}

/// An RFC 7591 registration error (`no-store`).
fn register_error(status: StatusCode, error: &str, description: &str) -> Response {
    let mut resp = (
        status,
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// A `400` token-endpoint error (`no-store`, per OAuth).
fn token_error(error: &str, description: &str) -> Response {
    let mut resp = (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_grants_cannot_survive_instance_restart() {
        let first = OAuth::builtin();
        let restarted = OAuth::builtin();
        let clone = first.clone();
        assert_ne!(first.grant_epoch, restarted.grant_epoch);
        assert_eq!(first.grant_epoch, clone.grant_epoch);
        let old_key = mac(
            "onrush.oauth.grant-epoch",
            "test-secret",
            &first.grant_epoch,
        );
        let new_key = mac(
            "onrush.oauth.grant-epoch",
            "test-secret",
            &restarted.grant_epoch,
        );
        let claims = RefreshClaims {
            sub: "1".into(),
            scope: "read".into(),
            aud: "test".into(),
            client_id: "client".into(),
            family: "family".into(),
            jti: "token".into(),
            exp: now_secs() + 60,
            auth_time: Some(now_secs()),
            rev: None,
        };
        let token = issue_refresh(&old_key, &claims);
        assert!(verify_refresh(&[&old_key], &token).is_some());
        assert!(verify_refresh(&[&new_key], &token).is_none());
    }

    #[test]
    fn expired_dynamic_registrations_release_capacity() {
        let oauth = OAuth::builtin();
        {
            let mut clients = oauth.registered.lock().unwrap();
            for n in 0..MAX_DYNAMIC_CLIENTS {
                let id = n.to_string();
                clients.insert(
                    id.clone(),
                    (
                        OAuthClient {
                            id,
                            redirect_uris: vec![],
                            display_name: None,
                        },
                        now_secs() - 1,
                    ),
                );
            }
        }
        assert!(
            oauth
                .register_client("test", vec!["https://example.test/cb".into()])
                .is_some()
        );
        assert_eq!(oauth.registered.lock().unwrap().len(), 1);
    }

    #[test]
    fn declared_scopes_are_an_enforced_ceiling() {
        let oauth = OAuth::builtin().require_scope("read");
        assert!(oauth.supports_scope("read"));
        assert!(oauth.supports_scope(""));
        assert!(!oauth.supports_scope("read admin"));
        assert!(!oauth.supports_scope("read_admin"));
    }

    #[test]
    fn pkce_s256_round_trip() {
        // A known PKCE pair (RFC 7636 appendix B).
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(verify_pkce(challenge, "S256", verifier));
        assert!(!verify_pkce(challenge, "S256", "wrong-verifier"));
        // `plain` is the identity transform and is rejected outright (OAuth 2.1 requires S256).
        assert!(!verify_pkce("abc", "plain", "abc"));
        assert!(!verify_pkce("abc", "unknown", "abc"));
    }

    #[test]
    fn code_round_trip_and_tamper() {
        const SECRET: &str = "as-test-secret-key-base-0000000000000000";
        let claims = CodeClaims {
            client_id: "cli".into(),
            redirect_uri: "https://app/cb".into(),
            code_challenge: "ch".into(),
            code_challenge_method: "S256".into(),
            scope: "mcp:read".into(),
            sub: "42".into(),
            exp: now_secs() + 60,
            nonce: "n1".into(),
            auth_time: now_secs(),
            rev: None,
        };
        let code = issue_code(SECRET, &claims);
        let got = verify_code(&[SECRET], &code).unwrap();
        assert_eq!(got.sub, "42");
        assert_eq!(got.client_id, "cli");
        // Wrong secret / garbage rejected.
        assert!(verify_code(&["other"], &code).is_none());
        assert!(verify_code(&[SECRET], "no-dot").is_none());
    }

    #[test]
    fn refresh_claims_round_trip_carry_auth_time() {
        const SECRET: &str = "as-test-secret-key-base-0000000000000000";
        let claims = RefreshClaims {
            sub: "42".into(),
            scope: "mcp:read".into(),
            aud: "https://api.example/mcp".into(),
            client_id: "cli".into(),
            family: "fam-1".into(),
            jti: "jti-1".into(),
            exp: now_secs() + 60,
            auth_time: Some(now_secs() - 500),
            rev: None,
        };
        let token = issue_refresh(SECRET, &claims);
        let got = verify_refresh(&[SECRET], &token).unwrap();
        assert_eq!(got.auth_time, claims.auth_time);
        assert_eq!(got.family, "fam-1");
    }

    #[test]
    fn a_refresh_token_issued_before_auth_time_existed_deserializes_with_none() {
        // Simulates a live refresh token minted by a pre-#182 build: its signed JSON payload has
        // no `auth_time` key at all (not `null` — the key is *absent*, exactly what an older
        // `RefreshClaims` without the field would have serialized). `#[serde(default)]` must
        // still deserialize it — rejecting it outright would break every live refresh token on
        // upgrade — and the missing claim must read as `None`, never `0`/`iat`/"now" backfilled
        // from elsewhere. This is the exact backward-compatibility case the CHANGELOG documents.
        const SECRET: &str = "as-test-secret-key-base-0000000000000000";
        let legacy_json = json!({
            "sub": "42",
            "scope": "mcp:read",
            "aud": "https://api.example/mcp",
            "client_id": "cli",
            "family": "fam-1",
            "jti": "jti-1",
            "exp": now_secs() + 60,
            // deliberately no "auth_time" key
        });
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&legacy_json).unwrap());
        let sig = mac(REFRESH_CONTEXT, SECRET, &payload);
        let legacy_token = format!("{payload}.{sig}");

        let got = verify_refresh(&[SECRET], &legacy_token).expect("a validly-signed legacy token");
        assert_eq!(got.auth_time, None);
    }

    #[test]
    fn tampering_with_a_refresh_tokens_auth_time_invalidates_its_signature() {
        // `auth_time` is inside the same signed JSON payload as every other refresh claim, so it
        // is MAC-covered exactly like `family`/`jti`/`exp` — an attacker who edits it without the
        // secret cannot produce a token that still verifies. Proven by editing the raw payload
        // (not by re-issuing through `issue_refresh`, which would just sign the tampered value
        // honestly) and confirming the *original* signature no longer matches.
        const SECRET: &str = "as-test-secret-key-base-0000000000000000";
        let claims = RefreshClaims {
            sub: "42".into(),
            scope: "mcp:read".into(),
            aud: "https://api.example/mcp".into(),
            client_id: "cli".into(),
            family: "fam-1".into(),
            jti: "jti-1".into(),
            exp: now_secs() + 60,
            auth_time: Some(now_secs() - 500),
            rev: None,
        };
        let token = issue_refresh(SECRET, &claims);
        let (payload, sig) = token.split_once('.').unwrap();

        // Decode the payload, bump `auth_time` forward (as an attacker holding a stale-auth_time
        // refresh token would want to), re-encode, but keep the *original* signature.
        let mut json: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        json["auth_time"] = serde_json::json!(now_secs());
        let tampered_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json).unwrap());
        let tampered_token = format!("{tampered_payload}.{sig}");

        assert!(verify_refresh(&[SECRET], &tampered_token).is_none());
    }

    #[test]
    fn redirect_uri_validation() {
        // Accepted: https (any host), loopback http (incl. IPv6, with/without port), private-use.
        assert!(is_valid_redirect_uri("https://app.example/callback"));
        assert!(is_valid_redirect_uri("http://localhost:8080/cb"));
        assert!(is_valid_redirect_uri("http://127.0.0.1/cb"));
        assert!(is_valid_redirect_uri("http://[::1]/cb"));
        assert!(is_valid_redirect_uri("http://[::1]:3000/cb"));
        assert!(is_valid_redirect_uri("com.example.app:/oauth2redirect"));
        // Rejected: non-loopback http, dangerous/opaque schemes, schemeless, whitespace.
        assert!(!is_valid_redirect_uri("http://evil.example/cb"));
        assert!(!is_valid_redirect_uri("javascript:alert(1)"));
        assert!(!is_valid_redirect_uri("data:text/html,x"));
        assert!(!is_valid_redirect_uri("/just/a/path"));
        assert!(!is_valid_redirect_uri("https://app.example/ cb"));
        assert!(!is_valid_redirect_uri(""));
        // Rejected: loopback look-alikes and userinfo tricks must NOT pass as loopback.
        assert!(!is_valid_redirect_uri("http://localhost.evil.com/cb"));
        assert!(!is_valid_redirect_uri("http://127.0.0.1.evil.com/cb"));
        assert!(!is_valid_redirect_uri("http://127.0.0.1@evil.com/cb"));
        assert!(!is_valid_redirect_uri("http://localhost@evil.com/cb"));
    }

    #[test]
    fn loopback_redirect_uri_detection_for_the_consent_warning() {
        // Used only to decide whether `render_consent` shows the extra `localhost` warning — it
        // must agree with `is_loopback_authority`'s notion of loopback, including the same
        // look-alike/userinfo refusals.
        assert!(is_loopback_redirect_uri("http://localhost:3000/cb"));
        assert!(is_loopback_redirect_uri("http://127.0.0.1/cb"));
        assert!(is_loopback_redirect_uri("http://[::1]/cb"));
        assert!(!is_loopback_redirect_uri("https://app.example/cb"));
        assert!(!is_loopback_redirect_uri("http://evil.example/cb"));
        assert!(!is_loopback_redirect_uri("http://localhost.evil.com/cb"));
        assert!(!is_loopback_redirect_uri("com.example.app:/oauth2redirect"));
    }

    #[test]
    fn the_consent_form_carries_every_field_the_approval_post_needs() {
        // The AS owns this form outright — whatever renders around it, including a host's own
        // `consent_renderer` shell. Every hidden field `ConsentParams` deserializes must be here,
        // the CSRF token included, POSTing back to the AS's own endpoint: a form missing any of
        // them either can't complete the flow or completes it unauthenticated.
        let claims = CodeClaims {
            client_id: "cli".into(),
            redirect_uri: "https://app.example/cb".into(),
            code_challenge: "ch".into(),
            code_challenge_method: "S256".into(),
            scope: "mcp:read".into(),
            sub: "42".into(),
            exp: now_secs() + 60,
            nonce: "n1".into(),
            auth_time: now_secs(),
            rev: None,
        };
        let form = render_consent_form(&claims, Some("st8"), "csrf-token", &ErrorLocale::default());
        assert!(form.contains(&format!("action=\"{CONSENT_PATH}\"")));
        assert!(form.contains("method=\"post\""));
        for (name, value) in [
            ("client_id", "cli"),
            ("redirect_uri", "https://app.example/cb"),
            ("code_challenge", "ch"),
            ("code_challenge_method", "S256"),
            ("scope", "mcp:read"),
            ("state", "st8"),
            ("csrf", "csrf-token"),
        ] {
            assert!(
                form.contains(&format!("name=\"{name}\" value=\"{value}\"")),
                "missing hidden field {name}: {form}"
            );
        }
        assert!(form.contains("value=\"approve\""));
        assert!(form.contains("value=\"deny\""));
    }

    #[test]
    fn the_consent_form_escapes_a_client_controlled_value() {
        // A dynamically-registered client asserts its own `scope`/`redirect_uri`; breaking out of
        // the `value="..."` attribute would let it inject markup into whatever page embeds this
        // form — including a host's own shell, which never sees these values un-escaped.
        let claims = CodeClaims {
            client_id: "cli".into(),
            redirect_uri: "https://app.example/cb".into(),
            code_challenge: "ch".into(),
            code_challenge_method: "S256".into(),
            scope: "\"><script>alert(1)</script>".into(),
            sub: "42".into(),
            exp: now_secs() + 60,
            nonce: "n1".into(),
            auth_time: now_secs(),
            rev: None,
        };
        let form = render_consent_form(&claims, None, "csrf-token", &ErrorLocale::default());
        assert!(!form.contains("<script>"));
        assert!(form.contains("&quot;&gt;&lt;script&gt;"));
    }

    #[test]
    fn the_consent_form_localizes_its_button_labels() {
        let claims = CodeClaims {
            client_id: "cli".into(),
            redirect_uri: "https://app.example/cb".into(),
            code_challenge: "ch".into(),
            code_challenge_method: "S256".into(),
            scope: "mcp:read".into(),
            sub: "42".into(),
            exp: now_secs() + 60,
            nonce: "n1".into(),
            auth_time: now_secs(),
            rev: None,
        };
        let locale = ErrorLocale::new("pl", |key: &str| match key {
            "oauth_consent_approve" => Some("Zatwierd\u{17a}".to_string()),
            _ => None,
        });
        let form = render_consent_form(&claims, None, "csrf-token", &locale);
        assert!(form.contains("Zatwierd"));
        assert!(form.contains(">Deny<"), "an untranslated key keeps English");
    }
}
