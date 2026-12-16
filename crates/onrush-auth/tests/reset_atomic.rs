use onrush_auth::actions::{self as auth, run_reset_password};
use onrush_auth::{AuthUser, input, tokens, verify_password};
use onrush_orm::{ActionContext, Changeset, Repo, Resource, Result, actions, toasty};
use std::{sync::Arc, time::Duration};

// i64 on purpose (U1b i64 subject): the i64 reset race; its uuid twin is `uuid_reset_atomic`.
#[derive(toasty::Model, Resource)]
struct AuditResetUser {
    #[key]
    #[auto]
    id: i64,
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
impl AuthUser for AuditResetUser {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

#[actions]
impl AuditResetUser {
    /// Set a new password with a reset link.
    #[action(edges(none), prepare = auth::hash_new_password)]
    async fn reset_password(
        &self,
        input: &input::ResetPassword,
        ctx: &ActionContext,
    ) -> Result<Changeset<Self>> {
        let _ = input;
        auth::reset_password(self, ctx, Duration::from_secs(60)).await
    }
}

const NEW_PASSWORD: &str = "new-password-for-the-claimant";

async fn exercise(url: &str) {
    let repo = Repo::builder()
        .register::<AuditResetUser>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let user = repo
        .create_with::<AuditResetUser>(
            Changeset::new()
                .put(
                    AuditResetUser::EMAIL,
                    format!("reset-{}@example.test", tokens::now_secs()),
                )
                .put(AuditResetUser::PASSWORD_HASH, "old")
                .put(
                    AuditResetUser::PASSWORD_RESET_TOKEN_DIGEST,
                    tokens::digest("token"),
                )
                .put(AuditResetUser::PASSWORD_RESET_SENT_AT, tokens::now_secs())
                .put(AuditResetUser::AUTH_VERSION, 40i64),
        )
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(12));
    let mut calls = Vec::new();
    for n in 0..12 {
        let (repo, barrier, id) = (repo.clone(), barrier.clone(), user.id);
        calls.push(tokio::spawn(async move {
            barrier.wait().await;
            run_reset_password::<AuditResetUser>(&repo, id, "token", &format!("{NEW_PASSWORD}-{n}"))
                .await
                .unwrap()
        }));
    }
    let mut wins = Vec::new();
    for call in calls {
        if let Some(version) = call.await.unwrap() {
            wins.push(version);
        }
    }
    assert_eq!(wins, vec![41]);
    let stored = repo
        .fetch::<AuditResetUser>(user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.auth_version, Some(41));
    // The winner's password is stored as an Argon2 hash. It is one of the twelve candidates.
    assert!(
        (0..12).any(|n| verify_password(&format!("{NEW_PASSWORD}-{n}"), &stored.password_hash)),
        "the winner's password must be the stored hash"
    );
    assert!(stored.password_reset_token_digest.is_none());
    assert!(stored.password_reset_sent_at.is_none());
    for (token, sent_at) in [
        ("replaced", tokens::now_secs()),
        ("token", tokens::now_secs() - 120),
    ] {
        repo.update_with::<AuditResetUser>(
            user.id,
            Changeset::new()
                .put(
                    AuditResetUser::PASSWORD_RESET_TOKEN_DIGEST,
                    tokens::digest(token),
                )
                .put(AuditResetUser::PASSWORD_RESET_SENT_AT, sent_at),
        )
        .await
        .unwrap();
        assert!(
            run_reset_password::<AuditResetUser>(&repo, user.id, "token", NEW_PASSWORD)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        repo.fetch::<AuditResetUser>(user.id)
            .await
            .unwrap()
            .unwrap()
            .auth_version,
        Some(41)
    );
    repo.purge::<AuditResetUser>(user.id).await.unwrap();
}
#[tokio::test]
async fn sqlite_i64_reset_has_exactly_one_claimant() {
    // Toasty 0.12 stores an `#[auto]` i64 key in 8 bytes on SQLite, so the race runs there too.
    let dir = onrush_test::unique_temp_dir("reset-atomic");
    std::fs::create_dir_all(&dir).unwrap();
    exercise(&format!("sqlite:{}", dir.join("reset.db").display())).await;
    let _ = std::fs::remove_dir_all(dir);
}
#[tokio::test]
#[ignore = "release gate: requires real PostgreSQL and onrush-orm/postgres feature"]
async fn postgres_reset_has_exactly_one_claimant() {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is required for this release gate");
    assert!(
        url.starts_with("postgres://") || url.starts_with("postgresql://"),
        "the PostgreSQL release gate requires a PostgreSQL URL"
    );
    exercise(&url).await;
}
