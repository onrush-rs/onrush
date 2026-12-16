//! ADR 0003, slice 1: the token flows as library actions (`reset_password`, `confirm_email`).
//!
//! The user below declares the two actions and keeps no controller, as the ADR says a test app
//! does. The cases run on SQLite, and the `#[ignore]` gate runs them on PostgreSQL (CI's `postgres`
//! job: `TEST_DATABASE_URL`, `-- --ignored`):
//!
//! * N concurrent resets with one token give exactly one success, and the version goes up by one;
//! * a used, a replaced and an expired token give the same reply;
//! * no secret is in a `Debug` print, a change notice, a `422` or a `tracing` event;
//! * the hash is made **before** the transaction (a pool of one connection proves it).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use onrush_auth::actions as auth;
use onrush_auth::{AuthUser, ConfirmableUser, PasswordWork, input, tokens};
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, Actions, Actor, ChangeNotice, ChangeSink, Changeset, Error, PoolOptions,
    PrepareContext, Repo, Resource, Result, actions, toasty,
};

const TTL: Duration = Duration::from_secs(60);
const GOOD: &str = "correct horse battery";

#[derive(Clone, toasty::Model, Resource)]
#[table = "s1_action_users"]
struct ActUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    confirmed_at: Option<i64>,
    #[rush(private)]
    password_reset_token_digest: Option<String>,
    #[rush(private)]
    password_reset_sent_at: Option<i64>,
    #[rush(private)]
    auth_version: Option<i64>,
}

impl AuthUser for ActUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

impl ConfirmableUser for ActUser {
    fn confirmed_at(&self) -> Option<i64> {
        self.confirmed_at
    }
}

#[actions]
impl ActUser {
    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(
        &self,
        input: &input::ResetPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, TTL).await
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
}

/// The same actions on a user with a pool of one connection. `prepare` reads the database first
/// (that read waits for the only connection if a transaction already holds it), then hashes.
#[derive(Clone, toasty::Model, Resource)]
#[table = "s1_pool_users"]
struct PoolUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    password_reset_token_digest: Option<String>,
    #[rush(private)]
    password_reset_sent_at: Option<i64>,
    #[rush(private)]
    auth_version: Option<i64>,
}

impl AuthUser for PoolUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

async fn read_then_hash(ctx: &PrepareContext<'_>) -> Result<auth::NewPasswordHash> {
    ctx.repo().count::<PoolUser>().await?;
    auth::hash_new_password(ctx).await
}

async fn read_then_hash_busy(ctx: &PrepareContext<'_>) -> Result<auth::NewPasswordHash> {
    ctx.repo().count::<PoolUser>().await?;
    auth::hash_new_password_using(ctx, &PasswordWork::closed()).await
}

#[actions]
impl PoolUser {
    /// The reset, with a real hash.
    #[action(edges(none), prepare = read_then_hash)]
    async fn reset_password(
        &self,
        input: &input::ResetPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, TTL).await
    }

    /// The reset, with a password pool that refuses every job.
    #[action(edges(none), prepare = read_then_hash_busy)]
    async fn reset_busy(
        &self,
        input: &input::ResetPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, TTL).await
    }
}

fn email() -> String {
    format!("reset-{}@example.test", Uuid::new_v4())
}

async fn connect(url: &str, pool: Option<PoolOptions>) -> Repo {
    let mut builder = Repo::builder().register::<ActUser>().register::<PoolUser>();
    if let Some(pool) = pool {
        builder = builder.pool(pool);
    }
    let repo = builder.connect(url).await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn user_with_token(repo: &Repo, token: &str, sent_at: i64, version: Option<i64>) -> ActUser {
    let mut cs = Changeset::new()
        .put(ActUser::EMAIL, email())
        .put(ActUser::PASSWORD_HASH, "old-hash")
        .put(ActUser::PASSWORD_RESET_TOKEN_DIGEST, tokens::digest(token))
        .put(ActUser::PASSWORD_RESET_SENT_AT, sent_at);
    if let Some(v) = version {
        cs = cs.put(ActUser::AUTH_VERSION, v);
    }
    repo.create_with::<ActUser>(cs).await.unwrap()
}

async fn set_token(repo: &Repo, id: Uuid, token: &str, sent_at: i64) {
    repo.update_with::<ActUser>(
        id,
        Changeset::new()
            .put(ActUser::PASSWORD_RESET_TOKEN_DIGEST, tokens::digest(token))
            .put(ActUser::PASSWORD_RESET_SENT_AT, sent_at),
    )
    .await
    .unwrap();
}

async fn stored(repo: &Repo, id: Uuid) -> ActUser {
    repo.fetch::<ActUser>(id).await.unwrap().unwrap()
}

fn params(token: &str, password: &str) -> std::collections::BTreeMap<String, String> {
    [("token", token), ("password", password)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Run the declared action by name, as the router does after its gate, and keep the error.
async fn run_raw(repo: &Repo, id: Uuid, token: &str, password: &str) -> Result<ActUser> {
    repo.run_with_args(ActUser::ACTION_RESET_PASSWORD, id, &params(token, password))
        .await
}

// ---- the race ----

async fn race(url: &str) {
    let repo = connect(url, None).await;
    let user = user_with_token(&repo, "token", tokens::now_secs(), Some(40)).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut calls = Vec::new();
    for n in 0..8 {
        let (repo, barrier, id) = (repo.clone(), barrier.clone(), user.id);
        calls.push(tokio::spawn(async move {
            barrier.wait().await;
            let password = format!("password-number-{n}");
            let out = auth::run_reset_password::<ActUser>(&repo, id, "token", &password)
                .await
                .unwrap();
            (n, out)
        }));
    }
    let mut wins = Vec::new();
    for call in calls {
        let (n, out) = call.await.unwrap();
        if let Some(version) = out {
            wins.push((n, version));
        }
    }
    assert_eq!(wins.len(), 1, "exactly one claimant wins: {wins:?}");
    let (winner, version) = wins[0];
    assert_eq!(version, 41);
    let row = stored(&repo, user.id).await;
    assert_eq!(row.auth_version, Some(41));
    assert!(onrush_auth::verify_password(
        &format!("password-number-{winner}"),
        &row.password_hash
    ));
    assert!(row.password_reset_token_digest.is_none());
    assert!(row.password_reset_sent_at.is_none());
    repo.purge::<ActUser>(user.id).await.unwrap();
}

// ---- one reply, a version that only goes up ----

async fn uniform_and_monotonic(url: &str) {
    let repo = connect(url, None).await;
    let user = user_with_token(&repo, "token", tokens::now_secs(), None).await;

    // A used token: the first reset clears the digest. A NULL version reads as 0 and goes to 1.
    let done = run_raw(&repo, user.id, "token", GOOD).await.unwrap();
    assert_eq!(done.auth_version, Some(1));
    let used = run_raw(&repo, user.id, "token", GOOD).await.unwrap_err();

    // A replaced token: a newer link took the slot.
    set_token(&repo, user.id, "newer", tokens::now_secs()).await;
    let replaced = run_raw(&repo, user.id, "token", GOOD).await.unwrap_err();

    // An expired token: the server clock says the link is older than the window.
    set_token(&repo, user.id, "token", tokens::now_secs() - 120).await;
    let expired = run_raw(&repo, user.id, "token", GOOD).await.unwrap_err();

    // A token that never existed, and a sent-at in the future.
    set_token(&repo, user.id, "token", tokens::now_secs() + 3600).await;
    let future = run_raw(&repo, user.id, "token", GOOD).await.unwrap_err();
    let unknown = run_raw(&repo, user.id, "never-issued", GOOD)
        .await
        .unwrap_err();

    let shown = |e: &Error| (e.status_code(), format!("{e}"), format!("{e:?}"));
    for refused in [&replaced, &expired, &future, &unknown] {
        assert!(auth::is_invalid_token(refused), "{refused:?}");
        assert_eq!(shown(refused), shown(&used));
    }
    assert_eq!(used.status_code(), 422);
    // Through the Rust entry point all of them are one `None`, a missing user too.
    for token in ["token", "newer", "never-issued"] {
        let out = auth::run_reset_password::<ActUser>(&repo, user.id, token, GOOD).await;
        assert_eq!(out.unwrap(), None, "{token}");
    }
    let ghost = auth::run_reset_password::<ActUser>(&repo, Uuid::new_v4(), "token", GOOD).await;
    assert_eq!(ghost.unwrap(), None);
    // The refusals changed nothing.
    let row = stored(&repo, user.id).await;
    assert_eq!(row.auth_version, Some(1));
    assert!(onrush_auth::verify_password(GOOD, &row.password_hash));

    // The version goes up by exactly one for each success, and never down.
    let mut last = 1;
    for round in 0..3 {
        let token = format!("round-{round}");
        set_token(&repo, user.id, &token, tokens::now_secs()).await;
        let version = auth::run_reset_password::<ActUser>(&repo, user.id, &token, GOOD)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version, last + 1);
        last = version;
    }
    repo.purge::<ActUser>(user.id).await.unwrap();
}

// ---- hashing before the transaction ----

fn one_connection() -> PoolOptions {
    PoolOptions {
        max_size: Some(1),
        wait_timeout: Some(Duration::from_millis(400)),
        create_timeout: None,
    }
}

async fn hash_before_the_transaction(url: &str) {
    let repo = connect(url, Some(one_connection())).await;
    let user = repo
        .create_with::<PoolUser>(
            Changeset::new()
                .put(PoolUser::EMAIL, email())
                .put(PoolUser::PASSWORD_HASH, "old-hash")
                .put(
                    PoolUser::PASSWORD_RESET_TOKEN_DIGEST,
                    tokens::digest("token"),
                )
                .put(PoolUser::PASSWORD_RESET_SENT_AT, tokens::now_secs())
                .put(PoolUser::AUTH_VERSION, 3i64),
        )
        .await
        .unwrap();
    // A password pool that refuses: `prepare` fails with a 503 before any transaction opens, so
    // the one connection is free and the row is untouched.
    let busy = repo
        .run_with_args(PoolUser::ACTION_RESET_BUSY, user.id, &params("token", GOOD))
        .await
        .unwrap_err();
    assert_eq!(busy.status_code(), 503, "{busy}");
    let row = repo.fetch::<PoolUser>(user.id).await.unwrap().unwrap();
    assert_eq!(row.auth_version, Some(3));
    assert_eq!(row.password_hash, "old-hash");
    // With one connection: the read in `prepare` would wait for the connection that an open
    // transaction holds, and fail after the short pool wait. The reset succeeds, so `prepare`
    // (the read and the Argon2 hash) ran outside the transaction, and the failed call kept the
    // token alive.
    let done = repo
        .run_with_args(
            PoolUser::ACTION_RESET_PASSWORD,
            user.id,
            &params("token", GOOD),
        )
        .await
        .unwrap();
    assert_eq!(done.auth_version, Some(4));
    assert!(onrush_auth::verify_password(GOOD, &done.password_hash));
    repo.purge::<PoolUser>(user.id).await.unwrap();
}

// ---- the lanes ----

/// The tests of this file run one at a time. Two reasons: on a fresh PostgreSQL database two
/// concurrent `sync_schema` race on `CREATE TABLE` and the loser fails, and the log capture
/// below misses events while another thread registers `tracing` callsites with no subscriber.
async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    static TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    TESTS.lock().await
}

async fn sqlite_url(name: &str) -> (String, std::path::PathBuf) {
    let dir = onrush_test::unique_temp_dir(name);
    std::fs::create_dir_all(&dir).unwrap();
    (format!("sqlite:{}", dir.join("t.db").display()), dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_reset_has_exactly_one_claimant() {
    let _serial = serial().await;
    let (url, dir) = sqlite_url("reset-action-race").await;
    race(&url).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sqlite_replies_are_uniform_and_the_version_only_goes_up() {
    let _serial = serial().await;
    let (url, dir) = sqlite_url("reset-action-uniform").await;
    uniform_and_monotonic(&url).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sqlite_hash_runs_before_the_transaction() {
    let _serial = serial().await;
    hash_before_the_transaction("sqlite::memory:").await;
}

fn postgres_url() -> String {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is required for this release gate");
    assert!(
        url.starts_with("postgres://") || url.starts_with("postgresql://"),
        "the PostgreSQL release gate requires a PostgreSQL URL"
    );
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_reset_has_exactly_one_claimant() {
    let _serial = serial().await;
    let url = postgres_url();
    race(&url).await;
}

#[tokio::test]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_replies_are_uniform_and_the_version_only_goes_up() {
    let _serial = serial().await;
    uniform_and_monotonic(&postgres_url()).await;
}

#[tokio::test]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_hash_runs_before_the_transaction() {
    let _serial = serial().await;
    hash_before_the_transaction(&postgres_url()).await;
}

// ---- no secret anywhere ----

#[derive(Default, Clone)]
struct Notices(Arc<Mutex<Vec<ChangeNotice>>>);

impl ChangeSink for Notices {
    fn publish(&self, batch: &[ChangeNotice]) {
        self.0.lock().unwrap().extend(batch.iter().cloned());
    }
}

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

#[tokio::test]
async fn no_secret_reaches_a_notice_an_error_a_debug_print_or_a_log() {
    let _serial = serial().await;
    use tracing_subscriber::util::SubscriberInitExt;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        // DEBUG, as an app runs it. At TRACE the `toasty` crate prints every row that it reads,
        // password hash included; that is Toasty's log, not onrush's, and it stays off by default.
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .finish()
        .set_default();
    let repo = connect("sqlite::memory:", None).await;
    let notices = Notices::default();
    repo.add_change_sink(Arc::new(notices.clone()));
    let token = "tok-SECRET-0123456789abcdef";
    let password = "pw-SECRET-0123456789abcdef";
    let user = user_with_token(&repo, token, tokens::now_secs(), Some(1)).await;
    notices.0.lock().unwrap().clear();

    let mut seen = Vec::new();
    // A short password: a 422 keyed `password`, with no value in it.
    let short = run_raw(&repo, user.id, token, "short").await.unwrap_err();
    assert_eq!(short.status_code(), 422);
    seen.push(format!("{short} {short:?}"));
    // A refused token.
    let refused = run_raw(&repo, user.id, "wrong-SECRET-token", password)
        .await
        .unwrap_err();
    seen.push(format!("{refused} {refused:?}"));
    // The success.
    let done = run_raw(&repo, user.id, token, password).await.unwrap();
    seen.push(format!("{done:?}"));
    let hash = stored(&repo, user.id).await.password_hash;
    // The input and the call: `Debug` of both prints keys only.
    let call = onrush_orm::ActionCall::<Uuid>::new()
        .id(user.id)
        .params(params(token, password));
    seen.push(format!("{call:?}"));

    let published = notices.0.lock().unwrap().clone();
    assert_eq!(published.len(), 1, "one write, one notice: {published:?}");
    let notice = &published[0];
    assert_eq!(notice.action.as_deref(), Some("reset_password"));
    for private in [
        "password_hash",
        "password_reset_token_digest",
        "password_reset_sent_at",
        "auth_version",
        "confirmed_at",
    ] {
        assert!(
            !notice.fields.iter().any(|f| f == private),
            "{private} in the notice: {notice:?}"
        );
    }
    seen.push(format!("{notice:?}"));
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        captured.contains("toasty"),
        "the capture saw nothing: {captured}"
    );
    seen.push(captured);

    for text in &seen {
        for secret in [token, password, "wrong-SECRET-token", hash.as_str()] {
            assert!(!text.contains(secret), "`{secret}` leaked into: {text}");
        }
    }
    assert!(!format!("{:?}", stored(&repo, user.id).await).contains(&hash));
}

// ---- who may run it ----

#[tokio::test]
async fn the_actions_are_rust_only_and_refuse_every_actor_but_system() {
    let _serial = serial().await;
    let repo = connect("sqlite::memory:", None).await;
    let user = user_with_token(&repo, "token", tokens::now_secs(), Some(1)).await;
    for name in [auth::RESET_PASSWORD, auth::CONFIRM_EMAIL] {
        let spec = ActUser::__typed_specs()
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        assert!(!spec.projected(), "{name} must be `edges(none)`");
        assert_eq!(
            spec.secret_inputs().len(),
            if name == "reset_password" { 2 } else { 1 }
        );
    }
    // `User` is not actor-aware: a user actor cannot run the action at all (403).
    let err = repo
        .as_actor(Actor::user(user.id))
        .run_with_args(
            ActUser::ACTION_RESET_PASSWORD,
            user.id,
            &params("token", GOOD),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert_eq!(stored(&repo, user.id).await.auth_version, Some(1));
}

// ---- confirm_email ----

#[tokio::test]
async fn confirm_email_is_a_latch() {
    let _serial = serial().await;
    let repo = connect("sqlite::memory:", None).await;
    let user = user_with_token(&repo, "token", tokens::now_secs(), Some(1)).await;
    assert!(!user.is_confirmed());
    let first = auth::run_confirm_email::<ActUser>(&repo, user.id, "any")
        .await
        .unwrap()
        .unwrap();
    let at = first.confirmed_at.expect("confirmed");
    // A second call is a no-op: the first time stays.
    repo.update_with::<ActUser>(
        user.id,
        Changeset::new().put(ActUser::CONFIRMED_AT, at - 500),
    )
    .await
    .unwrap();
    let second = auth::run_confirm_email::<ActUser>(&repo, user.id, "any")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.confirmed_at, Some(at - 500));
    // The reset columns and the version do not move.
    let row = stored(&repo, user.id).await;
    assert_eq!(row.auth_version, Some(1));
    assert!(row.password_reset_token_digest.is_some());
    // A missing user: one `None`.
    let ghost = auth::run_confirm_email::<ActUser>(&repo, Uuid::new_v4(), "any").await;
    assert!(ghost.unwrap().is_none());
    // A call with no token is a 422 from the input struct.
    let err = repo
        .run_with_args(
            ActUser::ACTION_CONFIRM_EMAIL,
            user.id,
            &std::collections::BTreeMap::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
}
