//! The shared app of the router tests: a uuid user that declares the five auth actions and has no
//! handler code, and a harness that mounts the router in the real browser pipeline.
#![allow(dead_code)]

use std::time::Duration;

use axum::Router;
use axum::extract::Extension;
use axum::middleware::from_fn_with_state;
use axum::response::Html;
use axum::routing::get;
use onrush_auth::actions as auth;
use onrush_auth::mfa::{MfaUser, RecoveryCodeRecord, TotpUser};
use onrush_auth::router::{AuthConfig, routes_with};
use onrush_auth::{
    AuthUser, ConfirmableUser, CurrentUser, SessionRevocationVerifier, input, mfa_routes_with,
};
use onrush_core::Config;
use onrush_mailer::{Mailer, MemoryAdapter};
use onrush_orm::uuid::Uuid;
use onrush_orm::{ActionContext, Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_test::TestClient;
use onrush_view::form::Form;
use onrush_web::middleware::browser_pipeline;
use onrush_web::{AppState, Session};

#[derive(Clone, toasty::Model, Resource)]
#[table = "router_users"]
pub struct RUser {
    #[key]
    #[auto]
    pub id: Uuid,
    #[unique]
    #[rush(required, email)]
    pub email: String,
    #[rush(private)]
    pub password_hash: String,
    #[rush(private)]
    pub confirmed_at: Option<i64>,
    #[rush(private)]
    password_reset_token_digest: Option<String>,
    #[rush(private)]
    password_reset_sent_at: Option<i64>,
    #[rush(private)]
    pub auth_version: Option<i64>,
    #[rush(private)]
    pub totp_secret_encrypted: Option<String>,
    #[rush(private)]
    pub totp_pending_secret_encrypted: Option<String>,
    #[rush(private)]
    pub totp_verified_at: Option<i64>,
    #[rush(private)]
    pub totp_last_used_step: Option<i64>,
    #[rush(private)]
    pub webauthn_reg_state: Option<String>,
    #[rush(private)]
    pub webauthn_reg_state_expires_at: Option<i64>,
    #[rush(private)]
    pub webauthn_auth_state: Option<String>,
    #[rush(private)]
    pub webauthn_auth_state_expires_at: Option<i64>,
}

impl MfaUser for RUser {
    fn account_label(&self) -> Option<String> {
        Some(self.email.clone())
    }
}

impl TotpUser for RUser {
    fn totp_secret_encrypted(&self) -> Option<&str> {
        self.totp_secret_encrypted.as_deref()
    }
    fn totp_pending_secret_encrypted(&self) -> Option<&str> {
        self.totp_pending_secret_encrypted.as_deref()
    }
    fn totp_verified_at(&self) -> Option<i64> {
        self.totp_verified_at
    }
    fn totp_last_used_step(&self) -> Option<i64> {
        self.totp_last_used_step
    }
}

#[cfg(feature = "passkeys")]
impl onrush_auth::passkey::WebauthnUser for RUser {
    fn webauthn_reg_state(&self) -> Option<&str> {
        self.webauthn_reg_state.as_deref()
    }
    fn webauthn_reg_state_expires_at(&self) -> Option<i64> {
        self.webauthn_reg_state_expires_at
    }
    fn webauthn_auth_state(&self) -> Option<&str> {
        self.webauthn_auth_state.as_deref()
    }
    fn webauthn_auth_state_expires_at(&self) -> Option<i64> {
        self.webauthn_auth_state_expires_at
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "router_recovery_codes"]
pub struct RRecoveryCode {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(private)]
    pub user_id: Uuid,
    #[rush(private)]
    pub code_hash: String,
    #[rush(private)]
    pub used_at: Option<i64>,
}

impl RecoveryCodeRecord for RRecoveryCode {
    fn code_id(&self) -> Uuid {
        self.id
    }
    fn user_id(&self) -> Uuid {
        self.user_id
    }
    fn code_hash(&self) -> &str {
        &self.code_hash
    }
    fn used_at(&self) -> Option<i64> {
        self.used_at
    }
}

#[cfg(feature = "passkeys")]
#[derive(Clone, toasty::Model, Resource)]
#[table = "router_passkeys"]
pub struct RPasskey {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(private)]
    pub user_id: Uuid,
    #[unique]
    #[rush(private)]
    pub credential_id: String,
    #[rush(private)]
    pub credential_state: String,
    #[rush(private)]
    pub sign_count: Option<i64>,
    #[rush(private)]
    pub backup_eligible: Option<bool>,
    #[rush(private)]
    pub backup_state: Option<bool>,
    pub nickname: String,
    #[rush(private)]
    pub created_at: i64,
    #[rush(private)]
    pub last_used_at: Option<i64>,
}

#[cfg(feature = "passkeys")]
impl onrush_auth::passkey::PasskeyRecord for RPasskey {
    fn record_id(&self) -> Uuid {
        self.id
    }
    fn user_id(&self) -> Uuid {
        self.user_id
    }
    fn credential_id(&self) -> &str {
        &self.credential_id
    }
    fn credential_state(&self) -> &str {
        &self.credential_state
    }
    fn sign_count(&self) -> Option<i64> {
        self.sign_count
    }
    fn backup_eligible(&self) -> Option<bool> {
        self.backup_eligible
    }
    fn backup_state(&self) -> Option<bool> {
        self.backup_state
    }
    fn nickname(&self) -> &str {
        &self.nickname
    }
    fn created_at(&self) -> i64 {
        self.created_at
    }
    fn last_used_at(&self) -> Option<i64> {
        self.last_used_at
    }
}

impl AuthUser for RUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

impl ConfirmableUser for RUser {
    fn confirmed_at(&self) -> Option<i64> {
        self.confirmed_at
    }
}

#[actions]
impl RUser {
    /// Create an account.
    #[action(edges(none), args(RUser::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::register(ctx)
    }

    /// Confirm the email address.
    #[action(edges(none))]
    async fn confirm_email(
        &self,
        input: &input::ConfirmEmail,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::confirm_email(self, ctx)
    }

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

    /// Change the password of the signed-in user.
    #[action(edges(none), prepare = auth::verify_current_password::<RUser>)]
    async fn change_password(
        &self,
        input: &input::ChangePassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::change_password(self, ctx)
    }

    /// Sign this account out on every device.
    #[action(edges(html))]
    fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
        auth::revoke_sessions(self, input)
    }
}

async fn dashboard(CurrentUser(user): CurrentUser<RUser>) -> String {
    format!("Signed in as {}", user.email)
}

/// A page that needs an elevated session, not just a login.
async fn security(
    onrush_auth::mfa::RequireMfa(user): onrush_auth::mfa::RequireMfa<RUser>,
) -> String {
    format!("Elevated as {}", user.email)
}

pub struct Harness {
    pub state: AppState,
    pub router: Router,
    pub mailbox: MemoryAdapter,
    /// Held on a shared PostgreSQL database, so the tests run one at a time.
    _guard: Option<tokio::sync::MutexGuard<'static, ()>>,
}

impl Harness {
    pub fn client(&self) -> TestClient {
        TestClient::from_final(self.router.clone(), self.state.clone())
    }
}

/// Serializes the tests when they share one PostgreSQL database (`TEST_DATABASE_URL`).
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The repo of one test: in-memory SQLite, or the `TEST_DATABASE_URL` database (CI's `postgres`
/// job runs the router tests there, with `--test-threads=1`). On PostgreSQL the tables are
/// dropped and created afresh, and the guard keeps the other tests out until the harness drops.
async fn connect() -> (Repo, Option<tokio::sync::MutexGuard<'static, ()>>) {
    fn builder() -> onrush_orm::RepoBuilder {
        let builder = Repo::builder()
            .register::<RUser>()
            .register::<RRecoveryCode>();
        #[cfg(feature = "passkeys")]
        let builder = builder.register::<RPasskey>();
        builder
    }
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    if let Some(url) = url {
        let guard = LOCK.lock().await;
        match builder().connect(&url).await {
            Ok(repo) => {
                let mut conn = repo.db().connection().await.unwrap();
                for table in ["router_passkeys", "router_recovery_codes", "router_users"] {
                    toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
                        .exec(&mut conn)
                        .await
                        .unwrap();
                }
                drop(conn);
                repo.sync_schema().await.unwrap();
                return (repo, Some(guard));
            }
            Err(e) if e.to_string().contains("feature not enabled") => {
                eprintln!("built without `--features onrush-orm/postgres`, using SQLite ({e})");
            }
            Err(e) => panic!("could not connect to {url}: {e}"),
        }
    }
    let repo = builder().connect("sqlite::memory:").await.unwrap();
    repo.sync_schema().await.unwrap();
    (repo, None)
}

/// The password routes and the TOTP routes.
pub async fn harness_with(config: AuthConfig) -> Harness {
    build(config, false, false).await
}

/// The password routes, the TOTP routes and the passkey routes, with a `Webauthn` handle for
/// [`RP_ID`] and [`ORIGIN`].
#[cfg(feature = "passkeys")]
pub async fn passkey_harness_with(config: AuthConfig) -> Harness {
    build(config, true, false).await
}

/// [`passkey_harness_with`] with a managed `CspPolicy`, and an outer layer that gives every
/// request the nonce [`CSP_NONCE`], as `Onrush::serve` does with a fresh one.
#[cfg(feature = "passkeys")]
pub async fn passkey_harness_with_csp(config: AuthConfig) -> Harness {
    build(config, true, true).await
}

/// The nonce of every request in [`passkey_harness_with_csp`].
pub const CSP_NONCE: &str = "n0nce-of-this-request";

#[cfg(feature = "passkeys")]
pub const RP_ID: &str = "example.com";
#[cfg(feature = "passkeys")]
pub const ORIGIN: &str = "https://example.com";

/// The TOTP routes of the library, beside the password routes `password` of the caller: the
/// handlers that `rush eject auth --controller` writes (`ejected_router.rs`).
pub async fn harness_mounting(password: Router<AppState>) -> Harness {
    build_with(password, AuthConfig::default(), false, false).await
}

async fn build(config: AuthConfig, passkeys: bool, csp: bool) -> Harness {
    build_with(routes_with::<RUser>(config.clone()), config, passkeys, csp).await
}

async fn build_with(
    password: Router<AppState>,
    config: AuthConfig,
    passkeys: bool,
    csp: bool,
) -> Harness {
    let (repo, guard) = connect().await;
    let mut state = AppState::new(&Config::for_test(), repo, PubSub::new())
        .manage(SessionRevocationVerifier::<RUser>::shared());
    if csp {
        state = state.manage(onrush_web::CspPolicy::new(|nonce| {
            format!("script-src 'self' 'nonce-{nonce}'")
        }));
    }
    #[cfg(feature = "passkeys")]
    let state = state.manage(std::sync::Arc::new(
        onrush_auth::passkey::build_webauthn(
            RP_ID,
            &onrush_auth::passkey::Url::parse(ORIGIN).unwrap(),
            "Test App",
        )
        .unwrap(),
    ));
    let mailbox = MemoryAdapter::new();
    let mailer = Mailer::new(mailbox.clone()).with_default_from(("Test", "test@example.com"));
    let second_factor = if passkeys {
        #[cfg(feature = "passkeys")]
        {
            onrush_auth::passkey_routes_with::<RUser, RRecoveryCode, RPasskey>(config.clone())
        }
        #[cfg(not(feature = "passkeys"))]
        {
            unreachable!("the passkey harness needs the `passkeys` feature")
        }
    } else {
        mfa_routes_with::<RUser, RRecoveryCode>(config.clone())
    };
    let router = Router::new()
        // The page that a client scrapes its first CSRF token from.
        .route(
            "/",
            get(|session: Session| async move {
                Html(
                    Form::new("/login")
                        .csrf(session.csrf_token())
                        .submit("Continue")
                        .to_string(),
                )
            }),
        )
        .route("/dashboard", get(dashboard))
        .route("/settings/security", get(security))
        .merge(password)
        .merge(second_factor)
        .layer(Extension(mailer))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state.clone());
    let router = if csp {
        router.layer(axum::middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut()
                    .insert(onrush_web::CspNonce(CSP_NONCE.to_string()));
                next.run(req).await
            },
        ))
    } else {
        router
    };
    Harness {
        state,
        router,
        mailbox,
        _guard: guard,
    }
}

pub async fn harness() -> Harness {
    harness_with(AuthConfig::default()).await
}
