//! Invitations (ADR 0031): the registration modes, the invite action behind a role policy, the
//! mailed link, and the accept that creates the account.
//!
//! The app of this file has a uuid user with a `role`, an invite model, and a manager rule on the
//! `invite` action. It mounts the real router in the real browser pipeline.
#![allow(dead_code)]

use std::time::Duration;

use axum::Router;
use axum::extract::Extension;
use axum::middleware::from_fn_with_state;
use axum::response::Html;
use axum::routing::get;
use onrush_auth::actions as auth;
use onrush_auth::router::{AuthConfig, Registration, routes_with};
use onrush_auth::{
    AuthUser, ConfirmableUser, CurrentUser, InviteRecord, RateLimiter, input, invite_routes_with,
    send_invite, tokens,
};
use onrush_core::{Actor, Claims, Config};
use onrush_mailer::{Email, Mailer, MemoryAdapter};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Access, ActionContext, Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_test::TestClient;
use onrush_view::form::Form;
use onrush_web::middleware::browser_pipeline;
use onrush_web::{AppState, Session};

#[derive(Clone, toasty::Model, Resource)]
#[table = "invite_users"]
pub struct IUser {
    #[key]
    #[auto]
    pub id: Uuid,
    #[unique]
    #[rush(required, email)]
    pub email: String,
    #[rush(readonly)]
    pub role: String,
    #[rush(private)]
    pub password_hash: String,
    #[rush(private)]
    pub confirmed_at: Option<i64>,
    #[rush(private)]
    pub auth_version: Option<i64>,
}

impl AuthUser for IUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

impl ConfirmableUser for IUser {
    fn confirmed_at(&self) -> Option<i64> {
        self.confirmed_at
    }
}

#[actions]
impl IUser {
    /// Create an account.
    #[action(edges(none), args(IUser::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        auth::register(ctx)
    }

    /// Create an account from an invitation.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn accept_invite(
        input: &input::AcceptInvite,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::accept_invite::<IInvite>(ctx).await
    }
}

/// An invitation to create an account.
#[derive(Clone, toasty::Model, Resource)]
#[table = "invites"]
#[rush(operations(list, show))]
pub struct IInvite {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, email)]
    pub email: String,
    /// The role of the new account.
    #[rush(required, one_of = ["cashier", "manager"])]
    pub role: String,
    /// The branch of the new account (optional).
    #[rush(choices = open_branches)]
    #[index]
    pub branch_id: Option<Uuid>,
    #[belongs_to(key = branch_id, references = id)]
    pub branch: onrush_orm::BelongsTo<Option<IBranch>>,
    /// A note for the managers (a read rule: only a manager reads it).
    #[rush(read_if = reads_notes)]
    pub note: Option<String>,
    #[rush(actor)]
    pub invited_by: Uuid,
    #[rush(readonly)]
    pub expires_at: i64,
    #[rush(readonly)]
    pub accepted_at: Option<i64>,
    #[rush(readonly)]
    pub revoked_at: Option<i64>,
    #[rush(private)]
    pub token_digest: Option<String>,
}

/// A branch that a user owns (actor-aware: a user reads only their own).
#[derive(Clone, toasty::Model, Resource)]
#[table = "invite_branches"]
pub struct IBranch {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, label)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: Uuid,
}

/// Only a manager reads the note of an invitation.
fn reads_notes(actor: &Actor) -> bool {
    actor.has_role("manager")
}

/// The picker leaves out a branch named "Closed" (presentation only).
fn open_branches(_actor: &Actor) -> onrush_orm::Filter<IBranch> {
    IBranch::NAME.ne("Closed")
}

impl InviteRecord for IInvite {
    type User = IUser;
    fn email(&self) -> &str {
        &self.email
    }
    fn expires_at(&self) -> i64 {
        self.expires_at
    }
    fn accepted_at(&self) -> Option<i64> {
        self.accepted_at
    }
    fn revoked_at(&self) -> Option<i64> {
        self.revoked_at
    }
    fn token_digest(&self) -> Option<&str> {
        self.token_digest.as_deref()
    }
    fn grant(&self, user: Changeset<IUser>) -> Changeset<IUser> {
        user.put(IUser::ROLE, self.role.clone())
    }
}

#[actions]
impl IInvite {
    /// Invite a person.
    #[action(
        edges(none),
        args(IInvite::EMAIL, IInvite::ROLE, IInvite::BRANCH_ID, IInvite::NOTE)
    )]
    async fn invite(ctx: &ActionContext) -> Result<Changeset<Self>> {
        auth::invite(ctx, auth::INVITE_TTL)
    }

    /// Withdraw an invitation.
    #[action]
    async fn revoke(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        auth::revoke_invite(self, ctx)
    }

    /// Only a manager invites.
    #[policy(action = invite)]
    fn may_invite(actor: &Actor) -> Access {
        if actor.has_role("manager") || actor.has_role("owner") {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    /// A manager grants `cashier`. Only an owner grants `manager`.
    #[policy(create)]
    fn may_grant(actor: &Actor, invite: &IInvite) -> Access {
        if invite.role == "cashier" || actor.has_role("owner") {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    /// A manager sees every invitation and withdraws any of them.
    #[policy(read)]
    fn managers_read(actor: &Actor) -> onrush_orm::Filter<IInvite> {
        if actor.has_role("manager") {
            onrush_orm::Filter::always()
        } else {
            onrush_orm::Filter::never()
        }
    }

    /// A manager withdraws any invitation.
    #[policy(action = revoke)]
    fn managers_revoke(actor: &Actor, _invite: &IInvite) -> Access {
        if actor.has_role("manager") {
            Access::allow()
        } else {
            Access::deny()
        }
    }
}

async fn dashboard(CurrentUser(user): CurrentUser<IUser>) -> String {
    format!("Signed in as {} ({})", user.email, user.role)
}

struct Harness {
    state: AppState,
    router: Router,
    mailbox: MemoryAdapter,
    config: AuthConfig,
    /// Held on a shared PostgreSQL database, so the tests run one at a time.
    _guard: Option<tokio::sync::MutexGuard<'static, ()>>,
}

/// Serializes the tests when they share one PostgreSQL database (`TEST_DATABASE_URL`).
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The repo of one test: in-memory SQLite, or the `TEST_DATABASE_URL` database (the `postgres`
/// job of CI runs the tests there, one at a time). On PostgreSQL the tables are dropped and made
/// afresh.
async fn connect() -> (Repo, Option<tokio::sync::MutexGuard<'static, ()>>) {
    fn builder() -> onrush_orm::RepoBuilder {
        Repo::builder()
            .register::<IUser>()
            .register::<IInvite>()
            .register::<IBranch>()
            .claims_from::<IUser>(|u| Claims::roles(u.role.split_whitespace()))
    }
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    if let Some(url) = url {
        let guard = LOCK.lock().await;
        match builder().connect(&url).await {
            Ok(repo) => {
                let mut conn = repo.db().connection().await.unwrap();
                for table in ["invites", "invite_branches", "invite_users"] {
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

impl Harness {
    fn client(&self) -> TestClient {
        TestClient::from_final(self.router.clone(), self.state.clone())
    }

    /// A browser signed in as a new user with `role`.
    async fn user_with_role(&self, email: &str, role: &str) -> (TestClient, IUser) {
        let client = self.client();
        let user = client
            .log_in_new(
                Changeset::<IUser>::new()
                    .put(IUser::EMAIL, email)
                    .put(IUser::ROLE, role)
                    .put(IUser::PASSWORD_HASH, "unused"),
            )
            .await;
        (client, user)
    }
}

async fn harness(config: AuthConfig) -> Harness {
    let (repo, guard) = connect().await;
    let mailbox = MemoryAdapter::new();
    let mailer = Mailer::new(mailbox.clone()).with_default_from(("Test", "test@example.com"));
    // Managed, so `send_invite` (code, no request) mails through it. The router also has it as
    // an `Extension` below.
    let state = AppState::new(&Config::for_test(), repo, PubSub::new()).manage(mailer.clone());
    let router = Router::new()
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
        .merge(routes_with::<IUser>(config.clone()))
        .merge(invite_routes_with::<IUser, IInvite>(config.clone()))
        .layer(Extension(mailer))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state.clone());
    Harness {
        state,
        router,
        mailbox,
        config,
        _guard: guard,
    }
}

async fn invite_only() -> Harness {
    harness(AuthConfig::new().registration(Registration::InviteOnly)).await
}

const GUEST: &str = "guest@example.com";
const PASSWORD: &str = "correct horse battery";

fn mail_to(mailbox: &MemoryAdapter, address: &str) -> Option<Email> {
    mailbox
        .delivered()
        .into_iter()
        .rev()
        .find(|m| m.to.iter().any(|t| t.address == address))
}

/// The `/invite/{token}` link in the mail to `address`.
fn invite_link(mailbox: &MemoryAdapter, address: &str) -> String {
    let mail = mail_to(mailbox, address).expect("an invitation mail");
    let body = mail.text_body.as_deref().expect("a text body");
    let start = body.find("/invite/").expect("the link");
    let rest = &body[start..];
    rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())].to_string()
}

/// The manager sends an invitation through the page, and the mail arrives.
async fn send(h: &Harness, manager: &TestClient, email: &str, role: &str) -> String {
    manager
        .post_form("/invite", &[("email", email), ("role", role)])
        .await
        .assert_redirect("/invite");
    invite_link(&h.mailbox, email)
}

async fn invite_row(state: &AppState, email: &str) -> IInvite {
    state
        .repo()
        .query::<IInvite>()
        .filter(onrush_orm::FieldRef::<IInvite, String>::new("email").eq(email))
        .first()
        .await
        .unwrap()
        .expect("the invitation row")
}

async fn user_count(state: &AppState) -> u64 {
    state.repo().count::<IUser>().await.unwrap()
}

// ---- the registration modes ----

#[tokio::test]
async fn open_registration_has_the_register_page_and_the_login_link() {
    let h = harness(AuthConfig::new()).await;
    let client = h.client();
    client.get("/register").await.assert_ok();
    client
        .get("/login")
        .await
        .assert_ok()
        .assert_text_contains("/register");
    client
        .post_form("/register", &[("email", GUEST), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn closed_registration_has_no_register_route_and_no_login_link() {
    let h = harness(AuthConfig::new().registration(Registration::Closed)).await;
    let client = h.client();
    client.get("/register").await.assert_status(404);
    client
        .post_form("/register", &[("email", GUEST), ("password", PASSWORD)])
        .await
        .assert_status(404);
    let login = client.get("/login").await;
    login.assert_ok();
    assert!(!login.text().contains("/register"), "{}", login.text());
    assert_eq!(user_count(&h.state).await, 0);
}

#[tokio::test]
async fn invite_only_registration_has_no_register_route_and_no_login_link() {
    let h = invite_only().await;
    let client = h.client();
    client.get("/register").await.assert_status(404);
    client
        .post_form("/register", &[("email", GUEST), ("password", PASSWORD)])
        .await
        .assert_status(404);
    let login = client.get("/login").await;
    assert!(!login.text().contains("/register"), "{}", login.text());
    assert_eq!(user_count(&h.state).await, 0);
}

// ---- who may invite ----

#[tokio::test]
async fn a_manager_invites_and_the_link_is_mailed() {
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    manager
        .get("/invite")
        .await
        .assert_ok()
        .assert_text_contains("Send invitation");
    let done = manager
        .post_form("/invite", &[("email", GUEST), ("role", "cashier")])
        .await;
    done.assert_redirect("/invite");
    manager
        .follow_redirect(&done)
        .await
        .assert_text_contains("Invitation sent to guest@example.com");

    let row = invite_row(&h.state, GUEST).await;
    assert_eq!(row.role, "cashier");
    assert_eq!(row.invited_by, boss.id, "the server stamps the sender");
    assert!(row.accepted_at.is_none() && row.revoked_at.is_none());
    assert!(row.expires_at > tokens::now_secs() + 6 * 24 * 3600);
    // Only the digest of the link is stored.
    let link = invite_link(&h.mailbox, GUEST);
    let token = link.strip_prefix("/invite/").unwrap();
    assert_eq!(
        row.token_digest.as_deref(),
        Some(tokens::digest(token).as_str())
    );
    let mail = mail_to(&h.mailbox, GUEST).unwrap();
    assert_eq!(mail.subject, "You are invited");
    assert!(mail.text_body.unwrap().contains("7 days"));
}

#[tokio::test]
async fn a_cashier_cannot_invite() {
    let h = invite_only().await;
    let (cashier, _) = h.user_with_role("till@example.com", "cashier").await;
    cashier.get("/invite").await.assert_status(403);
    cashier
        .post_form("/invite", &[("email", GUEST), ("role", "manager")])
        .await
        .assert_status(403);
    assert!(mail_to(&h.mailbox, GUEST).is_none());
    assert_eq!(h.state.repo().count::<IInvite>().await.unwrap(), 0);
}

/// The sender picks the role, so the create rule judges the new row: a manager cannot mint a
/// manager invitation. Only an owner can.
#[tokio::test]
async fn a_sender_cannot_grant_a_role_that_the_create_rule_refuses() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    manager
        .post_form("/invite", &[("email", GUEST), ("role", "manager")])
        .await
        .assert_status(403);
    assert!(mail_to(&h.mailbox, GUEST).is_none());
    assert_eq!(h.state.repo().count::<IInvite>().await.unwrap(), 0);

    let (owner, _) = h.user_with_role("owner@example.com", "owner").await;
    let link = send(&h, &owner, GUEST, "manager").await;
    let token = link.strip_prefix("/invite/").unwrap();
    h.client()
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    let user = h
        .state
        .repo()
        .find_by_column::<IUser>("email", GUEST)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.role, "manager");
}

/// The form posts to the `invite` action, which casts only its declared arguments. A posted
/// sender, expiry, use, withdrawal or digest changes nothing.
#[tokio::test]
async fn the_send_form_sets_only_the_declared_arguments() {
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    let stranger = Uuid::new_v4().to_string();
    manager
        .post_form(
            "/invite",
            &[
                ("email", GUEST),
                ("role", "cashier"),
                ("invited_by", stranger.as_str()),
                ("expires_at", "99999999999"),
                ("accepted_at", "1"),
                ("revoked_at", "1"),
                ("token_digest", "chosen"),
                ("id", stranger.as_str()),
            ],
        )
        .await
        .assert_redirect("/invite");
    let row = invite_row(&h.state, GUEST).await;
    assert_ne!(row.id.to_string(), stranger);
    assert_eq!(row.invited_by, boss.id);
    assert!(row.expires_at <= tokens::now_secs() + 7 * 24 * 3600);
    assert!(row.accepted_at.is_none() && row.revoked_at.is_none());
    let link = invite_link(&h.mailbox, GUEST);
    let token = link.strip_prefix("/invite/").unwrap();
    assert_eq!(
        row.token_digest.as_deref(),
        Some(tokens::digest(token).as_str())
    );
}

/// An invite model that an edge could edit after the send.
#[derive(Clone, toasty::Model, Resource)]
#[table = "open_invites"]
pub struct EditableInvite {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, email)]
    pub email: String,
    #[rush(actor)]
    pub invited_by: Uuid,
    #[rush(readonly)]
    pub expires_at: i64,
    #[rush(readonly)]
    pub accepted_at: Option<i64>,
    #[rush(readonly)]
    pub revoked_at: Option<i64>,
    #[rush(private)]
    pub token_digest: Option<String>,
}

impl InviteRecord for EditableInvite {
    type User = IUser;
    fn email(&self) -> &str {
        &self.email
    }
    fn expires_at(&self) -> i64 {
        self.expires_at
    }
    fn accepted_at(&self) -> Option<i64> {
        self.accepted_at
    }
    fn revoked_at(&self) -> Option<i64> {
        self.revoked_at
    }
    fn token_digest(&self) -> Option<&str> {
        self.token_digest.as_deref()
    }
}

/// A model with the default operations lets a sender edit a sent invitation (its email, its
/// role) on the derived pages, JSON or MCP. The mount refuses it.
#[test]
fn the_mount_refuses_an_invite_model_that_an_edge_can_edit() {
    let err =
        std::panic::catch_unwind(|| invite_routes_with::<IUser, EditableInvite>(AuthConfig::new()))
            .expect_err("the mount panics");
    let message = err.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(message.contains("operations(list, show)"), "{message}");
    assert!(message.contains("create` and `update"), "{message}");
}

#[tokio::test]
async fn an_anonymous_browser_goes_to_the_login_page() {
    let h = invite_only().await;
    let client = h.client();
    client.get("/invite").await.assert_redirect("/login");
    client
        .post_form("/invite", &[("email", GUEST), ("role", "cashier")])
        .await
        .assert_redirect("/login");
    assert_eq!(h.state.repo().count::<IInvite>().await.unwrap(), 0);
}

#[tokio::test]
async fn an_invalid_invitation_shows_the_form_again() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let resp = manager
        .post_form("/invite", &[("email", "not-an-email"), ("role", "wizard")])
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("not-an-email");
    assert!(h.mailbox.delivered().is_empty());
}

#[tokio::test]
async fn invitations_are_limited_for_each_sender() {
    let h = harness(
        AuthConfig::new()
            .registration(Registration::InviteOnly)
            .invite_limiter(RateLimiter::new(2, Duration::from_secs(3600))),
    )
    .await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    for n in 0..2 {
        send(&h, &manager, &format!("g{n}@example.com"), "cashier").await;
    }
    manager
        .post_form(
            "/invite",
            &[("email", "g9@example.com"), ("role", "cashier")],
        )
        .await
        .assert_status(429);
    assert!(mail_to(&h.mailbox, "g9@example.com").is_none());
}

// ---- the link ----

#[tokio::test]
async fn the_link_page_writes_nothing_and_the_accept_creates_the_account() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let before = user_count(&h.state).await;

    let guest = h.client();
    let page = guest.get(&link).await;
    page.assert_ok().assert_text_contains(GUEST);
    assert_eq!(page.header("referrer-policy"), Some("no-referrer"));
    // A scanner that fetches the page uses nothing up.
    guest.get(&link).await.assert_ok();
    assert_eq!(user_count(&h.state).await, before);
    assert!(invite_row(&h.state, GUEST).await.accepted_at.is_none());

    let token = link.strip_prefix("/invite/").unwrap();
    guest
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    let user = h
        .state
        .repo()
        .find_by_column::<IUser>("email", GUEST)
        .await
        .unwrap()
        .expect("the account exists");
    assert_eq!(user.role, "cashier", "the invitation grants the role");
    assert!(
        user.confirmed_at.is_some(),
        "the invitation proves the address"
    );
    assert!(invite_row(&h.state, GUEST).await.accepted_at.is_some());
    // The new user is signed in, and can sign in again with the password.
    guest
        .get("/dashboard")
        .await
        .assert_ok()
        .assert_text_contains("guest@example.com (cashier)");
    let again = h.client();
    again
        .post_form("/login", &[("email", GUEST), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn a_posted_email_cannot_change_the_invited_address() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap();
    let guest = h.client();
    guest
        .post_form(
            "/invite/accept",
            &[
                ("token", token),
                ("password", PASSWORD),
                ("email", "mallory@example.com"),
                ("role", "manager"),
            ],
        )
        .await
        .assert_redirect("/dashboard");
    assert!(
        h.state
            .repo()
            .find_by_column::<IUser>("email", "mallory@example.com")
            .await
            .unwrap()
            .is_none()
    );
    let user = h
        .state
        .repo()
        .find_by_column::<IUser>("email", GUEST)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.role, "cashier", "a posted role changes nothing");
}

#[tokio::test]
async fn a_link_works_once() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    h.client()
        .post_form(
            "/invite/accept",
            &[("token", &token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    let users = user_count(&h.state).await;

    let other = h.client();
    let page = other.get(&link).await;
    page.assert_status(410).assert_text_contains("already used");
    let replay = other
        .post_form(
            "/invite/accept",
            &[("token", &token), ("password", PASSWORD)],
        )
        .await;
    replay
        .assert_status(410)
        .assert_text_contains("already used");
    assert_eq!(user_count(&h.state).await, users, "no second account");
}

#[tokio::test]
async fn an_expired_invitation_is_a_clear_page_and_creates_nothing() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    // The server clock decides: age the row (the signed expiry has not passed).
    h.state
        .repo()
        .query::<IInvite>()
        .update_all_skipping_hook(Changeset::new().put(
            onrush_orm::FieldRef::<IInvite, i64>::new("expires_at"),
            tokens::now_secs() - 1,
        ))
        .await
        .unwrap();
    let guest = h.client();
    guest
        .get(&link)
        .await
        .assert_status(410)
        .assert_text_contains("expired");
    guest
        .post_form(
            "/invite/accept",
            &[("token", &token), ("password", PASSWORD)],
        )
        .await
        .assert_status(410)
        .assert_text_contains("expired");
    assert_eq!(user_count(&h.state).await, 1, "only the manager exists");
}

/// R7-13: the times on an invitation row come from the clock of the app, so a test moves them.
/// The signed link keeps the system clock (the expiry of the row decides first).
#[tokio::test]
async fn the_times_of_an_invitation_follow_the_clock_of_the_app() {
    const TWO_THOUSAND_THIRTY: i64 = 1_900_000_000;
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    h.state.clock().set(TWO_THOUSAND_THIRTY);
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    let row = invite_row(&h.state, GUEST).await;
    assert_eq!(row.expires_at, TWO_THOUSAND_THIRTY + 7 * 24 * 3600);

    // Just before the expiry the link works. One second later the row says expired,
    // although the system clock has not moved.
    h.state.clock().set(row.expires_at - 1);
    let guest = h.client();
    guest.get(&link).await.assert_ok();
    h.state.clock().set(row.expires_at);
    guest
        .get(&link)
        .await
        .assert_status(410)
        .assert_text_contains("expired");
    guest
        .post_form(
            "/invite/accept",
            &[("token", &token), ("password", PASSWORD)],
        )
        .await
        .assert_status(410);
    assert_eq!(user_count(&h.state).await, 1, "only the manager exists");

    // A second invitation: the accept and the revoke stamp the clock of the app.
    h.state.clock().set(TWO_THOUSAND_THIRTY + 100);
    let link = send(&h, &manager, "second@example.com", "cashier").await;
    let second = invite_row(&h.state, "second@example.com").await;
    let actor = manager.actor_of(boss.id).await;
    h.state
        .repo()
        .as_actor(actor)
        .run(IInvite::ACTION_REVOKE, second.id)
        .await
        .unwrap();
    assert_eq!(
        invite_row(&h.state, "second@example.com").await.revoked_at,
        Some(TWO_THOUSAND_THIRTY + 100)
    );
    h.state.clock().set(TWO_THOUSAND_THIRTY + 200);
    let third = send(&h, &manager, "third@example.com", "cashier").await;
    let token = third.strip_prefix("/invite/").unwrap();
    h.client()
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    let accepted = invite_row(&h.state, "third@example.com").await;
    assert_eq!(accepted.accepted_at, Some(TWO_THOUSAND_THIRTY + 200));
    let user = h
        .state
        .repo()
        .find_by_column::<IUser>("email", "third@example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.confirmed_at, Some(TWO_THOUSAND_THIRTY + 200));
    let _ = link;
}

/// The signed link gets the time that is left on the row, read by the clock of the app. A test
/// clock behind the system clock must not make a fresh invitation look expired at send time.
#[tokio::test]
async fn an_invitation_sent_with_the_clock_behind_the_system_clock_works() {
    const TWO_THOUSAND_TWENTY_THREE: i64 = 1_700_000_000;
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    h.state.clock().set(TWO_THOUSAND_TWENTY_THREE);
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    let guest = h.client();
    guest.get(&link).await.assert_ok();
    guest
        .post_form(
            "/invite/accept",
            &[("token", &token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    assert_eq!(
        invite_row(&h.state, GUEST).await.accepted_at,
        Some(TWO_THOUSAND_TWENTY_THREE)
    );
}

#[tokio::test]
async fn a_revoked_invitation_is_a_clear_page_and_creates_nothing() {
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    let row = invite_row(&h.state, GUEST).await;
    let actor = manager.actor_of(boss.id).await;
    h.state
        .repo()
        .as_actor(actor)
        .run(IInvite::ACTION_REVOKE, row.id)
        .await
        .unwrap();
    assert!(invite_row(&h.state, GUEST).await.revoked_at.is_some());
    let guest = h.client();
    guest
        .get(&link)
        .await
        .assert_status(410)
        .assert_text_contains("withdrawn");
    guest
        .post_form(
            "/invite/accept",
            &[("token", &token), ("password", PASSWORD)],
        )
        .await
        .assert_status(410);
    assert_eq!(user_count(&h.state).await, 1);
    // A second revoke changes nothing.
    h.state
        .repo()
        .as_actor(manager.actor_of(boss.id).await)
        .run(IInvite::ACTION_REVOKE, row.id)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_used_invitation_cannot_be_revoked() {
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap();
    h.client()
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    let row = invite_row(&h.state, GUEST).await;
    let err = h
        .state
        .repo()
        .as_actor(manager.actor_of(boss.id).await)
        .run(IInvite::ACTION_REVOKE, row.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert!(invite_row(&h.state, GUEST).await.revoked_at.is_none());
}

#[tokio::test]
async fn a_forged_or_foreign_token_is_not_found() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    send(&h, &manager, GUEST, "cashier").await;
    let guest = h.client();
    guest.get("/invite/not-a-token").await.assert_status(404);
    // A signed token of another purpose, for the real row id.
    let row = invite_row(&h.state, GUEST).await;
    let reset = tokens::issue(
        h.state.secret(),
        "iuser.password_reset",
        row.id,
        Duration::from_secs(600),
    );
    guest
        .get(&format!("/invite/{reset}"))
        .await
        .assert_status(404);
    guest
        .post_form(
            "/invite/accept",
            &[("token", &reset), ("password", PASSWORD)],
        )
        .await
        .assert_status(404);
    // A signed token of the right purpose that was never stored (no digest on the row).
    let unsent = tokens::issue(
        h.state.secret(),
        "iuser.invite",
        row.id,
        Duration::from_secs(600),
    );
    guest
        .get(&format!("/invite/{unsent}"))
        .await
        .assert_status(404);
    assert_eq!(user_count(&h.state).await, 1);
}

#[tokio::test]
async fn sending_again_replaces_the_link() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let first = send(&h, &manager, GUEST, "cashier").await;
    let row = invite_row(&h.state, GUEST).await;
    send_invite(&h.state, &h.config, &row).await.unwrap();
    let second = invite_link(&h.mailbox, GUEST);
    assert_ne!(first, second);
    let guest = h.client();
    guest.get(&first).await.assert_status(404);
    guest.get(&second).await.assert_ok();
}

#[tokio::test]
async fn a_taken_address_keeps_the_invitation_open() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    // The guest already has an account.
    h.state
        .repo()
        .create_with::<IUser>(
            Changeset::new()
                .put(IUser::EMAIL, GUEST)
                .put(IUser::PASSWORD_HASH, "unused"),
        )
        .await
        .unwrap();
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap();
    let guest = h.client();
    guest
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_status(422)
        .assert_text_contains("already exists");
    // The transaction rolled back: the invitation is not used up.
    assert!(invite_row(&h.state, GUEST).await.accepted_at.is_none());
}

#[tokio::test]
async fn a_short_password_shows_the_form_and_keeps_the_invitation_open() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap();
    let guest = h.client();
    guest
        .post_form("/invite/accept", &[("token", token), ("password", "short")])
        .await
        .assert_status(422)
        .assert_text_contains("at least");
    assert!(invite_row(&h.state, GUEST).await.accepted_at.is_none());
    guest
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
}

// ---- CSRF and limits ----

#[tokio::test]
async fn every_post_needs_a_csrf_token() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    let form = [("content-type", "application/x-www-form-urlencoded")];
    manager
        .request(
            "POST",
            "/invite",
            &form,
            "email=x%40y.z&role=cashier".to_string(),
        )
        .await
        .assert_status(403);
    let guest = h.client();
    guest
        .request(
            "POST",
            "/invite/accept",
            &form,
            format!("token={token}&password={PASSWORD}"),
        )
        .await
        .assert_status(403);
    assert!(mail_to(&h.mailbox, "x@y.z").is_none());
    assert_eq!(
        user_count(&h.state).await,
        1,
        "no account without a CSRF token"
    );
    assert!(invite_row(&h.state, GUEST).await.accepted_at.is_none());
}

#[tokio::test]
async fn accepts_are_limited_before_any_work() {
    let h = harness(
        AuthConfig::new()
            .registration(Registration::InviteOnly)
            .register_limiter(RateLimiter::new(2, Duration::from_secs(900))),
    )
    .await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap();
    let guest = h.client();
    for _ in 0..2 {
        guest
            .post_form("/invite/accept", &[("token", token), ("password", "short")])
            .await
            .assert_status(422);
    }
    guest
        .post_form(
            "/invite/accept",
            &[("token", token), ("password", PASSWORD)],
        )
        .await
        .assert_status(429);
    assert_eq!(user_count(&h.state).await, 1);
}

// ---- the ejectable templates ----

#[tokio::test]
async fn the_mail_and_the_pages_come_from_built_in_templates() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    send(&h, &manager, GUEST, "cashier").await;
    let mail = mail_to(&h.mailbox, GUEST).unwrap();
    let body = mail.text_body.unwrap();
    // The link is printed as it is (no HTML escape of `/`), and the span is in words.
    assert!(
        body.contains("http://localhost:4321/invite/") || body.contains("/invite/"),
        "{body}"
    );
    assert!(!body.contains("&#x2f;"), "{body}");
    assert!(body.contains("works once"), "{body}");
}

// ---- the action holds the line without the router ----

/// The router checks the link before it runs the action, but the action decides inside the
/// transaction on the locked row. Code that calls `run_accept_invite` has no router in front.
#[tokio::test]
async fn the_action_refuses_a_used_revoked_expired_or_unknown_invitation_by_itself() {
    use onrush_auth::actions::{is_invalid_token, run_accept_invite};
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    let token_of = |link: &str| link.strip_prefix("/invite/").unwrap().to_string();
    let repo = h.state.repo();

    // Used: the second accept of one token.
    let used = token_of(&send(&h, &manager, "used@example.com", "cashier").await);
    run_accept_invite::<IInvite>(repo, &used, PASSWORD)
        .await
        .unwrap();
    let err = run_accept_invite::<IInvite>(repo, &used, PASSWORD)
        .await
        .unwrap_err();
    assert!(is_invalid_token(&err), "{err:?}");

    // Revoked.
    let revoked = token_of(&send(&h, &manager, "revoked@example.com", "cashier").await);
    let row = invite_row(&h.state, "revoked@example.com").await;
    repo.as_actor(manager.actor_of(boss.id).await)
        .run(IInvite::ACTION_REVOKE, row.id)
        .await
        .unwrap();
    let err = run_accept_invite::<IInvite>(repo, &revoked, PASSWORD)
        .await
        .unwrap_err();
    assert!(is_invalid_token(&err), "{err:?}");

    // Expired by the server clock.
    let expired = token_of(&send(&h, &manager, "expired@example.com", "cashier").await);
    let row = invite_row(&h.state, "expired@example.com").await;
    repo.query::<IInvite>()
        .filter(onrush_orm::FieldRef::<IInvite, Uuid>::new("id").eq(row.id))
        .update_all_skipping_hook(Changeset::new().put(
            onrush_orm::FieldRef::<IInvite, i64>::new("expires_at"),
            tokens::now_secs() - 1,
        ))
        .await
        .unwrap();
    let err = run_accept_invite::<IInvite>(repo, &expired, PASSWORD)
        .await
        .unwrap_err();
    assert!(is_invalid_token(&err), "{err:?}");

    // A token that no row holds.
    let err = run_accept_invite::<IInvite>(repo, "nothing", PASSWORD)
        .await
        .unwrap_err();
    assert!(is_invalid_token(&err), "{err:?}");

    for email in ["revoked@example.com", "expired@example.com"] {
        assert!(
            repo.find_by_column::<IUser>("email", email)
                .await
                .unwrap()
                .is_none(),
            "{email} got an account"
        );
    }
}

#[tokio::test]
async fn two_accepts_of_one_link_at_once_make_one_account() {
    use onrush_auth::actions::run_accept_invite;
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let link = send(&h, &manager, GUEST, "cashier").await;
    let token = link.strip_prefix("/invite/").unwrap().to_string();
    let repo = h.state.repo();
    let (a, b) = tokio::join!(
        run_accept_invite::<IInvite>(repo, &token, PASSWORD),
        run_accept_invite::<IInvite>(repo, &token, PASSWORD),
    );
    assert_eq!(a.is_ok() as u8 + b.is_ok() as u8, 1, "{a:?} {b:?}");
    // The loser waited for the lock and found the invitation used. It did not get as far as the
    // insert (a taken email): the row decides, not the unique index of the user.
    let loser = a.err().or(b.err()).unwrap();
    assert!(onrush_auth::actions::is_invalid_token(&loser), "{loser:?}");
    assert_eq!(user_count(&h.state).await, 2, "the manager and one guest");
}

// ---- a foreign key column on the send form ----

async fn branch(state: &AppState, owner: Uuid, name: &str) -> IBranch {
    state
        .repo()
        .create_with(
            Changeset::<IBranch>::new()
                .put(IBranch::NAME, name)
                .put(IBranch::OWNER_ID, owner),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn the_send_form_picks_a_branch_among_the_rows_the_sender_reads() {
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    let (_, other) = h.user_with_role("other@example.com", "manager").await;
    branch(&h.state, boss.id, "Harbour").await;
    branch(&h.state, boss.id, "Closed").await;
    branch(&h.state, other.id, "Foreign").await;
    let page = manager.get("/invite").await;
    page.assert_ok();
    let html = page.text();
    assert!(html.contains("name=\"branch_id\""), "{html}");
    assert!(html.contains("Harbour"), "{html}");
    // `choices` narrows the picker, and a row of another owner is not readable.
    assert!(!html.contains("Closed"), "{html}");
    assert!(!html.contains("Foreign"), "{html}");
}

#[tokio::test]
async fn a_posted_branch_is_stored_and_a_foreign_branch_is_a_422() {
    let h = invite_only().await;
    let (manager, boss) = h.user_with_role("boss@example.com", "manager").await;
    let (_, other) = h.user_with_role("other@example.com", "manager").await;
    let mine = branch(&h.state, boss.id, "Harbour").await;
    let foreign = branch(&h.state, other.id, "Foreign").await;
    manager
        .post_form(
            "/invite",
            &[
                ("email", GUEST),
                ("role", "cashier"),
                ("branch_id", mine.id.to_string().as_str()),
            ],
        )
        .await
        .assert_redirect("/invite");
    assert_eq!(invite_row(&h.state, GUEST).await.branch_id, Some(mine.id));
    let refused = manager
        .post_form(
            "/invite",
            &[
                ("email", "second@example.com"),
                ("role", "cashier"),
                ("branch_id", foreign.id.to_string().as_str()),
            ],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains("is not a valid choice");
    // The page shows the picker again, with the readable rows only.
    refused.assert_text_contains("Harbour");
    assert!(mail_to(&h.mailbox, "second@example.com").is_none());
}

/// The form reads as the sender: a column with a read rule shows to a sender who may read it.
/// (Read as `Anonymous`, the form would leave it out.)
#[tokio::test]
async fn the_send_form_shows_a_read_rule_column_to_a_sender_who_may_read_it() {
    let h = invite_only().await;
    let (manager, _) = h.user_with_role("boss@example.com", "manager").await;
    let page = manager.get("/invite").await;
    page.assert_ok();
    assert!(page.text().contains("name=\"note\""), "{}", page.text());
    manager
        .post_form(
            "/invite",
            &[
                ("email", GUEST),
                ("role", "cashier"),
                ("note", "Starts Monday"),
            ],
        )
        .await
        .assert_redirect("/invite");
    assert_eq!(
        invite_row(&h.state, GUEST).await.note.as_deref(),
        Some("Starts Monday")
    );
}
