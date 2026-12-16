//! ADR 0003, slice 2: `register`, `change_password` and `revoke_sessions` as library actions.
//!
//! The users below declare the actions and keep no controller. The cases run on SQLite, and the
//! `#[ignore]` gate runs the concurrent ones on PostgreSQL (CI's `postgres` job:
//! `TEST_DATABASE_URL`, `-- --ignored`):
//!
//! * N concurrent sign-ups with one email give one user;
//! * two password changes with one current password give one winner (a `409` for the loser);
//! * a wrong current password is one `422` and writes nothing;
//! * another user and an anonymous caller get a `404` and write nothing;
//! * a row that breaks the app's `#[rush(validate)]` hook still changes its password;
//! * no secret is in a `Debug` print, a change notice, an error or a `tracing` event;
//! * the hash is made **before** the transaction (a pool of one connection proves it);
//! * parallel `revoke_sessions` runs never lose a bump.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use onrush_auth::actions as auth;
use onrush_auth::{AuthUser, PasswordWork, input, verify_password};
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, ActionRef, Actions, Actor, ChangeNotice, ChangeSink, Changeset, Error, FieldRef,
    PoolOptions, PrepareContext, Repo, Resource, Result, actions, toasty,
};

const GOOD: &str = "correct horse battery";
const NEXT: &str = "another horse battery staple";

fn user_rules<M>(cs: Changeset<M>) -> Changeset<M> {
    // A typical app rule: an email that ends in `.invalid` is refused.
    let email = FieldRef::<M, String>::new("email");
    let bad = cs.get(email).is_some_and(|e| e.ends_with(".invalid"));
    if bad {
        cs.add_error(email, "is not deliverable")
    } else {
        cs
    }
}

/// The same user, with and without an app hook. One macro, so both declare identical actions.
macro_rules! account_user {
    ($(#[$meta:meta])* $name:ident, $table:literal) => {
        #[derive(Clone, toasty::Model, Resource)]
        #[table = $table]
        $(#[$meta])*
        struct $name {
            #[key]
            #[auto]
            id: Uuid,
            #[unique]
            #[rush(required, email)]
            email: String,
            #[rush(private)]
            password_hash: String,
            #[rush(private)]
            auth_version: Option<i64>,
        }

        impl AuthUser for $name {
            fn password_hash(&self) -> &str {
                &self.password_hash
            }
            fn auth_version(&self) -> i64 {
                self.auth_version.unwrap_or(0)
            }
        }

        #[actions]
        impl $name {
            /// Create an account.
            #[action(edges(none), args($name::EMAIL), prepare = auth::hash_new_password)]
            async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
                let _ = input;
                auth::register(ctx)
            }

            /// Change the password of the signed-in user.
            #[action(edges(none), prepare = auth::verify_current_password::<$name>)]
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
    };
}

account_user!(AccUser, "s2_acc_users");
account_user!(
    #[rush(validate = user_rules)]
    HookUser,
    "s2_hook_users"
);

// ---- variants that pin where the work runs ----

/// A user whose extra actions use a password pool that refuses every job, a read before the
/// work (so a transaction that already held the only connection would starve it), and a
/// barrier between the verify and the write.
#[derive(Clone, toasty::Model, Resource)]
#[table = "s2_probe_users"]
struct ProbeUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required, email)]
    email: String,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
}

impl AuthUser for ProbeUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

async fn busy_hash(ctx: &PrepareContext<'_>) -> Result<auth::NewPasswordHash> {
    ctx.repo().count::<ProbeUser>().await?;
    auth::hash_new_password_using(ctx, &PasswordWork::closed()).await
}

async fn read_then_hash(ctx: &PrepareContext<'_>) -> Result<auth::NewPasswordHash> {
    ctx.repo().count::<ProbeUser>().await?;
    auth::hash_new_password(ctx).await
}

async fn busy_verify(ctx: &PrepareContext<'_>) -> Result<auth::ChangedPassword> {
    ctx.repo().count::<ProbeUser>().await?;
    auth::verify_current_password_using::<ProbeUser>(ctx, &PasswordWork::closed()).await
}

async fn read_then_verify(ctx: &PrepareContext<'_>) -> Result<auth::ChangedPassword> {
    ctx.repo().count::<ProbeUser>().await?;
    auth::verify_current_password::<ProbeUser>(ctx).await
}

fn race_barrier() -> &'static tokio::sync::Barrier {
    static BARRIER: OnceLock<tokio::sync::Barrier> = OnceLock::new();
    BARRIER.get_or_init(|| tokio::sync::Barrier::new(2))
}

/// Verify, then wait for the other caller: both verified the same stored hash before either
/// writes, so the one that locks second must lose with a `409`.
async fn verify_then_wait(ctx: &PrepareContext<'_>) -> Result<auth::ChangedPassword> {
    let out = auth::verify_current_password::<ProbeUser>(ctx).await?;
    race_barrier().wait().await;
    Ok(out)
}

#[actions]
impl ProbeUser {
    /// Sign-up with a password pool that refuses.
    #[action(edges(none), args(ProbeUser::EMAIL), prepare = busy_hash)]
    async fn register_busy(
        input: &input::NewPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::register(ctx)
    }

    /// Sign-up that reads before it hashes.
    #[action(edges(none), args(ProbeUser::EMAIL), prepare = read_then_hash)]
    async fn register_pooled(
        input: &input::NewPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::register(ctx)
    }

    /// Change with a password pool that refuses.
    #[action(edges(none), prepare = busy_verify)]
    async fn change_busy(
        &self,
        input: &input::ChangePassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::change_password(self, ctx)
    }

    /// Change that reads before it verifies.
    #[action(edges(none), prepare = read_then_verify)]
    async fn change_pooled(
        &self,
        input: &input::ChangePassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::change_password(self, ctx)
    }

    /// Change that waits for a second caller between the verify and the write.
    #[action(edges(none), prepare = verify_then_wait)]
    async fn change_raced(
        &self,
        input: &input::ChangePassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::change_password(self, ctx)
    }
}

// ---- helpers ----

/// A user with the reset columns, and a second unique column (`handle`). Its `register` puts the
/// same handle on every account, so a second sign-up with another email hits the `handle`
/// constraint, not the email one.
#[derive(Clone, toasty::Model, Resource)]
#[table = "s2_reset_users"]
struct ResetUser {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required, email)]
    email: String,
    #[unique]
    #[rush(readonly)]
    handle: Option<String>,
    #[rush(private)]
    password_hash: String,
    #[rush(private)]
    auth_version: Option<i64>,
    #[rush(private)]
    password_reset_token_digest: Option<String>,
    #[rush(private)]
    password_reset_sent_at: Option<i64>,
}

impl AuthUser for ResetUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

#[actions]
impl ResetUser {
    /// Create an account, always with one handle.
    #[action(edges(none), args(ResetUser::EMAIL), prepare = auth::hash_new_password)]
    async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = input;
        Ok(auth::register(ctx)?.put(Self::HANDLE, "the-one-handle"))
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
    #[action(edges(none), prepare = auth::verify_current_password::<ResetUser>)]
    async fn change_password(
        &self,
        input: &input::ChangePassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::change_password(self, ctx)
    }
}

fn email() -> String {
    format!("acct-{}@example.test", Uuid::new_v4())
}

async fn connect(url: &str, pool: Option<PoolOptions>) -> Repo {
    let mut builder = Repo::builder()
        .register::<AccUser>()
        .register::<HookUser>()
        .register::<ProbeUser>()
        .register::<ResetUser>();
    if let Some(pool) = pool {
        builder = builder.pool(pool);
    }
    let repo = builder.connect(url).await.unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn one_connection() -> PoolOptions {
    PoolOptions {
        max_size: Some(1),
        wait_timeout: Some(Duration::from_millis(400)),
        create_timeout: None,
    }
}

fn pw_params(current: &str, new: &str) -> BTreeMap<String, String> {
    [("current_password", current), ("password", new)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn signup_params(email: &str, password: &str) -> BTreeMap<String, String> {
    [("email", email), ("password", password)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A stored user with `password` and an optional version, made the way the router does.
async fn user<R>(repo: &Repo, password: &str, version: Option<i64>) -> R
where
    R: Resource + Actions,
{
    // `R` is generic, so the handles are built by hand (the column names are the contract).
    let mut cs = Changeset::new()
        .put(FieldRef::<R, String>::new("email"), email())
        .put(
            FieldRef::<R, String>::new("password_hash"),
            onrush_auth::hash_password(password).unwrap(),
        );
    if let Some(v) = version {
        cs = cs.put(FieldRef::<R, Option<i64>>::new("auth_version"), v);
    }
    repo.create_with::<R>(cs).await.unwrap()
}

async fn acc(repo: &Repo, password: &str, version: Option<i64>) -> AccUser {
    user::<AccUser>(repo, password, version).await
}

async fn stored<R: Resource>(repo: &Repo, id: R::Id) -> R {
    repo.fetch::<R>(id).await.unwrap().unwrap()
}

fn keyed(err: &Error, field: &str) -> bool {
    matches!(err, Error::Validation(errors) if errors.get(field).is_some())
}

// ---- register ----

async fn register_flow(url: &str) {
    let repo = connect(url, None).await;
    let mail = email();
    let made = auth::run_register::<AccUser>(&repo, &mail, GOOD)
        .await
        .unwrap();
    assert_eq!(made.email, mail);
    assert!(verify_password(GOOD, &made.password_hash));
    assert_ne!(made.password_hash, GOOD);
    // The same email again: one 422 keyed `email`, and still one row.
    let taken = auth::run_register::<AccUser>(&repo, &mail, NEXT)
        .await
        .unwrap_err();
    assert_eq!(taken.status_code(), 422, "{taken}");
    assert!(keyed(&taken, "email"), "{taken:?}");
    assert!(
        format!("{taken:?}").contains("already been taken"),
        "{taken:?}"
    );
    assert_eq!(count_email(&repo, &mail).await, 1);
    // The first password is still the one that works.
    assert!(verify_password(
        GOOD,
        &stored::<AccUser>(&repo, made.id).await.password_hash
    ));
    // A bad email and a short password: 422 keyed on the field, no row, no value in the error.
    let other = email();
    let short = auth::run_register::<AccUser>(&repo, &other, "tiny-SEC")
        .await
        .unwrap_err();
    assert!(keyed(&short, "password"), "{short:?}");
    assert!(!format!("{short} {short:?}").contains("tiny-SEC"));
    let bad_mail = auth::run_register::<AccUser>(&repo, "not-an-email", GOOD)
        .await
        .unwrap_err();
    assert!(keyed(&bad_mail, "email"), "{bad_mail:?}");
    assert_eq!(count_email(&repo, &other).await, 0);
    // The app's hook judges a new account (a create is not a library write on a stored row).
    let hooked = auth::run_register::<HookUser>(&repo, "someone@example.invalid", GOOD)
        .await
        .unwrap_err();
    assert!(keyed(&hooked, "email"), "{hooked:?}");
    let ok = auth::run_register::<HookUser>(&repo, &email(), GOOD)
        .await
        .unwrap();
    assert!(verify_password(GOOD, &ok.password_hash));
    // A user kind that declares no action: a loud 500.
    repo.purge::<AccUser>(made.id).await.unwrap();
}

async fn count_email(repo: &Repo, mail: &str) -> usize {
    let rows = repo.list::<AccUser>().await.unwrap();
    rows.iter().filter(|u| u.email == mail).count()
}

async fn register_race(url: &str) {
    let repo = connect(url, None).await;
    let mail = email();
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut calls = Vec::new();
    for n in 0..8 {
        let (repo, barrier, mail) = (repo.clone(), barrier.clone(), mail.clone());
        calls.push(tokio::spawn(async move {
            barrier.wait().await;
            let password = format!("password-number-{n}");
            (
                n,
                auth::run_register::<AccUser>(&repo, &mail, &password).await,
            )
        }));
    }
    let mut wins = Vec::new();
    for call in calls {
        let (n, out) = call.await.unwrap();
        match out {
            Ok(user) => wins.push((n, user)),
            Err(e) => {
                assert_eq!(e.status_code(), 422, "{e}");
                assert!(keyed(&e, "email"), "{e:?}");
            }
        }
    }
    assert_eq!(wins.len(), 1, "exactly one sign-up wins");
    let (n, winner) = &wins[0];
    assert_eq!(count_email(&repo, &mail).await, 1);
    assert!(verify_password(
        &format!("password-number-{n}"),
        &winner.password_hash
    ));
    repo.purge::<AccUser>(winner.id).await.unwrap();
}

// ---- change_password ----

async fn change_flow(url: &str) {
    let repo = connect(url, None).await;
    let me = acc(&repo, GOOD, Some(4)).await;
    let other = acc(&repo, "somebody else entirely", Some(9)).await;
    let before = (
        stored::<AccUser>(&repo, me.id).await.password_hash,
        stored::<AccUser>(&repo, other.id).await.password_hash,
    );
    let actor = Actor::user(me.id);

    // A wrong current password: one 422 keyed `current_password`, no write, no value.
    let wrong =
        auth::run_change_password::<AccUser>(&repo, &actor, me.id, "not the password", NEXT)
            .await
            .unwrap_err();
    assert_eq!(wrong.status_code(), 422, "{wrong}");
    assert!(keyed(&wrong, "current_password"), "{wrong:?}");
    assert!(!format!("{wrong} {wrong:?}").contains("not the password"));
    // A new password that breaks the bounds: keyed `password`.
    let short = auth::run_change_password::<AccUser>(&repo, &actor, me.id, GOOD, "short")
        .await
        .unwrap_err();
    assert!(keyed(&short, "password"), "{short:?}");
    // The same two refusals through the raw engine give the same status and text.
    let raw = repo
        .run_with_args(
            AccUser::ACTION_CHANGE_PASSWORD,
            me.id,
            &pw_params("not the password", NEXT),
        )
        .await
        .unwrap_err();
    assert_eq!(
        (raw.status_code(), format!("{raw}"), format!("{raw:?}")),
        (
            wrong.status_code(),
            format!("{wrong}"),
            format!("{wrong:?}")
        )
    );
    assert_eq!(
        stored::<AccUser>(&repo, me.id).await.password_hash,
        before.0
    );
    assert_eq!(stored::<AccUser>(&repo, me.id).await.auth_version, Some(4));

    // Another user, and an anonymous caller: one 404 each. Nothing is written, and the other
    // user's row is not touched even with the right password for it.
    let foreign =
        auth::run_change_password::<AccUser>(&repo, &Actor::user(other.id), me.id, GOOD, NEXT)
            .await
            .unwrap_err();
    let anonymous =
        auth::run_change_password::<AccUser>(&repo, &Actor::Anonymous, me.id, GOOD, NEXT)
            .await
            .unwrap_err();
    for refused in [&foreign, &anonymous] {
        assert_eq!(refused.status_code(), 404, "{refused}");
    }
    assert_eq!(
        (foreign.status_code(), format!("{foreign}")),
        (anonymous.status_code(), format!("{anonymous}"))
    );
    // The engine does not run the body for a user actor either: `AccUser` is not actor-aware (403),
    // and the body refuses any actor but `System`.
    let direct = repo
        .as_actor(Actor::user(other.id))
        .run_with_args(
            AccUser::ACTION_CHANGE_PASSWORD,
            me.id,
            &pw_params(GOOD, NEXT),
        )
        .await
        .unwrap_err();
    assert_eq!(direct.status_code(), 403, "{direct}");
    assert_eq!(
        stored::<AccUser>(&repo, me.id).await.password_hash,
        before.0
    );
    assert_eq!(
        stored::<AccUser>(&repo, other.id).await.password_hash,
        before.1
    );
    assert_eq!(
        stored::<AccUser>(&repo, other.id).await.auth_version,
        Some(9)
    );

    // The right call: the version goes up by one and only the new password works.
    let version = auth::run_change_password::<AccUser>(&repo, &actor, me.id, GOOD, NEXT)
        .await
        .unwrap();
    assert_eq!(version, 5);
    let row = stored::<AccUser>(&repo, me.id).await;
    assert_eq!(row.auth_version, Some(5));
    assert!(verify_password(NEXT, &row.password_hash));
    assert!(!verify_password(GOOD, &row.password_hash));
    // The old current password is now wrong.
    let again =
        auth::run_change_password::<AccUser>(&repo, &actor, me.id, GOOD, "yet another one 1")
            .await
            .unwrap_err();
    assert!(keyed(&again, "current_password"), "{again:?}");
    // A missing row is a 404 for `System` too.
    let ghost =
        auth::run_change_password::<AccUser>(&repo, &Actor::System, Uuid::new_v4(), GOOD, NEXT)
            .await
            .unwrap_err();
    assert_eq!(ghost.status_code(), 404, "{ghost}");
    repo.purge::<AccUser>(me.id).await.unwrap();
    repo.purge::<AccUser>(other.id).await.unwrap();
}

/// The app's hook does not judge the library's own write: a row that broke an app rule after it
/// was stored still changes its password and revokes its sessions.
async fn hooked_row(url: &str) {
    let repo = connect(url, None).await;
    let row = user::<HookUser>(&repo, GOOD, Some(1)).await;
    repo.query::<HookUser>()
        .filter(onrush_orm::FieldRef::<HookUser, Uuid>::new("id").eq(row.id))
        .update_all_skipping_hook(Changeset::new().put(HookUser::EMAIL, "someone@example.invalid"))
        .await
        .unwrap();
    // An ordinary update of that row is refused by the hook, even with the library's mark.
    let refused = repo
        .update_with::<HookUser>(
            row.id,
            Changeset::new()
                .put(HookUser::PASSWORD_HASH, "x")
                .skipping_validate_hook(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 422, "{refused}");
    let actor = Actor::user(row.id);
    let version = auth::run_change_password::<HookUser>(&repo, &actor, row.id, GOOD, NEXT)
        .await
        .expect("a password change must not be judged by the app's hook");
    assert_eq!(version, 2);
    let version = auth::run_revoke_sessions::<HookUser>(&repo, row.id)
        .await
        .expect("a revocation must not be judged by the app's hook");
    assert_eq!(version, 3);
    let stored = stored::<HookUser>(&repo, row.id).await;
    assert!(verify_password(NEXT, &stored.password_hash));
    assert_eq!(stored.email, "someone@example.invalid");
    repo.purge::<HookUser>(row.id).await.unwrap();
}

/// Two callers verify the same stored hash, then race to write: one wins, one gets a `409`.
async fn change_race_is_a_409(url: &str) {
    let repo = connect(url, None).await;
    let row = user::<ProbeUser>(&repo, GOOD, Some(10)).await;
    let mut calls = Vec::new();
    for n in 0..2 {
        let repo = repo.clone();
        calls.push(tokio::spawn(async move {
            let password = format!("password-number-{n}");
            let out = repo
                .run_with_args(
                    ProbeUser::ACTION_CHANGE_RACED,
                    row.id,
                    &pw_params(GOOD, &password),
                )
                .await;
            (n, out)
        }));
    }
    let mut wins = Vec::new();
    let mut losses = Vec::new();
    for call in calls {
        let (n, out) = call.await.unwrap();
        match out {
            Ok(user) => wins.push((n, user)),
            Err(e) => losses.push(e),
        }
    }
    assert_eq!(wins.len(), 1, "exactly one change wins");
    assert_eq!(losses.len(), 1);
    assert_eq!(losses[0].status_code(), 409, "{}", losses[0]);
    let (n, winner) = &wins[0];
    assert_eq!(winner.auth_version, Some(11));
    let row = stored::<ProbeUser>(&repo, row.id).await;
    assert_eq!(row.auth_version, Some(11), "one bump, not two");
    assert!(verify_password(
        &format!("password-number-{n}"),
        &row.password_hash
    ));
    repo.purge::<ProbeUser>(row.id).await.unwrap();
}

/// Unsynchronized callers: still one winner, one bump, and the others get a `409` or a `422`
/// (those that start after the commit verify against the new hash and fail the current check).
async fn change_race_has_one_winner(url: &str) {
    let repo = connect(url, None).await;
    let row = acc(&repo, GOOD, Some(20)).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut calls = Vec::new();
    for n in 0..8 {
        let (repo, barrier, id) = (repo.clone(), barrier.clone(), row.id);
        calls.push(tokio::spawn(async move {
            barrier.wait().await;
            let password = format!("password-number-{n}");
            (
                n,
                auth::run_change_password::<AccUser>(&repo, &Actor::user(id), id, GOOD, &password)
                    .await,
            )
        }));
    }
    let mut wins = Vec::new();
    for call in calls {
        let (n, out) = call.await.unwrap();
        match out {
            Ok(version) => wins.push((n, version)),
            Err(e) => assert!(
                e.status_code() == 409 || keyed(&e, "current_password"),
                "{e} {e:?}"
            ),
        }
    }
    assert_eq!(wins.len(), 1, "exactly one change wins: {wins:?}");
    let (n, version) = wins[0];
    assert_eq!(version, 21);
    let row = stored::<AccUser>(&repo, row.id).await;
    assert_eq!(row.auth_version, Some(21));
    assert!(verify_password(
        &format!("password-number-{n}"),
        &row.password_hash
    ));
    repo.purge::<AccUser>(row.id).await.unwrap();
}

// ---- revoke_sessions ----

async fn revoke_is_monotonic(url: &str) {
    let repo = connect(url, None).await;
    let row = acc(&repo, GOOD, None).await;
    // A NULL version reads as 0 and goes to 1.
    assert_eq!(
        auth::run_revoke_sessions::<AccUser>(&repo, row.id)
            .await
            .unwrap(),
        1
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(10));
    let mut calls = Vec::new();
    for _ in 0..10 {
        let (repo, barrier, id) = (repo.clone(), barrier.clone(), row.id);
        calls.push(tokio::spawn(async move {
            barrier.wait().await;
            auth::run_revoke_sessions::<AccUser>(&repo, id)
                .await
                .unwrap()
        }));
    }
    let mut seen = Vec::new();
    for call in calls {
        seen.push(call.await.unwrap());
    }
    seen.sort_unstable();
    // The row is locked: every call gets its own bump, none is lost or repeated.
    assert_eq!(seen, (2..=11).collect::<Vec<_>>());
    assert_eq!(
        stored::<AccUser>(&repo, row.id).await.auth_version,
        Some(11)
    );
    // A password change and revocations together: one bump each.
    let mut mixed = Vec::new();
    let barrier = Arc::new(tokio::sync::Barrier::new(5));
    for n in 0..5 {
        let (repo, barrier, id) = (repo.clone(), barrier.clone(), row.id);
        mixed.push(tokio::spawn(async move {
            barrier.wait().await;
            if n == 0 {
                auth::run_change_password::<AccUser>(&repo, &Actor::user(id), id, GOOD, NEXT)
                    .await
                    .is_ok()
            } else {
                auth::run_revoke_sessions::<AccUser>(&repo, id)
                    .await
                    .is_ok()
            }
        }));
    }
    let mut ok = 0;
    for call in mixed {
        ok += i64::from(call.await.unwrap());
    }
    assert_eq!(
        stored::<AccUser>(&repo, row.id).await.auth_version,
        Some(11 + ok),
        "one bump for each success"
    );
    // A missing user is a 404.
    let ghost = auth::run_revoke_sessions::<AccUser>(&repo, Uuid::new_v4())
        .await
        .unwrap_err();
    assert_eq!(ghost.status_code(), 404, "{ghost}");
    repo.purge::<AccUser>(row.id).await.unwrap();
}

// ---- hashing before the transaction ----

async fn work_before_the_transaction(url: &str) {
    let repo = connect(url, Some(one_connection())).await;
    // Sign-up. A pool that refuses: an invalid email is a 422 (nothing hashed), a valid one is a
    // 503 from `prepare`, before any transaction, and no row exists.
    let mail = email();
    let invalid = repo
        .run_collection_with_args(
            ProbeUser::ACTION_REGISTER_BUSY,
            &signup_params("not-an-email", GOOD),
        )
        .await
        .unwrap_err();
    assert!(keyed(&invalid, "email"), "{invalid:?}");
    let busy = repo
        .run_collection_with_args(ProbeUser::ACTION_REGISTER_BUSY, &signup_params(&mail, GOOD))
        .await
        .unwrap_err();
    assert_eq!(busy.status_code(), 503, "{busy}");
    assert_eq!(repo.count::<ProbeUser>().await.unwrap(), 0);
    // With one connection a read in `prepare` would wait for the connection of an open
    // transaction, and fail after the short pool wait. The sign-up succeeds, so `prepare` (the
    // read and the Argon2 hash) ran outside the transaction.
    let made = repo
        .run_collection_with_args(
            ProbeUser::ACTION_REGISTER_POOLED,
            &signup_params(&mail, GOOD),
        )
        .await
        .unwrap();
    assert!(verify_password(GOOD, &made.password_hash));

    // The password change, the same two ways.
    let busy = repo
        .run_with_args(
            ProbeUser::ACTION_CHANGE_BUSY,
            made.id,
            &pw_params(GOOD, NEXT),
        )
        .await
        .unwrap_err();
    assert_eq!(busy.status_code(), 503, "{busy}");
    let row = stored::<ProbeUser>(&repo, made.id).await;
    assert!(verify_password(GOOD, &row.password_hash));
    assert_eq!(row.auth_version, None);
    let done = repo
        .run_with_args(
            ProbeUser::ACTION_CHANGE_POOLED,
            made.id,
            &pw_params(GOOD, NEXT),
        )
        .await
        .unwrap();
    assert_eq!(done.auth_version, Some(1));
    assert!(verify_password(NEXT, &done.password_hash));
    repo.purge::<ProbeUser>(made.id).await.unwrap();
}

// ---- the lanes ----

/// The tests of this file run one at a time. On a fresh PostgreSQL database two concurrent
/// `sync_schema` race on `CREATE TABLE`, the log capture below misses events while another thread
/// registers `tracing` callsites with no subscriber, and the race barrier is shared.
async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    static TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    TESTS.lock().await
}

/// The URL of a fresh SQLite file, and the guard that removes its directory when the test ends,
/// also when it panics.
async fn sqlite_url(name: &str) -> (String, onrush_test::ScratchDir) {
    let dir = onrush_test::ScratchDir::create(name).unwrap();
    (format!("sqlite:{}", dir.join("t.db").display()), dir)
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
async fn sqlite_register_creates_one_user_and_reports_a_taken_email() {
    let _serial = serial().await;
    let (url, _dir) = sqlite_url("acct-register").await;
    register_flow(&url).await;
    register_race(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_change_password_checks_the_current_one_and_the_caller() {
    let _serial = serial().await;
    let (url, _dir) = sqlite_url("acct-change").await;
    change_flow(&url).await;
    hooked_row(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_parallel_changes_give_one_winner() {
    let _serial = serial().await;
    let (url, _dir) = sqlite_url("acct-race").await;
    change_race_is_a_409(&url).await;
    change_race_has_one_winner(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_revocations_never_lose_a_bump() {
    let _serial = serial().await;
    let (url, _dir) = sqlite_url("acct-revoke").await;
    revoke_is_monotonic(&url).await;
}

#[tokio::test]
async fn sqlite_work_runs_before_the_transaction() {
    let _serial = serial().await;
    work_before_the_transaction("sqlite::memory:").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_register_creates_one_user_and_reports_a_taken_email() {
    let _serial = serial().await;
    let url = postgres_url();
    register_flow(&url).await;
    register_race(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_change_password_checks_the_current_one_and_the_caller() {
    let _serial = serial().await;
    let url = postgres_url();
    change_flow(&url).await;
    hooked_row(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_parallel_changes_give_one_winner() {
    let _serial = serial().await;
    let url = postgres_url();
    change_race_is_a_409(&url).await;
    change_race_has_one_winner(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_revocations_never_lose_a_bump() {
    let _serial = serial().await;
    revoke_is_monotonic(&postgres_url()).await;
}

#[tokio::test]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_work_runs_before_the_transaction() {
    let _serial = serial().await;
    work_before_the_transaction(&postgres_url()).await;
}

// ---- a password change ends the open reset links (D1) ----

async fn change_ends_reset_links(url: &str) {
    let repo = connect(url, None).await;
    let row = user::<ResetUser>(&repo, GOOD, Some(3)).await;
    // A reset link was sent: its digest and time are on the row.
    let token = "a-reset-token-from-the-mail";
    repo.update_with::<ResetUser>(
        row.id,
        Changeset::new()
            .put(
                ResetUser::PASSWORD_RESET_TOKEN_DIGEST,
                onrush_auth::tokens::digest(token),
            )
            .put(
                ResetUser::PASSWORD_RESET_SENT_AT,
                onrush_auth::tokens::now_secs(),
            ),
    )
    .await
    .unwrap();
    let version =
        auth::run_change_password::<ResetUser>(&repo, &Actor::user(row.id), row.id, GOOD, NEXT)
            .await
            .unwrap();
    assert_eq!(version, 4);
    let after = stored::<ResetUser>(&repo, row.id).await;
    assert_eq!(
        after.password_reset_token_digest, None,
        "the digest is cleared"
    );
    assert_eq!(after.password_reset_sent_at, None, "the sent-at is cleared");
    // The old link no longer sets a password, and the new password still works.
    let reset =
        auth::run_reset_password::<ResetUser>(&repo, row.id, token, "a password from the link")
            .await
            .unwrap();
    assert_eq!(reset, None, "a reset link sent before the change is dead");
    let after = stored::<ResetUser>(&repo, row.id).await;
    assert!(verify_password(NEXT, &after.password_hash));
    assert_eq!(after.auth_version, Some(4));
    repo.purge::<ResetUser>(row.id).await.unwrap();
}

/// A conflict on another unique column is not reported as a used email.
async fn register_other_conflict(url: &str) {
    let repo = connect(url, None).await;
    let first_mail = email();
    let first = auth::run_register::<ResetUser>(&repo, &first_mail, GOOD)
        .await
        .unwrap();
    // The same email: a 422 keyed `email`.
    let same = auth::run_register::<ResetUser>(&repo, &first_mail, GOOD)
        .await
        .unwrap_err();
    assert_eq!(same.status_code(), 422, "{same}");
    assert!(keyed(&same, "email"), "{same:?}");
    // Another email, the same handle: the conflict stays a 409, with no `email` key.
    let other = auth::run_register::<ResetUser>(&repo, &email(), GOOD)
        .await
        .unwrap_err();
    assert_eq!(other.status_code(), 409, "{other} {other:?}");
    assert!(!keyed(&other, "email"), "{other:?}");
    repo.purge::<ResetUser>(first.id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_a_password_change_ends_the_reset_links() {
    let _serial = serial().await;
    let (url, _dir) = sqlite_url("acct-reset-links").await;
    change_ends_reset_links(&url).await;
    register_other_conflict(&url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_a_password_change_ends_the_reset_links() {
    let _serial = serial().await;
    let url = postgres_url();
    change_ends_reset_links(&url).await;
    register_other_conflict(&url).await;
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
    let current = "current-SECRET-0123456789abcdef";
    let new = "new-SECRET-0123456789abcdef";
    let signup = "signup-SECRET-0123456789abcdef";
    let row = acc(&repo, current, Some(1)).await;
    let actor = Actor::user(row.id);
    notices.0.lock().unwrap().clear();

    let mut seen = Vec::new();
    // A wrong current password, and a short new one.
    let wrong = auth::run_change_password::<AccUser>(&repo, &actor, row.id, "wrong-SECRET-pw", new)
        .await
        .unwrap_err();
    seen.push(format!("{wrong} {wrong:?}"));
    let short = auth::run_change_password::<AccUser>(&repo, &actor, row.id, current, "shortSEC")
        .await
        .unwrap_err();
    seen.push(format!("{short} {short:?}"));
    // A sign-up with a used and a bad email.
    let mail = email();
    let made = auth::run_register::<AccUser>(&repo, &mail, signup)
        .await
        .unwrap();
    let taken = auth::run_register::<AccUser>(&repo, &mail, signup)
        .await
        .unwrap_err();
    seen.push(format!("{taken} {taken:?}"));
    // The successful change.
    let version = auth::run_change_password::<AccUser>(&repo, &actor, row.id, current, new)
        .await
        .unwrap();
    assert_eq!(version, 2);
    let hash = stored::<AccUser>(&repo, row.id).await.password_hash;
    let signup_hash = made.password_hash.clone();
    seen.push(format!("{made:?}"));
    // The call and the engine value print keys and a type name only.
    let call = onrush_orm::ActionCall::<Uuid>::new()
        .id(row.id)
        .params(pw_params(current, new));
    seen.push(format!("{call:?}"));

    let published = notices.0.lock().unwrap().clone();
    assert_eq!(
        published.len(),
        2,
        "one sign-up, one change, one notice each: {published:?}"
    );
    for notice in &published {
        for private in ["password_hash", "auth_version"] {
            assert!(
                !notice.fields.iter().any(|f| f == private),
                "{private} in the notice: {notice:?}"
            );
        }
        seen.push(format!("{notice:?}"));
    }
    assert!(
        published
            .iter()
            .any(|n| n.action.as_deref() == Some("change_password"))
    );
    assert!(
        published
            .iter()
            .any(|n| n.action.as_deref() == Some("register"))
    );
    let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        captured.contains("toasty"),
        "the capture saw nothing: {captured}"
    );
    seen.push(captured);

    for text in &seen {
        for secret in [
            current,
            new,
            signup,
            "wrong-SECRET-pw",
            "shortSEC",
            hash.as_str(),
            signup_hash.as_str(),
        ] {
            assert!(!text.contains(secret), "`{secret}` leaked into: {text}");
        }
    }
    assert!(!format!("{:?}", stored::<AccUser>(&repo, row.id).await).contains(&hash));
}

// ---- the shape of the actions ----

#[test]
fn only_revoke_sessions_has_an_edge_and_the_secret_actions_have_none() {
    let specs = AccUser::__typed_specs();
    let find = |name: &str| specs.iter().find(|s| s.name == name).unwrap();
    assert!(!find(auth::REGISTER).projected());
    assert!(!find(auth::CHANGE_PASSWORD).projected());
    assert!(find(auth::REVOKE_SESSIONS).projected());
    assert_eq!(find(auth::REGISTER).secret_inputs().len(), 1);
    assert_eq!(find(auth::CHANGE_PASSWORD).secret_inputs().len(), 2);
    assert!(find(auth::REVOKE_SESSIONS).secret_inputs().is_empty());
    assert!(!find(auth::REGISTER).member);
    assert!(find(auth::CHANGE_PASSWORD).member);
}

#[tokio::test]
async fn an_app_without_the_actions_gets_a_loud_500() {
    let _serial = serial().await;
    #[derive(Clone, toasty::Model, Resource)]
    #[table = "s2_bare_users"]
    struct Bare {
        #[key]
        #[auto]
        id: Uuid,
        #[unique]
        email: String,
        #[rush(private)]
        password_hash: String,
    }
    impl AuthUser for Bare {
        fn password_hash(&self) -> &str {
            &self.password_hash
        }
    }
    let repo = Repo::builder()
        .register::<Bare>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for err in [
        auth::run_register::<Bare>(&repo, "a@b.test", GOOD)
            .await
            .map(|_| ())
            .unwrap_err(),
        auth::run_change_password::<Bare>(&repo, &Actor::System, Uuid::new_v4(), GOOD, NEXT)
            .await
            .map(|_| ())
            .unwrap_err(),
        auth::run_revoke_sessions::<Bare>(&repo, Uuid::new_v4())
            .await
            .map(|_| ())
            .unwrap_err(),
    ] {
        assert_eq!(err.status_code(), 500, "{err}");
    }
    let _ = ActionRef::<Bare>::new("x");
}
