//! K8: onrush-auth over a **uuid-keyed** user model. The user, and the API-token rows, are keyed
//! by `Uuid` with `Uuid` user foreign keys (the auth tables share the user model's id type).
//!
//! Security-sensitive, so the negatives come first in each group: a stale `"42"` session in a uuid
//! app reads as anonymous and is logged out; a uuid token never verifies as an `i64` and an `i64`
//! token never as a `Uuid`; one user can never revoke another's API token.
//!
//! Runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and the crate
//! is built with `--features onrush-orm/postgres` (CI's `postgres` job).

use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::IntoResponse;
use axum::routing::get;
use onrush_auth::actions::{self as auth, run_reset_password};
use onrush_auth::api_token::{
    ApiTokenRecord, ApiTokenVerifier, authenticate_token, digest_token, generate_token,
    revoke_all_tokens, revoke_credentials, revoke_token, revoke_token_and_notify,
};
use onrush_auth::input;
use onrush_auth::{
    AuthUser, CurrentUser, RequireUser, SessionAuth, SessionRevocationVerifier, current_user,
    revoke_sessions, revoke_sessions_and_notify, tokens,
};
use onrush_core::{Actor, AnyId, Config};
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_test::TestClient;
use onrush_web::authz::{BearerVerifier, actor_from_session_checked, session_revoked};
use onrush_web::middleware::browser_pipeline;
use onrush_web::session::USER_ID_KEY;
use onrush_web::{AppState, Session, SharedSessionAuthVerifier};

const UUID_A: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";

#[derive(Clone, toasty::Model, Resource)]
#[table = "k8_users"]
struct UUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
    #[rush(private)]
    password_reset_token_digest: Option<String>,
    #[rush(private)]
    password_reset_sent_at: Option<i64>,
}

impl AuthUser for UUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

#[actions]
impl UUser {
    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(
        &self,
        input: &input::ResetPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, Duration::from_secs(3600)).await
    }
}

/// An API-token row keyed by `Uuid`, with a `Uuid` user FK.
#[derive(Clone, toasty::Model, Resource)]
#[table = "k8_api_tokens"]
struct UToken {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    #[unique]
    #[rush(private)]
    token_digest: String,
    #[rush(private)]
    revoked_at: Option<i64>,
}

impl ApiTokenRecord for UToken {
    fn user_id(&self) -> Uuid {
        self.user_id
    }
    fn token_digest(&self) -> &str {
        &self.token_digest
    }
    fn revoked_at(&self) -> Option<i64> {
        self.revoked_at
    }
}

/// Serializes the tests when they share one PostgreSQL database.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `None` = skip (PostgreSQL requested but the driver is not built in).
async fn repo() -> Option<Repo> {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = match Repo::builder()
        .register::<UUser>()
        .register::<UToken>()
        .connect(&url)
        .await
    {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return None;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    let mut conn = repo.db().connection().await.unwrap();
    for table in ["k8_api_tokens", "k8_users"] {
        toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
            .exec(&mut conn)
            .await
            .unwrap();
    }
    drop(conn);
    repo.sync_schema().await.unwrap();
    Some(repo)
}

fn state(repo: &Repo) -> AppState {
    AppState::new(&Config::for_test(), repo.clone(), PubSub::new())
}

async fn make_user(repo: &Repo, email: &str) -> UUser {
    repo.create_with::<UUser>(
        Changeset::new()
            .put(UUser::EMAIL, email)
            .put(UUser::PASSWORD_HASH, "not-a-real-hash"),
    )
    .await
    .unwrap()
}

async fn make_token(repo: &Repo, user: &UUser) -> (String, UToken) {
    let (token, digest) = generate_token();
    let row = repo
        .create_with::<UToken>(
            Changeset::new()
                .put(UToken::USER_ID, user.id)
                .put(UToken::TOKEN_DIGEST, digest),
        )
        .await
        .unwrap();
    (token, row)
}

// --- sessions -----------------------------------------------------------------------------

#[test]
fn log_in_stores_the_canonical_hyphenated_text_and_reads_back_as_a_uuid() {
    let id: Uuid = UUID_A.parse().unwrap();
    let session = Session::empty();
    session.log_in(id);
    assert_eq!(session.get(USER_ID_KEY).as_deref(), Some(UUID_A));
    assert_eq!(session.current_user_id_as::<Uuid>(), Some(id));
    assert!(session.is_logged_in());
    // The i64 reader fails closed for a uuid session, and the kind is not coerced.
    assert_eq!(session.current_user_id_as::<i64>(), None);

    let revocable = Session::empty();
    revocable.log_in_revocable(id, 4);
    assert_eq!(revocable.current_user_id_as::<Uuid>(), Some(id));
    assert_eq!(revocable.session_auth_version(), 4);
}

#[test]
fn an_i64_session_is_no_uuid_user() {
    let session = Session::empty();
    session.log_in(42);
    assert_eq!(session.current_user_id_as::<i64>(), Some(42));
    assert_eq!(session.current_user_id_as::<Uuid>(), None);
    assert!(session.is_logged_in());
    assert!(!Session::empty().is_logged_in());
}

#[tokio::test]
async fn current_user_helper_logs_out_a_session_of_the_wrong_kind() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let user = make_user(&repo, "helper@example.test").await;

    // A stale integer session in a uuid app: anonymous, and the session is cleared.
    let stale = Session::empty();
    stale.log_in(42);
    assert!(
        current_user::<UUser>(&repo, &stale)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !stale.is_logged_in(),
        "the wrong-kind login must be logged out"
    );

    // The right kind loads the user.
    let ok = Session::empty();
    ok.log_in_revocable(user.id, 0);
    let loaded = current_user::<UUser>(&repo, &ok).await.unwrap().unwrap();
    assert_eq!(loaded.id, user.id);

    // A uuid naming no row is anonymous, not an error.
    let ghost = Session::empty();
    ghost.log_in(Uuid::now_v7());
    assert!(
        current_user::<UUser>(&repo, &ghost)
            .await
            .unwrap()
            .is_none()
    );
}

async fn login(State(state): State<AppState>, session: Session) -> impl IntoResponse {
    let user = state
        .repo()
        .find_by_column::<UUser>("email", "browser@example.test")
        .await
        .unwrap()
        .unwrap();
    session.log_in_revocable(user.id, user.auth_version());
    (StatusCode::OK, "logged in")
}

async fn dashboard(CurrentUser(user): CurrentUser<UUser>) -> impl IntoResponse {
    (StatusCode::OK, user.email.clone())
}

async fn me(RequireUser(id): RequireUser<Uuid>) -> impl IntoResponse {
    (StatusCode::OK, id.to_string())
}

async fn me_int(RequireUser(id): RequireUser) -> impl IntoResponse {
    (StatusCode::OK, id.to_string())
}

async fn whoami(session: Session) -> impl IntoResponse {
    (StatusCode::OK, session.is_logged_in().to_string())
}

async fn client() -> Option<(TestClient, Repo, UUser)> {
    let repo = repo().await?;
    let user = make_user(&repo, "browser@example.test").await;
    let state = state(&repo);
    let router = Router::new()
        .route("/login", get(login))
        .route("/dashboard", get(dashboard))
        .route("/me", get(me))
        .route("/me_int", get(me_int))
        .route("/whoami", get(whoami))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    Some((TestClient::new(router, state), repo, user))
}

#[tokio::test]
async fn a_stale_integer_cookie_in_a_uuid_app_reads_as_anonymous_and_is_logged_out() {
    let _guard = LOCK.lock().await;
    let Some((client, _repo, _user)) = client().await else {
        return;
    };
    // Another onrush app on localhost (same dev secret, same cookie name) logged this browser in
    // as user 42.
    client.prime_session(|s| s.put(USER_ID_KEY, "42"));

    // The id-only guard: 401 (and a uuid-typed guard never sees an integer).
    client.get("/me").await.assert_status(401);
    // The browser guard: a 303 to the login page, and the session is cleared on the way.
    let resp = client.get("/dashboard").await;
    resp.assert_status(303);
    assert_eq!(resp.header("location"), Some(UUser::LOGIN_PATH));
    client
        .get("/whoami")
        .await
        .assert_ok()
        .assert_text_contains("false");
}

#[tokio::test]
async fn a_uuid_login_passes_current_user_and_require_user_uuid_but_not_the_i64_guard() {
    let _guard = LOCK.lock().await;
    let Some((client, _repo, user)) = client().await else {
        return;
    };
    client.get("/login").await.assert_ok();
    client
        .get("/dashboard")
        .await
        .assert_ok()
        .assert_text_contains("browser@example.test");
    let resp = client.get("/me").await;
    resp.assert_ok();
    assert_eq!(resp.text(), user.id.to_string());
    // The default `RequireUser` is the i64 guard: a uuid session is not that user.
    client.get("/me_int").await.assert_status(401);
}

#[tokio::test]
async fn a_uuid_session_whose_row_is_gone_is_logged_out() {
    let _guard = LOCK.lock().await;
    let Some((client, repo, user)) = client().await else {
        return;
    };
    client.get("/login").await.assert_ok();
    assert!(repo.destroy::<UUser>(user.id).await.unwrap());
    client.get("/dashboard").await.assert_status(303);
    client
        .get("/whoami")
        .await
        .assert_ok()
        .assert_text_contains("false");
}

#[tokio::test]
async fn revoking_a_uuid_users_sessions_logs_the_browser_out() {
    let _guard = LOCK.lock().await;
    let Some((client, repo, user)) = client().await else {
        return;
    };
    client.get("/login").await.assert_ok();
    client.get("/dashboard").await.assert_ok();
    assert_eq!(revoke_sessions::<UUser>(&repo, user.id).await.unwrap(), 1);
    assert_eq!(revoke_sessions::<UUser>(&repo, user.id).await.unwrap(), 2);
    client.get("/dashboard").await.assert_status(303);
    // A missing user is a not-found error, not a silent no-op.
    assert!(
        revoke_sessions::<UUser>(&repo, Uuid::now_v7())
            .await
            .is_err()
    );
}

// --- SessionRevocationVerifier ----------------------------------------------------------

fn with_verifier(state: AppState) -> AppState {
    state.manage(SessionRevocationVerifier::<UUser>::shared())
}

#[tokio::test]
async fn the_verifier_rejects_wrong_kind_missing_and_revoked_sessions() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let user = make_user(&repo, "verifier@example.test").await;
    let state = with_verifier(state(&repo));

    // The right session is the user.
    let session = Session::empty();
    session.log_in_revocable(user.id, user.auth_version());
    assert_eq!(
        actor_from_session_checked(&session, &state).await,
        Actor::user(user.id)
    );

    // A stale integer session cannot be this model's user.
    let stale = Session::empty();
    stale.log_in(42);
    assert_eq!(
        actor_from_session_checked(&stale, &state).await,
        Actor::Anonymous
    );
    assert!(session_revoked(&stale, &state).await);

    // A uuid naming no row.
    let ghost = Session::empty();
    ghost.log_in(Uuid::now_v7());
    assert_eq!(
        actor_from_session_checked(&ghost, &state).await,
        Actor::Anonymous
    );

    // Revoked.
    revoke_sessions::<UUser>(&repo, user.id).await.unwrap();
    assert_eq!(
        actor_from_session_checked(&session, &state).await,
        Actor::Anonymous
    );
}

#[tokio::test]
async fn revoke_sessions_and_notify_publishes_on_the_uuid_topic() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let user = make_user(&repo, "notify@example.test").await;
    let state = state(&repo);
    let topic = onrush_web::authz::credential_revoked_topic(user.id);
    assert_eq!(topic, format!("rush:credential_revoked:{}", user.id));
    let mut listener = state.pubsub().subscribe(topic);

    let target = revoke_sessions_and_notify::<UUser>(&state, user.id)
        .await
        .unwrap();
    let fresh = repo.fetch::<UUser>(user.id).await.unwrap().unwrap();
    assert_eq!(fresh.auth_version(), target);
    assert!(listener.try_recv().unwrap().is_some());

    // A different user's topic stays quiet.
    let other = Uuid::now_v7();
    let mut quiet = state
        .pubsub()
        .subscribe(onrush_web::authz::credential_revoked_topic(other));
    let _ = revoke_sessions_and_notify::<UUser>(&state, user.id).await;
    assert!(quiet.try_recv().unwrap().is_none());
}

#[allow(dead_code)]
fn _verifier_is_the_shared_alias() -> SharedSessionAuthVerifier {
    SessionRevocationVerifier::<UUser>::shared()
}

// --- tokens: password reset, the confirm token, kind crossing -------------------------------

const SECRET: &str = "uuid-users-secret-key-base-0000000000000";

#[test]
fn a_uuid_token_verifies_only_as_that_uuid() {
    let id: Uuid = UUID_A.parse().unwrap();
    let token = tokens::issue(SECRET, "email_confirm", id, Duration::from_secs(3600));
    assert_eq!(
        tokens::verify_as::<Uuid>(SECRET, "email_confirm", &token),
        Some(id)
    );
    assert_eq!(
        tokens::verify_any_as::<Uuid>(&["old", SECRET], "email_confirm", &token),
        Some(id)
    );
    // The i64 readers are `None` for a uuid token (kind crossing), as is any wrong purpose,
    // secret or tamper.
    assert_eq!(
        tokens::verify_as::<i64>(SECRET, "email_confirm", &token),
        None
    );
    assert_eq!(
        tokens::verify_as::<Uuid>(SECRET, "password_reset", &token),
        None
    );
    assert_eq!(
        tokens::verify_as::<Uuid>("other", "email_confirm", &token),
        None
    );
    // The payload carries the canonical text.
    let (payload, _) = token.split_once('.').unwrap();
    let text = String::from_utf8(
        base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload).unwrap(),
    )
    .unwrap();
    assert!(
        text.starts_with(&format!("email_confirm:{UUID_A}:")),
        "{text}"
    );
}

#[test]
fn an_i64_token_never_verifies_as_a_uuid() {
    let token = tokens::issue(SECRET, "password_reset", 42, Duration::from_secs(3600));
    assert_eq!(
        tokens::verify_as::<i64>(SECRET, "password_reset", &token),
        Some(42)
    );
    assert_eq!(
        tokens::verify_as::<Uuid>(SECRET, "password_reset", &token),
        None
    );
    assert_eq!(
        tokens::verify_any_as::<Uuid>(&[SECRET], "password_reset", &token),
        None
    );
    // `issue` takes an AnyId as well as a literal.
    let any = tokens::issue(
        SECRET,
        "password_reset",
        AnyId::from(42i64),
        Duration::from_secs(60),
    );
    assert_eq!(
        tokens::verify_as::<i64>(SECRET, "password_reset", &any),
        Some(42)
    );
}

#[tokio::test]
async fn password_reset_over_a_uuid_user() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let user = make_user(&repo, "reset@example.test").await;
    let ttl = Duration::from_secs(3600);

    let token = tokens::issue(SECRET, "password_reset", user.id, ttl);
    repo.update_with::<UUser>(
        user.id,
        Changeset::new()
            .put(UUser::PASSWORD_RESET_TOKEN_DIGEST, tokens::digest(&token))
            .put(UUser::PASSWORD_RESET_SENT_AT, tokens::now_secs()),
    )
    .await
    .unwrap();
    let uid = tokens::verify_as::<Uuid>(SECRET, "password_reset", &token).unwrap();
    assert_eq!(uid, user.id);

    // Another user's id cannot consume this token, nor can a wrong token.
    let other = make_user(&repo, "reset-other@example.test").await;
    let password = "a long enough password";
    assert!(
        run_reset_password::<UUser>(&repo, other.id, &token, password)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        run_reset_password::<UUser>(&repo, uid, "not-the-token", password)
            .await
            .unwrap()
            .is_none()
    );

    // The right one wins once; the replay finds nothing.
    let version = run_reset_password::<UUser>(&repo, uid, &token, password)
        .await
        .unwrap();
    assert_eq!(version, Some(1));
    assert!(
        run_reset_password::<UUser>(&repo, uid, &token, "another long password")
            .await
            .unwrap()
            .is_none()
    );
    let stored = repo.fetch::<UUser>(uid).await.unwrap().unwrap();
    assert!(onrush_auth::verify_password(
        password,
        &stored.password_hash
    ));
    assert_eq!(stored.auth_version, Some(1));
    assert!(stored.password_reset_token_digest.is_none());
}

// --- API tokens --------------------------------------------------------------------------

#[tokio::test]
async fn api_tokens_issue_authenticate_and_resolve_a_uuid_user() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let user = make_user(&repo, "tok@example.test").await;
    let (token, row) = make_token(&repo, &user).await;

    let found = authenticate_token::<UToken>(&repo, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, row.id);
    assert_eq!(ApiTokenRecord::user_id(&found), user.id);
    assert!(
        authenticate_token::<UToken>(&repo, "rush_not-a-token")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(digest_token(&token), row.token_digest);

    // The bearer verifier hands the framework a uuid AnyId.
    let verifier = ApiTokenVerifier::<UToken>::new();
    assert_eq!(
        verifier.verify(&repo, &token).await,
        Some(AnyId::from(user.id))
    );
    assert_eq!(verifier.verify(&repo, "rush_nope").await, None);
}

#[tokio::test]
async fn revoking_an_api_token_is_scoped_to_its_owner() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let owner = make_user(&repo, "own@example.test").await;
    let thief = make_user(&repo, "thief@example.test").await;
    let (token, row) = make_token(&repo, &owner).await;

    // Another uuid user cannot revoke it, and cannot tell it exists.
    assert!(
        !revoke_token::<UToken>(&repo, thief.id, row.id)
            .await
            .unwrap()
    );
    // A wrong-id (missing row) reads the same.
    assert!(
        !revoke_token::<UToken>(&repo, owner.id, Uuid::now_v7())
            .await
            .unwrap()
    );
    assert!(
        authenticate_token::<UToken>(&repo, &token)
            .await
            .unwrap()
            .is_some()
    );

    assert!(
        revoke_token::<UToken>(&repo, owner.id, row.id)
            .await
            .unwrap()
    );
    assert!(
        authenticate_token::<UToken>(&repo, &token)
            .await
            .unwrap()
            .is_none()
    );
    // Idempotent.
    assert!(
        !revoke_token::<UToken>(&repo, owner.id, row.id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn revoke_all_tokens_and_credentials_only_touch_that_owner() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let a = make_user(&repo, "a@example.test").await;
    let b = make_user(&repo, "b@example.test").await;
    let (ta1, _) = make_token(&repo, &a).await;
    let (ta2, _) = make_token(&repo, &a).await;
    let (tb, _) = make_token(&repo, &b).await;

    assert_eq!(revoke_all_tokens::<UToken>(&repo, a.id).await.unwrap(), 2);
    assert!(
        authenticate_token::<UToken>(&repo, &ta1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        authenticate_token::<UToken>(&repo, &ta2)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        authenticate_token::<UToken>(&repo, &tb)
            .await
            .unwrap()
            .is_some()
    );

    // Credentials: tokens and sessions together.
    let state = state(&repo);
    let (tb2, _) = make_token(&repo, &b).await;
    let version = revoke_credentials::<UUser, UToken>(&state, b.id)
        .await
        .unwrap();
    assert_eq!(version, 1);
    assert!(
        authenticate_token::<UToken>(&repo, &tb)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        authenticate_token::<UToken>(&repo, &tb2)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn revoke_token_and_notify_announces_only_a_real_revocation() {
    let _guard = LOCK.lock().await;
    let Some(repo) = repo().await else { return };
    let owner = make_user(&repo, "n-own@example.test").await;
    let other = make_user(&repo, "n-other@example.test").await;
    let (_token, row) = make_token(&repo, &owner).await;
    let state = state(&repo);
    let mut listener = state
        .pubsub()
        .subscribe(onrush_web::authz::credential_revoked_topic(owner.id));

    // A no-op (wrong owner) publishes nothing.
    assert!(
        !revoke_token_and_notify::<UToken>(&state, other.id, row.id)
            .await
            .unwrap()
    );
    assert!(listener.try_recv().unwrap().is_none());

    assert!(
        revoke_token_and_notify::<UToken>(&state, owner.id, row.id)
            .await
            .unwrap()
    );
    assert!(listener.try_recv().unwrap().is_some());
}
