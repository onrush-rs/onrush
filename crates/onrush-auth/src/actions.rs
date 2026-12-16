//! The auth operations as action bodies (ADR 0003, slices 1 and 2).
//!
//! An app declares the action and calls the library in one line. The library owns the body, so a
//! fix ships with `cargo update`. The actions are `reset_password`, `confirm_email`, `register`,
//! `change_password` and `revoke_sessions`.
//!
//! ```ignore
//! use onrush::auth::{actions as auth, input};
//!
//! #[onrush::actions]
//! impl User {
//!     /// Set a new password with a reset link.
//!     #[action(edges(none), prepare = auth::hash_new_password)]
//!     async fn reset_password(&self, input: &input::ResetPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::reset_password(self, ctx, RESET_TOKEN_TTL).await
//!     }
//!
//!     /// Confirm the email address.
//!     #[action(edges(none))]
//!     async fn confirm_email(&self, input: &input::ConfirmEmail, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::confirm_email(self, ctx)
//!     }
//!
//!     /// Create an account.
//!     #[action(edges(none), args(User::EMAIL), prepare = auth::hash_new_password)]
//!     async fn register(input: &input::NewPassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::register(ctx)
//!     }
//!
//!     /// Change the password of the signed-in user.
//!     #[action(edges(none), prepare = auth::verify_current_password::<User>)]
//!     async fn change_password(&self, input: &input::ChangePassword, ctx: &ActionContext) -> Result<Changeset<Self>> {
//!         auth::change_password(self, ctx)
//!     }
//!
//!     /// Sign this account out on every device.
//!     #[action(edges(html))]
//!     fn revoke_sessions(&self, input: &input::RevokeSessions) -> Result<Changeset<Self>> {
//!         auth::revoke_sessions(self, input)
//!     }
//! }
//! ```
//!
//! # Who runs these actions
//!
//! Both actions are `edges(none)`: no JSON route, no MCP tool and no derived form shows them.
//! Rust code runs them, **as [`Actor::System`], after its own gate**.
//! The gate is the router (ADR 0003, F5): it applies the rate limits and verifies the **signed**
//! token (purpose, signature and expiry) and gets the user id from it. A token is a capability,
//! not a user, so no policy decides. The bodies refuse any other actor.
//!
//! Use [`run_reset_password`] and [`run_confirm_email`] to run them. They map a refused token and
//! a missing user to one reply.
//!
//! # `reset_password`
//!
//! The engine runs the reset **once**, in one transaction, on the locked row:
//!
//! 1. `prepare` ([`hash_new_password`]) hashes the new password **before** the transaction, so no
//!    row lock and no pooled connection waits for Argon2.
//! 2. The body checks, on the locked row, that the stored digest is the digest of the token and
//!    that the reset is still fresh by the server clock.
//! 3. It returns the new hash, clears both reset columns and writes `auth_version + 1`.
//!
//! The app's `#[rush(validate)]` hook does not judge the write of either action. The per-field
//! rules and the private guards still apply. A stored row that breaks an app rule (an email
//! that the app now refuses, say) must not lock its user out of a reset.
//!
//! Two resets with one token cannot both pass step 2: the second waits for the lock, then sees the
//! cleared digest. A used token, a replaced token and an expired token all give the same `422`
//! keyed `token` ([`is_invalid_token`]). The version only goes up, by one for each reset.
//!
//! # `confirm_email`
//!
//! The confirmation token has no digest on the row, so the router's signature check is the whole
//! token check. **The body does not read the token**: verify the signed token before you run it.
//! The body sets `confirmed_at` and keeps the first time if the address is already confirmed (a
//! latch, so a second call changes nothing).
//!
//! # `register` (slice 2)
//!
//! A **collection** action: it creates the row through the create path, in one transaction. Run it
//! with [`run_register`], as `System`, after the router's own gate (the session must be anonymous
//! and the rate limits must pass). The `User` create rule stays closed, so a plain `create` from
//! an edge still creates no user.
//!
//! `prepare` ([`hash_new_password`]) hashes **only after** the engine cast and checked the email
//! and the password bounds, and before the transaction opens. The body writes the hash. A used
//! email is a `422` keyed `email` with the message `has already been taken`: the unique
//! constraint, not a pre-check, is the guarantee (ADR 0003, F12 keeps this reply, as 0.23 and
//! `phx.gen.auth` do). The app's `#[rush(validate)]` hook **does** judge the new row: a new
//! account must meet the app's rules.
//!
//! # `change_password` (slice 2)
//!
//! A member action for the signed-in user. Run it with [`run_change_password`], which checks that
//! the actor **is** the row, then runs the action as `System`. Why `System`: the engine honours
//! the "skip the app's validate hook" mark only for a `System` run, and a stored row that breaks
//! an app rule must not lock its user out of changing the password. The body refuses every other
//! actor (`403`), so the self rule is in the entry and not in a `#[policy]`.
//!
//! 1. `prepare` ([`verify_current_password`]) reads the stored hash, verifies `current_password`
//!    and hashes the new `password`, **before** the transaction. A wrong current password is a
//!    `422` keyed `current_password` with a fixed message, and nothing is written.
//! 2. The body ([`change_password`]) compares the stored hash on the **locked** row with the hash
//!    that `prepare` verified against. If they differ, another change won: the reply is a `409`
//!    and nothing is written. Of two parallel changes with one current password, one wins.
//! 3. It returns the new hash and `auth_version + 1`, so every other session ends. It also
//!    clears the reset columns (`password_reset_token_digest`, `password_reset_sent_at`) when
//!    the model has them, so a reset link that is still open stops working.
//!
//! This is a password oracle for anyone with a session: **the caller applies a rate limit** keyed
//! by the user id before it calls the entry (ADR 0003, section 4.4). The entry applies none,
//! because the data layer has no peer. The caller also cycles the session at the returned version
//! and calls [`notify_credential_revoked`](onrush_web::authz::notify_credential_revoked).
//!
//! # The invitation actions (ADR 0031)
//!
//! [`invite`], [`accept_invite`] and [`revoke_invite`] are the bodies of three more actions. They
//! live on the **invite model** (`invite`, `revoke`) and on the user (`accept_invite`). The flow, the
//! columns and the policy are in the [`invite`](crate::invite) module. [`run_invite`] runs the
//! first as the signed-in user, and [`run_accept_invite`] runs the second as `System`.
//!
//! # `revoke_sessions` (slice 2)
//!
//! A member action. It writes `auth_version + 1` on the locked row, so parallel calls never lose
//! a bump. [`run_revoke_sessions`] runs it as `System`. An admin runs it with a button: declare
//! `edges(html)` and a `#[policy(action = revoke_sessions)]`. The admin runs as the acting user,
//! never as `System`, and the app's policy decides on the locked row.
//!
//! The app's hook does not judge either run. A user whose stored row breaks an app rule can
//! still be signed out everywhere. The input [`input::RevokeSessions`](crate::input::RevokeSessions)
//! has no fields, and app code cannot build one. The library flags its schema, and the engine
//! skips the hook for a non-`System` actor **only** for an action that takes it. An app action
//! with its own input that marks its changeset is still judged.

use std::collections::BTreeMap;
use std::time::Duration;

use onrush_core::error::ValidationErrors;
use onrush_core::{Actor, AnyId, Error, Result};
use onrush_orm::{
    ActionContext, ActionRef, Actions, Changeset, CollectionActionRef, Edges, FieldRef,
    PrepareContext, Repo, Resource, toasty,
};

use crate::invite::InviteRecord;
use crate::{AuthUser, ConfirmableUser, PasswordWork, tokens};

/// The name of the reset action. An app declares an action with this name.
pub const RESET_PASSWORD: &str = "reset_password";
/// The name of the confirmation action. An app declares an action with this name.
pub const CONFIRM_EMAIL: &str = "confirm_email";
/// The name of the sign-up action. An app declares an action with this name.
pub const REGISTER: &str = "register";
/// The name of the password-change action. An app declares an action with this name.
pub const CHANGE_PASSWORD: &str = "change_password";
/// The name of the session-revocation action. An app declares an action with this name.
pub const REVOKE_SESSIONS: &str = "revoke_sessions";

/// The name of the invitation action (on the invite model). An app declares an action with this name.
pub const INVITE: &str = "invite";
/// The name of the action that creates an account from an invitation (on the user model).
pub const ACCEPT_INVITE: &str = "accept_invite";
/// The name of the action that withdraws an invitation (on the invite model).
pub const REVOKE_INVITE: &str = "revoke";

/// How long an invitation stays valid when the app passes this to [`invite`]: seven days.
pub const INVITE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The hash that [`hash_new_password`] made. The body writes it. `Debug` prints `[redacted]`.
///
/// Only this crate makes one, so no other code can hand the body a hash of its choice.
pub struct NewPasswordHash {
    hash: String,
}

impl std::fmt::Debug for NewPasswordHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewPasswordHash([redacted])")
    }
}

/// `prepare` function: hash the `password` secret of the input, **before** the transaction.
///
/// Uses the shared [`PasswordWork`] pool: at most two Argon2 jobs run at once, and a full queue is
/// a `503`. The engine runs `prepare` only for a call that passed its authorization, outside any
/// transaction.
pub async fn hash_new_password(ctx: &PrepareContext<'_>) -> Result<NewPasswordHash> {
    hash_new_password_using(ctx, PasswordWork::shared()).await
}

/// [`hash_new_password`] with a `PasswordWork` of your own (a test pool, or a bigger pool).
pub async fn hash_new_password_using(
    ctx: &PrepareContext<'_>,
    work: &PasswordWork,
) -> Result<NewPasswordHash> {
    let password = ctx.secret("password").ok_or_else(|| {
        Error::internal(
            "the input of this action has no `password` secret (use `onrush::auth::input` \
             or a struct with that field)",
        )
    })?;
    let hash = work.hash(password.expose()).await?;
    Ok(NewPasswordHash { hash })
}

/// The one reply for a token that does not work: used, replaced, expired, or never issued. A
/// `422` keyed `token`, with a fixed message and no value.
fn invalid_token() -> Error {
    let mut errors = ValidationErrors::new();
    errors.add("token", "is invalid or has expired");
    Error::Validation(errors)
}

/// Whether `err` is the reply of a token that does not work (a used, replaced or expired reset
/// token). A caller shows its "invalid or expired link" page for this error.
pub fn is_invalid_token(err: &Error) -> bool {
    matches!(err, Error::Validation(errors) if errors.get("token").is_some())
}

fn require_system(ctx: &ActionContext<'_, '_>, action: &str) -> Result<()> {
    if ctx.actor().is_system() {
        Ok(())
    } else {
        Err(Error::forbidden(format!(
            "`{action}` runs as System after the router's token gate"
        )))
    }
}

/// The body of `reset_password`: check the token on the locked row, then return the new hash, the
/// cleared reset columns and the next `auth_version`.
///
/// `user` is the **locked** row (the engine fetched it inside the transaction). `ttl` is how long a
/// reset stays valid, by the server clock from `password_reset_sent_at`. Declare the action with
/// `edges(none)` and `prepare = hash_new_password`, and run it as `System` after the signed token
/// check (see the module docs).
///
/// # Errors
///
/// * `403` for an actor that is not `System`.
/// * A `422` keyed `token` ([`is_invalid_token`]) for a used, replaced or expired token.
/// * `500` when the input has no `token` secret, or the action has no `prepare`.
pub async fn reset_password<U>(
    user: &U,
    ctx: &ActionContext<'_, '_>,
    ttl: Duration,
) -> Result<Changeset<U>>
where
    U: AuthUser + Actions,
{
    require_system(ctx, RESET_PASSWORD)?;
    let token = ctx.secret("token").ok_or_else(|| {
        Error::internal(
            "the input of `reset_password` has no `token` secret \
             (use `onrush::auth::input::ResetPassword`)",
        )
    })?;
    let hash = ctx.prepared::<NewPasswordHash>()?;
    let id = user
        .rush_key()
        .ok_or_else(|| Error::internal("the locked user row has no key"))?;
    let digest = tokens::digest(token.expose());
    let now = tokens::now_secs();
    let oldest = now.saturating_sub(i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX));
    let sent = || FieldRef::<U, Option<i64>>::new("password_reset_sent_at");
    // The check runs inside the action's transaction, on the row the engine locked, so a second
    // reset with the same token waits for the lock and then finds the digest cleared.
    let live = ctx
        .tx()
        .await
        .query::<U>()?
        .filter(FieldRef::<U, U::Id>::new("id").eq(id))
        .filter(
            FieldRef::<U, Option<String>>::new("password_reset_token_digest").eq(digest.as_str()),
        )
        .filter(sent().gt(oldest))
        .filter(sent().le(now))
        .count()
        .await?;
    if live != 1 {
        return Err(invalid_token());
    }
    let next = user
        .auth_version()
        .checked_add(1)
        .ok_or_else(|| Error::internal("auth version overflow"))?;
    Ok(Changeset::new()
        .put(password_hash::<U>(), hash.hash.clone())
        .put(reset_digest::<U>(), None::<String>)
        .put(sent(), None::<i64>)
        .put(auth_version::<U>(), next)
        // The app's `#[rush(validate)]` hook does not judge this write: a stored row that
        // breaks an app rule must not lock its user out of a reset.
        .skipping_validate_hook())
}

/// The body of `confirm_email`: set `confirmed_at`, and keep the first time if the address is
/// already confirmed.
///
/// **The body does not check the token.** The confirmation token has no digest on the row, so the
/// caller's signature check is the whole token check. The `token` input must be present, but
/// nothing reads its value. Verify the signed token (purpose, signature, expiry) before you run
/// the action. Declare the action with `edges(none)` and run it as `System`.
///
/// # Errors
///
/// `403` for an actor that is not `System`. `500` when the input has no `token` secret.
pub fn confirm_email<U>(user: &U, ctx: &ActionContext<'_, '_>) -> Result<Changeset<U>>
where
    U: ConfirmableUser + Actions,
{
    require_system(ctx, CONFIRM_EMAIL)?;
    if ctx.secret("token").is_none() {
        return Err(Error::internal(
            "the input of `confirm_email` has no `token` secret \
             (use `onrush::auth::input::ConfirmEmail`)",
        ));
    }
    let at = user.confirmed_at().unwrap_or_else(tokens::now_secs);
    // As for the reset: the app's hook does not judge the library's own write.
    Ok(Changeset::new()
        .put(FieldRef::<U, Option<i64>>::new("confirmed_at"), at)
        .skipping_validate_hook())
}

/// The body of `register`: the new hash that `prepare` made. The email comes from the declared
/// column argument (`args(User::EMAIL)`), and the engine creates the row.
///
/// Declare the action with `edges(none)`, `args(User::EMAIL)` and `prepare = hash_new_password`,
/// and run it with [`run_register`].
///
/// # Errors
///
/// `403` for an actor that is not `System`. `500` when the action has no `prepare`.
pub fn register<U: AuthUser>(ctx: &ActionContext<'_, '_>) -> Result<Changeset<U>> {
    require_system(ctx, REGISTER)?;
    let hash = ctx.prepared::<NewPasswordHash>()?;
    Ok(Changeset::new().put(password_hash::<U>(), hash.hash.clone()))
}

/// What [`verify_current_password`] made: the new hash, and the stored hash that the current
/// password matched. The body writes the first and compares the second with the locked row.
/// `Debug` prints `[redacted]`.
pub struct ChangedPassword {
    hash: String,
    verified_against: String,
}

impl std::fmt::Debug for ChangedPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChangedPassword([redacted])")
    }
}

/// `prepare` function of `change_password`: verify `current_password` against the stored hash,
/// then hash the new `password`. Both run **before** the transaction, in the shared
/// [`PasswordWork`] pool.
///
/// The engine authorizes the call before `prepare` runs, so a caller that may not run the action
/// never costs a hash. A wrong current password is a `422` keyed `current_password` with a fixed
/// message. Nothing is hashed and nothing is written then.
pub async fn verify_current_password<U: AuthUser>(
    ctx: &PrepareContext<'_>,
) -> Result<ChangedPassword> {
    verify_current_password_using::<U>(ctx, PasswordWork::shared()).await
}

/// [`verify_current_password`] with a `PasswordWork` of your own (a test pool, or a bigger pool).
pub async fn verify_current_password_using<U: AuthUser>(
    ctx: &PrepareContext<'_>,
    work: &PasswordWork,
) -> Result<ChangedPassword> {
    let (current, new) = match (ctx.secret("current_password"), ctx.secret("password")) {
        (Some(current), Some(new)) => (current, new),
        _ => {
            return Err(Error::internal(
                "the input of `change_password` needs `current_password` and `password` secrets \
                 (use `onrush::auth::input::ChangePassword`)",
            ));
        }
    };
    let id = ctx
        .id()
        .ok_or_else(|| Error::internal("`change_password` is a member action"))?;
    let id = U::Id::try_from(id)
        .map_err(|_| Error::internal("the id of `change_password` has the wrong kind"))?;
    let user = ctx.repo().fetch_or_404::<U>(id).await?;
    let stored = user.password_hash().to_string();
    if !work.verify(current.expose(), &stored).await? {
        let mut errors = ValidationErrors::new();
        errors.add("current_password", "is incorrect");
        return Err(Error::Validation(errors));
    }
    let hash = work.hash(new.expose()).await?;
    Ok(ChangedPassword {
        hash,
        verified_against: stored,
    })
}

/// The body of `change_password`: check that nothing changed the password since `prepare`, then
/// return the new hash, `auth_version + 1` and the cleared reset columns.
///
/// `user` is the **locked** row. If its hash is not the one that `prepare` verified against, a
/// parallel change won: the result is a `409` and nothing is written. The app's
/// `#[rush(validate)]` hook does not judge this write (the engine honours that for a `System`
/// run only; see the module docs).
///
/// A password change ends every reset link that is still open: the body clears
/// `password_reset_token_digest` and `password_reset_sent_at` in the same write, when the user
/// model has these columns.
///
/// # Errors
///
/// * `403` for an actor that is not `System`. Use [`run_change_password`].
/// * `409` when the password changed since `prepare` read it.
/// * `500` when the action has no `prepare` that returns a [`ChangedPassword`].
pub fn change_password<U>(user: &U, ctx: &ActionContext<'_, '_>) -> Result<Changeset<U>>
where
    U: AuthUser + toasty::schema::Model,
{
    require_system(ctx, CHANGE_PASSWORD)?;
    let prepared = ctx.prepared::<ChangedPassword>()?;
    if user.password_hash() != prepared.verified_against {
        return Err(Error::conflict(
            "the password changed while this request ran; try again",
        ));
    }
    let next = next_version(user)?;
    let mut changes = Changeset::new()
        .put(password_hash::<U>(), prepared.hash.clone())
        .put(auth_version::<U>(), next);
    // A reset link that was sent before the change must not set a password after it.
    let model = <U as toasty::schema::Model>::schema();
    let has = |name: &str| {
        model
            .as_root()
            .is_some_and(|root| root.field_by_name(name).is_some())
    };
    if has("password_reset_token_digest") {
        changes = changes.put(reset_digest::<U>(), None::<String>);
    }
    if has("password_reset_sent_at") {
        changes = changes.put(
            FieldRef::<U, Option<i64>>::new("password_reset_sent_at"),
            None::<i64>,
        );
    }
    Ok(changes.skipping_validate_hook())
}

// The column names that the auth library writes on the app's user model. The handles are
// hand-built (`FieldRef::new`): the library is generic over `U` and does not own the columns,
// so their names are the contract of `AuthUser` and the write path refuses an unknown one.
fn password_hash<U>() -> FieldRef<U, String> {
    FieldRef::new("password_hash")
}

fn reset_digest<U>() -> FieldRef<U, Option<String>> {
    FieldRef::new("password_reset_token_digest")
}

fn auth_version<U>() -> FieldRef<U, i64> {
    FieldRef::new("auth_version")
}

fn next_version<U: AuthUser>(user: &U) -> Result<i64> {
    user.auth_version()
        .checked_add(1)
        .ok_or_else(|| Error::internal("auth version overflow"))
}

/// The body of `revoke_sessions`: `auth_version + 1` on the locked row, so two parallel calls
/// never lose a bump. Every cookie that carries an older version fails its next load.
///
/// Declare the action with `input: &input::RevokeSessions` and pass that input here. The app's
/// validate hook does not judge the write: not for a `System` run ([`run_revoke_sessions`]),
/// and not for the admin button, which runs as the acting user after the app's
/// `#[policy(action = revoke_sessions)]` allowed it. The engine skips the hook for an actor
/// that is not `System` only because the action takes this library input.
pub fn revoke_sessions<U: AuthUser>(
    user: &U,
    input: &crate::input::RevokeSessions,
) -> Result<Changeset<U>> {
    let _ = input;
    Ok(Changeset::new()
        .put(auth_version::<U>(), next_version(user)?)
        .skipping_validate_hook())
}

/// The body of `invite`: the expiry of the new invitation. The email, and any column of your own
/// that the invitation carries (a role), come from the declared arguments
/// (`args(Invite::EMAIL, Invite::ROLE)`), and the engine creates the row through the create path.
///
/// Declare the action on the invite model with `edges(none)`, and run it with [`run_invite`]. Gate
/// it with `#[policy(action = invite)]`: **without a policy, any signed-in user can invite**. The
/// router mails the link after the row exists ([`send_invite`](crate::send_invite)), so an
/// edge that runs the action itself would create an invitation that nobody receives.
///
/// `ttl` is how long the invitation stays valid. The signed link and the check of the server both
/// use the `expires_at` that this body writes.
///
/// The invitation is a row, so every time on it (`expires_at`, `accepted_at`, `revoked_at`) is read
/// from the **clock of the app** (`ctx.now()`): a test that sets the clock moves the expiry. The
/// signed link itself keeps the system clock, like every signed token. The action must be
/// `async fn invite(ctx: &ActionContext) -> Result<Changeset<Self>>`.
pub fn invite<I: InviteRecord>(ctx: &ActionContext<'_, '_>, ttl: Duration) -> Result<Changeset<I>> {
    invite_at(ctx.now(), ttl)
}

/// The body of [`invite`] for code that has no [`ActionContext`], such as a test that creates an
/// invitation row. `now` is Unix seconds: read it from the clock of the app (`state.now()`,
/// `repo.now()`).
pub fn invite_at<I: InviteRecord>(now: i64, ttl: Duration) -> Result<Changeset<I>> {
    let expires = now
        .checked_add(i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX))
        .ok_or_else(|| Error::internal("invitation expiry overflow"))?;
    Ok(Changeset::new().put(FieldRef::<I, i64>::new("expires_at"), expires))
}

/// The body of `accept_invite`: check the invitation on its **locked** row, mark it used, and
/// return the changeset of the new account.
///
/// The router verifies the signed link first. The body then finds the invitation by the digest of
/// the token and locks the row. So two accepts with one link give one account: the second waits
/// for the lock and finds the invitation used. A used, revoked, expired or unknown invitation is
/// one `422` keyed `token` ([`is_invalid_token`]). The invitation is marked used in the same
/// transaction as the account, so a failed create (a taken email) leaves it open.
///
/// The email of the new account is the email of the invitation. It is not an argument, so no
/// request can pick another one. The body also sets the password hash (from `prepare`), the
/// confirmation time (the invitation proved the address) and whatever
/// [`InviteRecord::grant`] adds (a role).
///
/// Declare the action on the user model with `edges(none)` and `prepare = hash_new_password`, and
/// run it with [`run_accept_invite`].
///
/// # Errors
///
/// * `403` for an actor that is not `System`.
/// * A `422` keyed `token` for an invitation that does not work.
/// * `500` when the input has no `token` secret, or the action has no `prepare`.
pub async fn accept_invite<I>(ctx: &ActionContext<'_, '_>) -> Result<Changeset<I::User>>
where
    I: InviteRecord,
    I::User: ConfirmableUser,
{
    require_system(ctx, ACCEPT_INVITE)?;
    let token = ctx.secret("token").ok_or_else(|| {
        Error::internal(
            "the input of `accept_invite` has no `token` secret \
             (use `onrush::auth::input::AcceptInvite`)",
        )
    })?;
    let hash = ctx.prepared::<NewPasswordHash>()?;
    let digest = tokens::digest(token.expose());
    let digest_of = || FieldRef::<I, Option<String>>::new("token_digest");
    let mut tx = ctx.unscoped_tx().await;
    // The digest is unique to one invitation, but it is read before the lock: lock the row, then
    // read it again and decide on that copy.
    let Some(found) = tx
        .query::<I>()
        .filter(digest_of().eq(digest.as_str()))
        .first()
        .await?
    else {
        return Err(invalid_token());
    };
    let Some(id) = found.rush_key() else {
        return Err(invalid_token());
    };
    let Some(invite) = tx.fetch_locked::<I>(id).await? else {
        return Err(invalid_token());
    };
    let now = ctx.now();
    let current = invite.token_digest().is_some_and(|stored| {
        onrush_core::crypto::constant_time_eq(stored.as_bytes(), digest.as_bytes())
    });
    let live = current
        && invite.accepted_at().is_none()
        && invite.revoked_at().is_none()
        && invite.expires_at() > now;
    if !live {
        return Err(invalid_token());
    }
    // Used in the same transaction as the account. The app's hook does not judge this write.
    tx.update_with_skipping_hook::<I>(
        id,
        Changeset::new().put(FieldRef::<I, Option<i64>>::new("accepted_at"), now),
    )
    .await?;
    drop(tx);
    let account = Changeset::new()
        .put(
            FieldRef::<I::User, String>::new(<I::User as AuthUser>::IDENTITY_FIELD),
            invite.email().to_string(),
        )
        .put(password_hash::<I::User>(), hash.hash.clone())
        // The invitation went to this address, and the link proved that the holder reads it.
        .put(FieldRef::<I::User, Option<i64>>::new("confirmed_at"), now);
    Ok(invite.grant(account))
}

/// The body of `revoke`: withdraw an invitation that nobody has used.
///
/// Declare it on the invite model as a member action:
/// `async fn revoke(&self, ctx: &ActionContext) -> Result<Changeset<Self>>`. Who may run it is the
/// `#[policy]` of the app (the default for an actor-aware model is the sender). A revoked
/// invitation stays on the row, so the list shows it. A second revoke changes nothing. The time of
/// the revoke is read from the clock of the app (`ctx.now()`).
///
/// # Errors
///
/// A `422` keyed `invite` for an invitation that was already used.
pub fn revoke_invite<I: InviteRecord>(
    invite: &I,
    ctx: &ActionContext<'_, '_>,
) -> Result<Changeset<I>> {
    if invite.accepted_at().is_some() {
        let mut errors = ValidationErrors::new();
        errors.add("invite", "has already been used");
        return Err(Error::Validation(errors));
    }
    if invite.revoked_at().is_some() {
        return Ok(Changeset::unchanged());
    }
    Ok(Changeset::new()
        .put(FieldRef::<I, Option<i64>>::new("revoked_at"), ctx.now())
        .skipping_validate_hook())
}

/// Run the declared `invite` action as `actor` and return the new invitation row.
///
/// `actor` is the person who invites (read it with `conn.actor().await`: it carries the roles).
/// The action runs through the scope of the actor: the create rule, the owner stamp and the
/// `#[policy(action = invite)]` of the app all apply. `params` holds the declared arguments (the
/// email, and the columns of your own).
///
/// This creates the row only. To mail the link, call [`send_invite`](crate::send_invite) with the
/// row. The router page `POST /invite` does both.
///
/// # Errors
///
/// `403` (or `404` for a refusal that hides itself) when the policy refuses. A `422` for an invalid
/// email. `500` when `I` declares no `invite` action.
pub async fn run_invite<I>(
    repo: &Repo,
    actor: &Actor,
    params: &BTreeMap<String, String>,
) -> Result<I>
where
    I: InviteRecord + Actions,
{
    if !declares::<I>(INVITE) {
        return Err(Error::internal(format!(
            "`{}` declares no `invite` action (see `onrush::auth::actions`)",
            I::resource_schema().name
        )));
    }
    repo.as_actor(*actor)
        .run_collection_with_args(
            CollectionActionRef::<I, I>::with_edges(INVITE, Edges::NONE),
            params,
        )
        .await
}

/// Run the declared `accept_invite` action as `System` and return the new user.
///
/// The caller owns the gate: it verified the **signed** token and applied the rate limit
/// ([`invite_routes_with`](crate::invite_routes_with) does both). The password is hashed once,
/// outside the transaction, and only if the input is valid.
///
/// # Errors
///
/// * A `422` keyed `token` ([`is_invalid_token`]) for an invitation that is used, revoked,
///   expired or unknown.
/// * A `422` keyed `password` for a password that breaks the input bounds.
/// * A `422` keyed `email` (`has already been taken`) when an account with the invited address
///   exists (a user model with one unique column). The invitation stays open then.
/// * `503` when the password queue is full. `500` when the user model declares no
///   `accept_invite` action.
pub async fn run_accept_invite<I>(repo: &Repo, token: &str, password: &str) -> Result<I::User>
where
    I: InviteRecord,
    I::User: Actions,
{
    type U<I> = <I as InviteRecord>::User;
    if !declares::<U<I>>(ACCEPT_INVITE) {
        return Err(Error::internal(format!(
            "`{}` declares no `accept_invite` action (see `onrush::auth::actions`)",
            U::<I>::resource_schema().name
        )));
    }
    let mut params: BTreeMap<String, String> = [
        ("token".to_string(), token.to_string()),
        ("password".to_string(), password.to_string()),
    ]
    .into_iter()
    .collect();
    let out = repo
        .run_collection_with_args(
            CollectionActionRef::<U<I>, U<I>>::with_edges(ACCEPT_INVITE, Edges::NONE),
            &params,
        )
        .await;
    if let Some(spec) = U::<I>::__typed_specs()
        .iter()
        .find(|s| s.name == ACCEPT_INVITE)
    {
        spec.scrub_secrets(&mut params);
    }
    // A model with one unique column gives the keyed `422` for a taken email. A model with
    // several unique columns gives a `409`: the app decides what to show then.
    out
}

fn declares<U: Actions>(name: &str) -> bool {
    U::__typed_specs().iter().any(|s| s.name == name)
}

/// Whether `U` declares the action `reset_password`.
pub fn declares_reset_password<U: Actions>() -> bool {
    declares::<U>(RESET_PASSWORD)
}

/// Run the declared `reset_password` action as `System` and return the new `auth_version`.
///
/// The caller must have verified the **signed** token first (purpose, signature, expiry) and read
/// `user_id` from it. `Ok(None)` for a token that does not work and for a user that does not
/// exist: both give one reply. Any other error (a password that breaks the input bounds, a
/// `503` from a full password queue, a database error) is returned.
///
/// # Errors
///
/// `500` when `U` declares no `reset_password` action.
pub async fn run_reset_password<U>(
    repo: &Repo,
    user_id: U::Id,
    token: &str,
    password: &str,
) -> Result<Option<i64>>
where
    U: AuthUser + Actions,
{
    run_with::<U>(repo, user_id, token, password).await
}

async fn run_with<U>(
    repo: &Repo,
    user_id: U::Id,
    token: &str,
    password: &str,
) -> Result<Option<i64>>
where
    U: AuthUser + Actions,
{
    if !declares_reset_password::<U>() {
        return Err(Error::internal(format!(
            "`{}` declares no `reset_password` action (see `onrush::auth::actions`)",
            U::resource_schema().name
        )));
    }
    let mut params: BTreeMap<String, String> = [
        ("token".to_string(), token.to_string()),
        ("password".to_string(), password.to_string()),
    ]
    .into_iter()
    .collect();
    let action = ActionRef::<U>::new(RESET_PASSWORD);
    let out = repo.run_with_args(action, user_id, &params).await;
    // Our map is ours to wipe, on success and on error alike.
    if let Some(spec) = U::__typed_specs().iter().find(|s| s.name == RESET_PASSWORD) {
        spec.scrub_secrets(&mut params);
    }
    match out {
        Ok(user) => Ok(Some(user.auth_version())),
        Err(e) if is_invalid_token(&e) || e.status_code() == 404 => Ok(None),
        Err(e) => Err(e),
    }
}

/// Run the declared `confirm_email` action as `System` and return the confirmed user.
///
/// **This function checks no token.** It runs as `System` and confirms the address of any
/// `user_id` that you give it. First verify the **signed** token (purpose, signature, expiry),
/// then read `user_id` from that token. Never take `user_id` from the request.
/// `Ok(None)` for a user that does not exist.
///
/// # Errors
///
/// `500` when `U` declares no `confirm_email` action.
pub async fn run_confirm_email<U>(repo: &Repo, user_id: U::Id, token: &str) -> Result<Option<U>>
where
    U: ConfirmableUser + Actions,
{
    if !declares::<U>(CONFIRM_EMAIL) {
        return Err(Error::internal(format!(
            "`{}` declares no `confirm_email` action (see `onrush::auth::actions`)",
            U::resource_schema().name
        )));
    }
    let mut params: BTreeMap<String, String> = [("token".to_string(), token.to_string())]
        .into_iter()
        .collect();
    let out = repo
        .run_with_args(ActionRef::<U>::new(CONFIRM_EMAIL), user_id, &params)
        .await;
    if let Some(spec) = U::__typed_specs().iter().find(|s| s.name == CONFIRM_EMAIL) {
        spec.scrub_secrets(&mut params);
    }
    match out {
        Ok(user) => Ok(Some(user)),
        Err(e) if e.status_code() == 404 => Ok(None),
        Err(e) => Err(e),
    }
}

/// Run the declared `register` action as `System` and return the new user.
///
/// The caller owns the gate: it applies the peer and identity rate limits **before** it calls
/// this. It can also refuse a signed-in session (the router does not). `identity` goes in the
/// [`IDENTITY_FIELD`](AuthUser::IDENTITY_FIELD) column (`email` by default). The password is
/// hashed once, outside the transaction, and only if the input is valid.
///
/// A used identity is a `422` keyed on the identity field (`has already been taken`). So is any
/// other input error, with no value in it: the router shows the form again.
///
/// # Errors
///
/// `500` when `U` declares no `register` action. `503` when the password queue is full.
pub async fn run_register<U>(repo: &Repo, identity: &str, password: &str) -> Result<U>
where
    U: AuthUser + Actions,
{
    if !declares::<U>(REGISTER) {
        return Err(Error::internal(format!(
            "`{}` declares no `register` action (see `onrush::auth::actions`)",
            U::resource_schema().name
        )));
    }
    let mut params: BTreeMap<String, String> = [
        (U::IDENTITY_FIELD.to_string(), identity.to_string()),
        ("password".to_string(), password.to_string()),
    ]
    .into_iter()
    .collect();
    let out = repo
        .run_collection_with_args(
            CollectionActionRef::<U, U>::with_edges(REGISTER, Edges::NONE),
            &params,
        )
        .await;
    if let Some(spec) = U::__typed_specs().iter().find(|s| s.name == REGISTER) {
        spec.scrub_secrets(&mut params);
    }
    match out {
        Ok(user) => Ok(user),
        // The unique constraint is the guarantee: racing sign-ups cannot both win. A model with
        // one unique column gets the keyed `422` from the engine. A model with more unique
        // columns gets a `409`: map it only when the identity is the column that is taken, so
        // the conflict of another unique column is not reported as a used email.
        Err(e @ Error::Conflict(_)) => {
            let taken = repo
                .query::<U>()
                .with_trashed()
                .filter(FieldRef::<U, String>::new(U::IDENTITY_FIELD).eq(identity))
                .count()
                .await
                .unwrap_or(0);
            if taken > 0 {
                let mut errors = ValidationErrors::new();
                errors.add_keyed(U::IDENTITY_FIELD, "taken", vec![], "has already been taken");
                Err(Error::Validation(errors))
            } else {
                Err(e)
            }
        }
        Err(other) => Err(other),
    }
}

/// Run the declared `change_password` action for the signed-in user and return the new
/// `auth_version`.
///
/// `actor` is who asked (read it with `conn.actor()`). It must be [`Actor::User`] with this
/// `user_id`: any other user and an anonymous caller give one `404`. `System` is trusted and
/// passes. The action then runs as `System`, so the app's validate hook does not judge the write
/// (see the module docs).
///
/// **The caller applies the rate limit** (key it by the user id): this call is a password oracle.
/// After `Ok`, cycle the session at the returned version and call
/// [`notify_credential_revoked`](onrush_web::authz::notify_credential_revoked).
///
/// # Errors
///
/// * `404` for a caller that is not the row, and for a row that does not exist.
/// * A `422` keyed `current_password` for a wrong current password, or keyed `password` for a new
///   password that breaks the input bounds. Neither holds a value.
/// * `409` when a parallel change won. `503` when the password queue is full.
/// * `500` when `U` declares no `change_password` action.
pub async fn run_change_password<U>(
    repo: &Repo,
    actor: &Actor,
    user_id: U::Id,
    current_password: &str,
    new_password: &str,
) -> Result<i64>
where
    U: AuthUser + Actions,
{
    if !declares::<U>(CHANGE_PASSWORD) {
        return Err(Error::internal(format!(
            "`{}` declares no `change_password` action (see `onrush::auth::actions`)",
            U::resource_schema().name
        )));
    }
    let own: AnyId = user_id.into();
    if !actor.is_system() && actor.user_any_id() != Some(own) {
        return Err(Error::not_found(format!(
            "{} not found",
            U::resource_schema().name
        )));
    }
    let mut params: BTreeMap<String, String> = [
        ("current_password".to_string(), current_password.to_string()),
        ("password".to_string(), new_password.to_string()),
    ]
    .into_iter()
    .collect();
    let out = repo
        .run_with_args(ActionRef::<U>::new(CHANGE_PASSWORD), user_id, &params)
        .await;
    if let Some(spec) = U::__typed_specs()
        .iter()
        .find(|s| s.name == CHANGE_PASSWORD)
    {
        spec.scrub_secrets(&mut params);
    }
    out.map(|user| user.auth_version())
}

/// Run the declared `revoke_sessions` action as `System` and return the new `auth_version`.
///
/// The row is locked, so parallel calls each add one. The app's validate hook does not judge the
/// write. A missing user is a `404`.
///
/// # Errors
///
/// `500` when `U` declares no `revoke_sessions` action.
pub async fn run_revoke_sessions<U>(repo: &Repo, user_id: U::Id) -> Result<i64>
where
    U: AuthUser + Actions,
{
    if !declares_revoke_sessions::<U>() {
        return Err(Error::internal(format!(
            "`{}` declares no `revoke_sessions` action (see `onrush::auth::actions`)",
            U::resource_schema().name
        )));
    }
    let user = repo
        .run(ActionRef::<U>::new(REVOKE_SESSIONS), user_id)
        .await?;
    Ok(user.auth_version())
}

/// Whether `U` declares the action `revoke_sessions`.
pub fn declares_revoke_sessions<U: Actions>() -> bool {
    declares::<U>(REVOKE_SESSIONS)
}
