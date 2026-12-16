//! Bearer/API token authentication — a long-lived credential for API clients
//! that never carry a browser session, alongside the session-cookie login the
//! rest of this crate provides.
//!
//! ## The token model
//!
//! Unlike [`tokens`](crate::tokens)'s signed, single-use links, an API token is
//! **long-lived and revocable by the user**: it's meant to sit in a script's
//! config for months, and to show up in a "your API tokens" settings page with
//! a Revoke button. That means it has to be a real row an app can list, name,
//! and delete — not a self-contained signed credential nobody can look up.
//!
//! So the design is the opposite of [`tokens`](crate::tokens)'s HMAC scheme: [`generate_token`]
//! mints 256 random bits, returns the plaintext **once** (never store it), and
//! a SHA-256 digest of it is what actually lives in the database — the same
//! "store the digest, not the secret" idea [`tokens::digest`](crate::tokens::digest)
//! already uses for password-reset links, just without the HMAC signature or
//! expiry baked into the token itself (a DB row is easier to revoke than a
//! signature is to invalidate before it expires).
//!
//! ## What you implement (per app)
//!
//! Declare an `ApiToken` resource with a `#[unique]` digest column and an
//! owner FK, then a one-method [`ApiTokenRecord`] impl:
//!
//! ```ignore
//! #[derive(toasty::Model, Resource)]
//! struct ApiToken {
//!     #[key] #[auto] id: Uuid,
//!     #[rush(private)] user_id: Uuid,   // private: set with `put`, never mass-assigned
//!     #[unique] #[rush(private)] token_digest: String,
//!     name: String,                    // a label the user picks ("laptop", "CI")
//!     #[rush(private)] revoked_at: Option<i64>,
//! }
//!
//! impl onrush_auth::api_token::ApiTokenRecord for ApiToken {
//!     fn user_id(&self) -> Uuid { self.user_id }
//!     fn token_digest(&self) -> &str { &self.token_digest }
//!     fn revoked_at(&self) -> Option<i64> { self.revoked_at }
//! }
//! ```
//!
//! ## Issuing, verifying, revoking
//!
//! ```ignore
//! // Issue: show `token` to the caller exactly once (a response body, never logged
//! // or emailed); only `digest` is stored.
//! let (token, digest) = onrush_auth::api_token::generate_token();
//! let cs = Changeset::new()
//!     .cast(&params, ApiToken::NAME)
//!     .put(ApiToken::USER_ID, current_user.id)
//!     .put(ApiToken::TOKEN_DIGEST, digest);
//! let record: ApiToken = repo.create_with::<ApiToken>(cs).await?;
//!
//! // Verify (usually via the extractor below, not called directly):
//! let owner = onrush_auth::api_token::authenticate_token::<ApiToken>(repo, &token).await?;
//!
//! // Revoke — scoped to the CALLER's own id, never a request-supplied one; a
//! // token belonging to someone else reads back as "not found," same as any
//! // other owner-scoped resource:
//! onrush_auth::api_token::revoke_token::<ApiToken>(repo, current_user.id, token_id).await?;
//! ```
//!
//! ## Route protection
//!
//! [`RequireApiToken<T>`] guards a **pure API** route, bearer-only, mirroring
//! [`crate::RequireUser`]'s shape but requiring a token instead of a session:
//!
//! ```ignore
//! async fn me(RequireApiToken(token): RequireApiToken<ApiToken>) -> Result<Response> {
//!     // token.user_id() is who the caller authenticated as.
//! }
//! ```
//!
//! To accept **either** a bearer token or a session cookie on the same route —
//! the shape `onrush-json`'s generated CRUD uses — install an
//! [`onrush_web::authz::SharedBearerVerifier`] at boot with [`ApiTokenVerifier`]
//! and let [`onrush_web::authz::actor_from_request`] resolve the
//! [`Actor`](onrush_core::Actor) token-first, session-fallback:
//!
//! ```ignore
//! let verifier: onrush_web::SharedBearerVerifier =
//!     std::sync::Arc::new(onrush_auth::api_token::ApiTokenVerifier::<ApiToken>::new());
//! let state = AppState::new(&config, repo, pubsub).manage(verifier);
//! ```

use std::marker::PhantomData;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use sha2::{Digest, Sha256};

use onrush_core::Result;
use onrush_orm::{Changeset, FieldRef, Repo, Resource};
use onrush_web::{AppState, BearerVerifier};

/// A resource row backing one issued API token. Implement it on your own
/// `ApiToken` model — the lookup uses [`Repo::find_by`], keyed on
/// [`DIGEST_FIELD`](Self::DIGEST_FIELD), so the field it names must be
/// `#[unique]` (same requirement [`crate::AuthUser::IDENTITY_FIELD`] has).
///
/// The token row's own key and its `user_id` column share one id type, the **user model's**
/// key (`<User as Resource>::Id`: `i64`, `Uuid`, ...). An app with uuid users and an `i64`
/// token table cannot implement this trait; declare the token table with the user's key type.
pub trait ApiTokenRecord: Resource {
    /// The id of the user this token authenticates as: the same type as this row's key.
    /// (An existing impl written `-> i64` for an `i64`-keyed model still compiles.)
    fn user_id(&self) -> <Self as Resource>::Id;

    /// This token's stored digest (see [`digest_token`]) — only read back for
    /// diagnostics; verification looks it up by [`DIGEST_FIELD`](Self::DIGEST_FIELD)
    /// directly, it doesn't compare this getter's value.
    fn token_digest(&self) -> &str;

    /// When this token was revoked, or `None` if it's still live. Defaults to
    /// "never revocable" — override to return a persisted `revoked_at` column
    /// (as the doc example above does) to support [`revoke_token`].
    fn revoked_at(&self) -> Option<i64> {
        None
    }

    /// The owner column that [`revoke_all_tokens`] filters on. Defaults to `"user_id"`.
    const USER_ID_FIELD: FieldRef<Self, <Self as Resource>::Id> = FieldRef::new("user_id");

    /// The `#[unique]` column [`authenticate_token`] looks tokens up by.
    /// Defaults to `"token_digest"`.
    const DIGEST_FIELD: FieldRef<Self, String> = FieldRef::new("token_digest");

    /// The column [`revoke_token`] sets to the current time. Defaults to
    /// `"revoked_at"`.
    const REVOKED_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("revoked_at");
}

/// Generate a new bearer token: 256 random bits, base64url-encoded and
/// prefixed `rush_` (so a leaked token is greppable/recognizable, the way
/// GitHub's `ghp_`/`gho_` prefixes are). Returns `(token, digest)` — show
/// `token` to the caller **exactly once** (it cannot be recovered later, by
/// design); store `digest` ([`digest_token`]'s output) instead.
pub fn generate_token() -> (String, String) {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = format!("rush_{}", URL_SAFE_NO_PAD.encode(bytes));
    let digest = digest_token(&token);
    (token, digest)
}

/// The SHA-256 digest of a presented token, base64url-encoded — what gets
/// **stored**/looked up in the database. Storing the digest (never the token)
/// means a database leak doesn't hand out live API access, the same property
/// [`crate::tokens::digest`] gives password-reset links.
pub fn digest_token(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

/// Verify a presented token: hash it, look up the matching row by
/// [`ApiTokenRecord::DIGEST_FIELD`], and return it unless it's been revoked.
/// `Ok(None)` for an unknown or revoked token — the caller can't tell which
/// (same "don't distinguish missing from invalid" shape [`crate::authenticate`]
/// uses for passwords).
pub async fn authenticate_token<T: ApiTokenRecord>(repo: &Repo, token: &str) -> Result<Option<T>> {
    let digest = digest_token(token);
    let record = repo.find_by(T::DIGEST_FIELD, &digest).await?;
    Ok(record.filter(|r| r.revoked_at().is_none()))
}

/// Revoke one token by id, **scoped to `user_id`**: sets
/// [`ApiTokenRecord::REVOKED_FIELD`] to now, so [`authenticate_token`] stops
/// accepting it immediately. Returns `true` if a live token owned by
/// `user_id` was revoked; `false` for a nonexistent id, an already-revoked
/// one, or — same outcome, deliberately indistinguishable — a token that
/// exists but belongs to someone *else*. Idempotent, not an error (matching
/// [`crate::revoke_sessions`]'s "revoking twice is fine" shape, though unlike
/// that helper this isn't a monotonic counter — there's nothing to race, a
/// token is either live or it isn't).
///
/// The `user_id` you pass is the enforcement, not a courtesy check: pass the
/// **caller's own** id (the logged-in user, or `RequireApiToken`'s own
/// `token.user_id()`) — never an id a request parameter names — the same way
/// you'd never let a request choose whose rows a query scopes to. This is
/// intentionally the same shape `#[rush(actor)]`'s owner-scoping already
/// enforces for every other per-user resource in the framework: a
/// non-owned target reads as "not found," not "forbidden," so a caller can't
/// even confirm another user's token exists.
pub async fn revoke_token<T: ApiTokenRecord>(
    repo: &Repo,
    user_id: T::Id,
    id: T::Id,
) -> Result<bool> {
    let Some(record) = repo.fetch::<T>(id).await? else {
        return Ok(false);
    };
    if record.user_id() != user_id || record.revoked_at().is_some() {
        return Ok(false);
    }
    repo.update_with::<T>(
        id,
        Changeset::new().put(T::REVOKED_FIELD, crate::tokens::now_secs()),
    )
    .await?;
    Ok(true)
}

/// Revoke every API token owned by this principal in one database statement.
/// Password/session revocation does not implicitly revoke API tokens: call this
/// in account recovery and logout-everywhere workflows alongside `revoke_sessions`.
/// Pass a trusted principal id, never an unchecked request parameter.
pub async fn revoke_all_tokens<T>(repo: &Repo, user_id: T::Id) -> Result<u64>
where
    T: ApiTokenRecord,
{
    repo.query::<T>()
        .filter(T::USER_ID_FIELD.eq(user_id))
        // A server-side write on an app-owned model: skip its `#[rush(validate)]` hook
        // (`update_all` refuses a hooked resource), per-field rules still apply.
        .update_all_skipping_hook(Changeset::new().put(T::REVOKED_FIELD, crate::tokens::now_secs()))
        .await
}

/// Retire both session cookies and API tokens for account recovery or logout
/// everywhere. Both model types are explicit because the framework cannot infer
/// an application's API token table. Only report success when both writes succeed.
pub async fn revoke_credentials<
    U: crate::AuthUser + onrush_orm::Actions,
    T: ApiTokenRecord + Resource<Id = U::Id>,
>(
    state: &AppState,
    user_id: U::Id,
) -> Result<i64> {
    revoke_all_tokens::<T>(state.repo(), user_id).await?;
    crate::revoke_sessions_and_notify::<U>(state, user_id).await
}

/// [`revoke_token`], plus the notification that makes an open connection using that token drop
/// **now** rather than at its next scheduled re-check.
///
/// The revocation is the write; this only changes when a long-lived `onrush-channels`
/// connection notices. Such a connection re-verifies its token on a cadence
/// ([`onrush_web::authz::ConnectionRecheckInterval`], 30s by default), so plain [`revoke_token`]
/// already evicts it — within that window. Call this from the route where a person clicks
/// "revoke", and the socket that token authenticated goes with it.
///
/// The notice is keyed on `user_id` and carries no verdict, so it makes *that user's* other
/// connections re-verify their own credentials and disconnects only the ones that fail —
/// revoking one of your five tokens does not drop the other four.
///
/// Returns exactly what [`revoke_token`] returns, and only notifies when something was actually
/// revoked: a no-op call (wrong owner, already revoked, nonexistent id) publishes nothing.
pub async fn revoke_token_and_notify<T: ApiTokenRecord>(
    state: &AppState,
    user_id: T::Id,
    id: T::Id,
) -> Result<bool> {
    let revoked = revoke_token::<T>(state.repo(), user_id, id).await?;
    if revoked {
        onrush_web::authz::notify_credential_revoked(state, user_id);
    }
    Ok(revoked)
}

/// A [`BearerVerifier`] backed by an [`ApiTokenRecord`] model — the piece that
/// lets `onrush-json`'s generated CRUD (or any handler using
/// [`onrush_web::authz::actor_from_request`]) accept a bearer token without
/// depending on this crate directly. Install at boot:
///
/// ```ignore
/// let state = AppState::new(&config, repo, pubsub)
///     .manage(std::sync::Arc::new(ApiTokenVerifier::<ApiToken>::new())
///         as onrush_web::SharedBearerVerifier);
/// ```
pub struct ApiTokenVerifier<T>(PhantomData<fn() -> T>);

impl<T> ApiTokenVerifier<T> {
    /// A new verifier for `T`. Zero-sized — the type parameter is all the
    /// state it needs.
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl<T> Default for ApiTokenVerifier<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl<T: ApiTokenRecord> BearerVerifier for ApiTokenVerifier<T> {
    async fn verify(&self, repo: &Repo, token: &str) -> Option<onrush_web::authz::AnyId> {
        match authenticate_token::<T>(repo, token).await {
            Ok(record) => record.map(|record| record.user_id().into()),
            // Fail-closed (an unverifiable token must never authenticate), but
            // this is the one place that distinction between "actually invalid"
            // and "the lookup itself failed" (a DB blip) would otherwise vanish
            // into an indistinguishable `None` — log it so an outage doesn't
            // read to an operator as "every API token got revoked at once."
            Err(e) => {
                tracing::warn!(error = %e, "bearer token verification failed (treating as invalid)");
                None
            }
        }
    }
}

/// Extractor for **pure API** routes that require a valid bearer token: loads
/// the token's row (one [`authenticate_token`] call) and rejects a
/// missing/unknown/revoked token with `401` plus a `WWW-Authenticate: Bearer`
/// challenge (RFC 6750) — the bearer-only sibling of [`crate::RequireUser`],
/// which reads a session instead.
///
/// Unlike [`crate::CurrentUser`] (which loads the full `User` row by session),
/// this loads the **token** row, not the user — read `.0.user_id()` for the
/// caller's identity, or fetch the `User` yourself if you need more than that.
pub struct RequireApiToken<T>(pub T);

impl<T: ApiTokenRecord> FromRequestParts<AppState> for RequireApiToken<T> {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Response> {
        let Some(token) = onrush_web::bearer_token(&parts.headers) else {
            return Err(challenge());
        };
        match authenticate_token::<T>(state.repo(), token).await {
            Ok(Some(record)) => Ok(RequireApiToken(record)),
            Ok(None) => Err(challenge()),
            Err(e) => Err(e.into_response()),
        }
    }
}

/// The `401` + `WWW-Authenticate: Bearer` [`RequireApiToken`] sends for a
/// missing, unknown, or revoked token.
fn challenge() -> Response {
    let mut resp = (StatusCode::UNAUTHORIZED, "a valid bearer token is required").into_response();
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_orm::{Changeset, Repo, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    struct ApiToken {
        #[key]
        #[auto]
        id: i64,
        user_id: i64,
        #[unique]
        #[rush(private)]
        token_digest: String,
        #[rush(private)]
        revoked_at: Option<i64>,
    }
    impl ApiTokenRecord for ApiToken {
        fn user_id(&self) -> i64 {
            self.user_id
        }
        fn token_digest(&self) -> &str {
            &self.token_digest
        }
        fn revoked_at(&self) -> Option<i64> {
            self.revoked_at
        }
    }

    async fn repo() -> Option<Repo> {
        let repo =
            crate::test_support::connect_i64(|| Repo::builder().register::<ApiToken>()).await?;
        crate::test_support::reset(&repo, &["api_tokens"]).await;
        Some(repo)
    }

    async fn issue(repo: &Repo, user_id: i64) -> (String, ApiToken) {
        let (token, digest) = generate_token();
        let record: ApiToken = repo
            .create_with::<ApiToken>(
                Changeset::new()
                    .put(ApiToken::USER_ID, user_id)
                    .put(ApiToken::TOKEN_DIGEST, digest),
            )
            .await
            .unwrap();
        (token, record)
    }

    #[tokio::test]
    async fn principal_revocation_retires_all_tokens_only_for_that_owner() {
        let Some(repo) = repo().await else { return };
        let (a, _) = issue(&repo, 1).await;
        let (b, _) = issue(&repo, 1).await;
        let (other, _) = issue(&repo, 2).await;
        assert_eq!(revoke_all_tokens::<ApiToken>(&repo, 1).await.unwrap(), 2);
        assert!(
            authenticate_token::<ApiToken>(&repo, &a)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            authenticate_token::<ApiToken>(&repo, &b)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            authenticate_token::<ApiToken>(&repo, &other)
                .await
                .unwrap()
                .is_some()
        );
    }

    /// A record whose columns have other names: the typed consts name them, and the library
    /// writes and filters through those handles.
    #[derive(Clone, toasty::Model, Resource)]
    struct OwnedKey {
        #[key]
        #[auto]
        id: i64,
        owner_id: i64,
        #[unique]
        #[rush(private)]
        digest: String,
        #[rush(private)]
        retired_at: Option<i64>,
    }
    impl ApiTokenRecord for OwnedKey {
        const USER_ID_FIELD: FieldRef<Self, i64> = FieldRef::new("owner_id");
        const DIGEST_FIELD: FieldRef<Self, String> = FieldRef::new("digest");
        const REVOKED_FIELD: FieldRef<Self, Option<i64>> = FieldRef::new("retired_at");
        fn user_id(&self) -> i64 {
            self.owner_id
        }
        fn token_digest(&self) -> &str {
            &self.digest
        }
        fn revoked_at(&self) -> Option<i64> {
            self.retired_at
        }
    }

    #[tokio::test]
    async fn overridden_column_consts_drive_every_library_read_and_write() {
        let Some(repo) =
            crate::test_support::connect_i64(|| Repo::builder().register::<OwnedKey>()).await
        else {
            return;
        };
        crate::test_support::reset(&repo, &["owned_keys"]).await;
        let (token, digest) = generate_token();
        let row: OwnedKey = repo
            .create_with(
                Changeset::new()
                    .put(OwnedKey::OWNER_ID, 5)
                    .put(OwnedKey::DIGEST, digest),
            )
            .await
            .unwrap();
        let found = authenticate_token::<OwnedKey>(&repo, &token).await.unwrap();
        assert_eq!(found.map(|r| r.id), Some(row.id));
        assert_eq!(revoke_all_tokens::<OwnedKey>(&repo, 5).await.unwrap(), 1);
        assert!(
            authenticate_token::<OwnedKey>(&repo, &token)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn generated_tokens_are_unique_prefixed_and_digest_consistently() {
        let (a, da) = generate_token();
        let (b, db) = generate_token();
        assert_ne!(a, b, "random tokens must not collide");
        assert!(a.starts_with("rush_"));
        assert_eq!(
            digest_token(&a),
            da,
            "generate_token's digest matches digest_token"
        );
        assert_ne!(da, db);
    }

    #[tokio::test]
    async fn authenticate_token_finds_a_live_token_and_rejects_wrong_or_unknown_ones() {
        let Some(repo) = repo().await else { return };
        let (token, record) = issue(&repo, 1).await;

        let found = authenticate_token::<ApiToken>(&repo, &token).await.unwrap();
        assert_eq!(found.map(|r| r.id), Some(record.id));

        assert!(
            authenticate_token::<ApiToken>(&repo, "rush_not-a-real-token")
                .await
                .unwrap()
                .is_none()
        );
        // A near-miss (one character off) must not match either.
        let mut tampered = token.clone();
        tampered.push('x');
        assert!(
            authenticate_token::<ApiToken>(&repo, &tampered)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn revoked_tokens_stop_authenticating() {
        let Some(repo) = repo().await else { return };
        let (token, record) = issue(&repo, 1).await;

        assert!(revoke_token::<ApiToken>(&repo, 1, record.id).await.unwrap());
        assert!(
            authenticate_token::<ApiToken>(&repo, &token)
                .await
                .unwrap()
                .is_none()
        );

        // Idempotent: revoking again is a clean `false`, not an error.
        assert!(!revoke_token::<ApiToken>(&repo, 1, record.id).await.unwrap());
        // A nonexistent id is likewise a clean `false`.
        assert!(!revoke_token::<ApiToken>(&repo, 1, 999_999).await.unwrap());
    }

    #[tokio::test]
    async fn revoke_token_is_scoped_to_the_owner_not_just_the_id() {
        let Some(repo) = repo().await else { return };
        let (token, record) = issue(&repo, 1).await;

        // A different user's id can't revoke it — reads back exactly like a
        // nonexistent id, not a distinguishable "forbidden."
        assert!(!revoke_token::<ApiToken>(&repo, 2, record.id).await.unwrap());
        // The token is still live: unaffected by the failed attempt.
        assert!(
            authenticate_token::<ApiToken>(&repo, &token)
                .await
                .unwrap()
                .is_some()
        );

        // The real owner can revoke it.
        assert!(revoke_token::<ApiToken>(&repo, 1, record.id).await.unwrap());
    }

    /// The notifying variant must revoke exactly as the plain one does, and announce it — but
    /// only when something actually changed. A version that published unconditionally would
    /// make every failed revoke attempt (wrong owner, already revoked) re-check and churn every
    /// one of that user's live connections, which is a free amplifier for anyone who can guess
    /// token ids.
    #[tokio::test]
    async fn revoke_token_and_notify_announces_only_a_real_revocation() {
        let Some(repo) = repo().await else { return };
        let (token, record) = issue(&repo, 1).await;
        let state = onrush_web::AppState::new(
            &onrush_core::Config::for_test(),
            repo.clone(),
            onrush_pubsub::PubSub::new(),
        );
        let mut listener = state
            .pubsub()
            .subscribe(onrush_web::authz::credential_revoked_topic(1));

        // Not the owner: no revocation, and nothing announced.
        assert!(
            !revoke_token_and_notify::<ApiToken>(&state, 2, record.id)
                .await
                .unwrap()
        );
        assert!(
            listener.try_recv().unwrap().is_none(),
            "a failed revoke must not notify"
        );

        // The owner: revoked, and announced.
        assert!(
            revoke_token_and_notify::<ApiToken>(&state, 1, record.id)
                .await
                .unwrap()
        );
        assert!(
            authenticate_token::<ApiToken>(&repo, &token)
                .await
                .unwrap()
                .is_none(),
            "the token must actually be revoked, not merely announced"
        );
        assert!(listener.try_recv().unwrap().is_some());

        // Revoking again is a no-op, and stays quiet.
        assert!(
            !revoke_token_and_notify::<ApiToken>(&state, 1, record.id)
                .await
                .unwrap()
        );
        assert!(listener.try_recv().unwrap().is_none());
    }

    #[tokio::test]
    async fn api_token_verifier_resolves_the_owning_user_id() {
        let Some(repo) = repo().await else { return };
        let (token, _record) = issue(&repo, 42).await;
        let verifier = ApiTokenVerifier::<ApiToken>::new();

        assert_eq!(verifier.verify(&repo, &token).await, Some(42.into()));
        assert_eq!(verifier.verify(&repo, "rush_bogus").await, None);
    }

    // End-to-end: `RequireApiToken` guards a route, 401-challenging a missing or
    // invalid bearer token and yielding the token row for a valid one.
    mod extractor {
        use super::*;
        use axum::Router;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use onrush_core::Config;
        use onrush_pubsub::PubSub;
        use onrush_test::TestClient;

        async fn me(RequireApiToken(token): RequireApiToken<ApiToken>) -> impl IntoResponse {
            (StatusCode::OK, token.user_id.to_string())
        }

        async fn client() -> Option<(TestClient, Repo)> {
            let repo = repo().await?;
            let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
            let router = Router::new()
                .route("/me", get(me))
                .with_state(state.clone());
            Some((TestClient::new(router, state), repo))
        }

        #[tokio::test]
        async fn a_missing_bearer_token_is_401_with_a_challenge() {
            let Some((client, _repo)) = client().await else {
                return;
            };
            let resp = client.get("/me").await;
            resp.assert_status(401);
            assert_eq!(resp.header("www-authenticate"), Some("Bearer"));
        }

        #[tokio::test]
        async fn an_unknown_bearer_token_is_401() {
            let Some((client, _repo)) = client().await else {
                return;
            };
            let resp = client
                .request(
                    "GET",
                    "/me",
                    &[("authorization", "Bearer rush_nope")],
                    Vec::new(),
                )
                .await;
            resp.assert_status(401);
        }

        #[tokio::test]
        async fn a_valid_bearer_token_authenticates_as_its_owner() {
            let Some((client, repo)) = client().await else {
                return;
            };
            let (token, _record) = issue(&repo, 7).await;
            let resp = client
                .request(
                    "GET",
                    "/me",
                    &[("authorization", &format!("Bearer {token}"))],
                    Vec::new(),
                )
                .await;
            resp.assert_ok();
            assert_eq!(resp.text(), "7");
        }

        #[tokio::test]
        async fn a_revoked_bearer_token_is_401() {
            let Some((client, repo)) = client().await else {
                return;
            };
            let (token, record) = issue(&repo, 7).await;
            revoke_token::<ApiToken>(&repo, 7, record.id).await.unwrap();
            let resp = client
                .request(
                    "GET",
                    "/me",
                    &[("authorization", &format!("Bearer {token}"))],
                    Vec::new(),
                )
                .await;
            resp.assert_status(401);
        }
    }
}
