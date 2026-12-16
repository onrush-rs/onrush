//! An app that declares a `#[rush(validate = …)]` hook on its User model keeps every
//! onrush-auth flow that writes the user working: the framework's own server-side
//! compare-and-set writes (password reset, session revocation) must not trip the
//! `update_all` refusal for hooked resources, and the hook must not judge them.
use onrush_auth::actions as auth;
use onrush_auth::{AuthUser, revoke_sessions, tokens, verify_password};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, FieldRef, Repo, Resource, toasty};
use std::time::Duration;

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

#[derive(toasty::Model, Resource)]
#[rush(validate = user_rules)]
struct HookedAuthUser {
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
impl AuthUser for HookedAuthUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

#[tokio::test]
async fn revocation_without_a_declared_action_works_on_a_hooked_user() {
    let repo = Repo::builder()
        .register::<HookedAuthUser>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let user = repo
        .create_with::<HookedAuthUser>(
            Changeset::new()
                .put(HookedAuthUser::EMAIL, "someone@example.test")
                .put(HookedAuthUser::PASSWORD_HASH, "old")
                .put(
                    HookedAuthUser::PASSWORD_RESET_TOKEN_DIGEST,
                    tokens::digest("token"),
                )
                .put(HookedAuthUser::PASSWORD_RESET_SENT_AT, tokens::now_secs())
                .put(HookedAuthUser::AUTH_VERSION, 40i64),
        )
        .await
        .unwrap();

    // This model declares no `revoke_sessions` action, so the library's conditional update runs.
    assert_eq!(
        revoke_sessions::<HookedAuthUser>(&repo, user.id)
            .await
            .expect("logout-everywhere on a hooked user must not be refused"),
        41
    );
    let stored = repo
        .fetch::<HookedAuthUser>(user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.auth_version, Some(41));
}

/// The same contract when the app declares the token flows as actions (ADR 0003, slice 1): the
/// library bodies write without the app's hook, so a stored row that breaks an app rule still
/// resets its password and confirms its address.
#[derive(Clone, toasty::Model, Resource)]
#[table = "hooked_act_users"]
#[rush(validate = user_rules)]
struct HookedActUser {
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
impl AuthUser for HookedActUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}
impl onrush_auth::ConfirmableUser for HookedActUser {
    fn confirmed_at(&self) -> Option<i64> {
        self.confirmed_at
    }
}

#[onrush_orm::actions]
impl HookedActUser {
    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(
        &self,
        input: &onrush_auth::input::ResetPassword,
        ctx: &onrush_orm::ActionContext,
    ) -> onrush_orm::Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, Duration::from_secs(60)).await
    }

    /// Confirm the email address.
    #[action(edges(none))]
    async fn confirm_email(
        &self,
        input: &onrush_auth::input::ConfirmEmail,
        ctx: &onrush_orm::ActionContext,
    ) -> onrush_orm::Result<Changeset<Self>> {
        let _ = input;
        auth::confirm_email(self, ctx)
    }
}

#[tokio::test]
async fn the_token_actions_work_on_a_row_that_breaks_the_hook() {
    let repo = Repo::builder()
        .register::<HookedActUser>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let user = repo
        .create_with::<HookedActUser>(
            Changeset::new()
                .put(HookedActUser::EMAIL, "someone@example.test")
                .put(HookedActUser::PASSWORD_HASH, "old")
                .put(
                    HookedActUser::PASSWORD_RESET_TOKEN_DIGEST,
                    tokens::digest("token"),
                )
                .put(HookedActUser::PASSWORD_RESET_SENT_AT, tokens::now_secs()),
        )
        .await
        .unwrap();
    // The app tightened its rule after the row was stored: the row now breaks the hook.
    repo.query::<HookedActUser>()
        .filter(onrush_orm::FieldRef::<HookedActUser, Uuid>::new("id").eq(user.id))
        .update_all_skipping_hook(
            Changeset::new().put(HookedActUser::EMAIL, "someone@example.invalid"),
        )
        .await
        .unwrap();
    // An ordinary update of that row is refused by the hook, even with the library's mark:
    // only the action engine honours it, and only for `System`.
    let refused = repo
        .update_with::<HookedActUser>(
            user.id,
            Changeset::new()
                .put(HookedActUser::PASSWORD_HASH, "x")
                .skipping_validate_hook(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 422, "{refused}");

    // The declared action, with a plain password.
    let version = auth::run_reset_password::<HookedActUser>(
        &repo,
        user.id,
        "token",
        "a long enough password",
    )
    .await
    .expect("a reset through the action must not be judged by the app's hook");
    assert_eq!(version, Some(1));

    // The confirmation.
    let confirmed = auth::run_confirm_email::<HookedActUser>(&repo, user.id, "any")
        .await
        .expect("a confirmation must not be judged by the app's hook")
        .unwrap();
    assert!(confirmed.confirmed_at.is_some());

    let stored = repo.fetch::<HookedActUser>(user.id).await.unwrap().unwrap();
    assert!(verify_password(
        "a long enough password",
        &stored.password_hash
    ));
    assert_eq!(stored.auth_version, Some(1));
    assert_eq!(stored.email, "someone@example.invalid");
}

/// Every onrush-auth bulk write targets an app-owned model (the user, its tokens,
/// passkeys, recovery codes), which may declare a validation hook; `update_all` would
/// refuse it with an internal error, breaking the flow. The MFA/passkey paths sit behind
/// features this test file does not build, so the rule is held by a source scan.
#[test]
fn no_auth_flow_uses_the_hook_refusing_update_all() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    let mut stack = vec![src];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    if line.contains(".update_all(") && !line.trim_start().starts_with("//") {
                        offenders.push(format!("{}:{}", path.display(), n + 1));
                    }
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "use update_all_skipping_hook for server-side writes: {offenders:?}"
    );
}
