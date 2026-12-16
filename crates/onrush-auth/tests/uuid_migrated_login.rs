//! U3: a user migrated by `migrate_ids::to_uuid` keeps working credentials. The old password
//! verifies, the TOTP factor passes (its secret is encrypted without the user id), the replay
//! ratchet still blocks a spent step, and a recovery code works once.
//!
//! The models are the generated-auth shape from `rush gen auth --id uuid` (the user with its
//! TOTP columns, and `{Name}RecoveryCode`); the old database is raw DDL in the shape toasty
//! wrote for `#[auto]` i64 keys.

use hmac::{Hmac, KeyInit, Mac};
use onrush_auth::mfa::{
    self, MfaUser, RecoveryCodeRecord, TotpUser, confirm_enrollment, consume_recovery_code,
    verify_and_consume_totp_code,
};
use onrush_auth::{AuthUser, authenticate, hash_password, tokens};
use onrush_orm::migrate_ids::{self, Options};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, toasty};
use sha1::Sha1;

const SECRET: &str = "u3-migrated-login-secret-key-base-0123456789abcdef0123456789abcdef";
const PASSWORD: &str = "correct horse battery staple";

#[derive(Clone, toasty::Model, Resource)]
#[table = "users"]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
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
    #[rush(private)]
    totp_secret_encrypted: Option<String>,
    #[rush(private)]
    totp_pending_secret_encrypted: Option<String>,
    #[rush(private)]
    totp_verified_at: Option<i64>,
    #[rush(private)]
    totp_last_used_step: Option<i64>,
}

impl AuthUser for User {
    fn password_hash(&self) -> &str {
        &self.password_hash
    }
    fn auth_version(&self) -> i64 {
        self.auth_version.unwrap_or(0)
    }
}

impl MfaUser for User {}

impl TotpUser for User {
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

#[derive(Clone, toasty::Model, Resource)]
#[table = "user_recovery_codes"]
struct UserRecoveryCode {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    #[rush(private)]
    code_hash: String,
    #[rush(private)]
    used_at: Option<i64>,
}

impl RecoveryCodeRecord for UserRecoveryCode {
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

/// The authenticator app: RFC 6238 over HMAC-SHA1.
fn totp_code(secret_base32: &str, unix_time: i64) -> String {
    let secret = data_encoding::BASE32_NOPAD
        .decode(secret_base32.as_bytes())
        .unwrap();
    let counter = (unix_time / 30) as u64;
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(&secret).unwrap();
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin = ((u32::from(hash[offset]) & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

/// What an enrolled account stores: the password hash, the encrypted TOTP secret, and the
/// hashed recovery codes. Produced by the real enrollment on a scratch uuid database.
struct Enrolled {
    password_hash: String,
    secret_encrypted: String,
    verified_at: i64,
    secret_base32: String,
    recovery_plain: Vec<String>,
    recovery_hashes: Vec<String>,
}

async fn enroll() -> Enrolled {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let user = repo
        .create_with::<User>(
            Changeset::new()
                .put(User::EMAIL, "scratch@example.com")
                .put(User::PASSWORD_HASH, hash_password(PASSWORD).unwrap()),
        )
        .await
        .unwrap();
    let enrollment = mfa::begin_enrollment::<User>(
        &repo,
        SECRET,
        user.id,
        PASSWORD,
        "App",
        "scratch@example.com",
    )
    .await
    .unwrap();
    let code = totp_code(&enrollment.secret_base32, tokens::now_secs());
    // The first factor of the account: no elevation is needed.
    let recovery_plain = match confirm_enrollment::<User, UserRecoveryCode, _>(
        &repo,
        &[SECRET],
        user.id,
        &code,
        false,
        async |_| Ok(false),
    )
    .await
    .unwrap()
    {
        mfa::ConfirmOutcome::Confirmed {
            codes,
            first_factor: true,
        } => codes,
        other => panic!("the first code confirms the enrollment: {other:?}"),
    };
    let user = repo.fetch_or_404::<User>(user.id).await.unwrap();
    let recovery_hashes = repo
        .list::<UserRecoveryCode>()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.code_hash)
        .collect();
    Enrolled {
        password_hash: user.password_hash.clone(),
        secret_encrypted: user.totp_secret_encrypted.clone().unwrap(),
        verified_at: user.totp_verified_at.unwrap(),
        secret_base32: enrollment.secret_base32,
        recovery_plain,
        recovery_hashes,
    }
}

#[tokio::test]
async fn a_migrated_user_logs_in_with_the_old_password_and_passes_totp() {
    let enrolled = enroll().await;
    let dir = onrush_test::unique_temp_dir("migrate-ids-login");
    std::fs::create_dir_all(&dir).unwrap();
    let (old, new) = (dir.join("old.db"), dir.join("new.db"));

    // The old i64 database, with the real credentials copied in.
    {
        let conn = rusqlite::Connection::open(&old).unwrap();
        conn.execute_batch(
            "CREATE TABLE users (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
             \"email\" TEXT NOT NULL, \"password_hash\" TEXT NOT NULL, \"confirmed_at\" BIGINT, \
             \"password_reset_token_digest\" TEXT, \"password_reset_sent_at\" BIGINT, \
             \"auth_version\" BIGINT, \"totp_secret_encrypted\" TEXT, \
             \"totp_pending_secret_encrypted\" TEXT, \"totp_verified_at\" BIGINT, \
             \"totp_last_used_step\" BIGINT);
             CREATE UNIQUE INDEX \"index_users_by_email\" ON \"users\" (\"email\");
             CREATE TABLE user_recovery_codes (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
             \"user_id\" BIGINT NOT NULL, \"code_hash\" TEXT NOT NULL, \"used_at\" BIGINT);",
        )
        .unwrap();
        // The ratchet sits a few steps behind, as for an account whose last login was earlier.
        let last_step = tokens::now_secs() / 30 - 5;
        conn.execute(
            "INSERT INTO users (id, email, password_hash, auth_version, totp_secret_encrypted, \
             totp_verified_at, totp_last_used_step) VALUES (42, 'old@example.com', ?1, 3, ?2, ?3, ?4)",
            rusqlite::params![
                enrolled.password_hash,
                enrolled.secret_encrypted,
                enrolled.verified_at,
                last_step
            ],
        )
        .unwrap();
        for hash in &enrolled.recovery_hashes {
            conn.execute(
                "INSERT INTO user_recovery_codes (user_id, code_hash) VALUES (42, ?1)",
                [hash],
            )
            .unwrap();
        }
    }

    migrate_ids::to_uuid(
        Repo::builder().register_all(),
        &old,
        &new,
        Options::new()
            .user_model::<User>()
            .reference::<UserRecoveryCode, User>("user_id"),
    )
    .await
    .unwrap();

    let repo = Repo::builder()
        .register_all()
        .connect(&format!("sqlite:{}", new.display()))
        .await
        .unwrap();
    repo.check_schema().await.unwrap();

    // The old password logs in; a wrong one does not.
    assert!(
        authenticate::<User>(&repo, "old@example.com", "wrong password")
            .await
            .unwrap()
            .is_none()
    );
    let user = authenticate::<User>(&repo, "old@example.com", PASSWORD)
        .await
        .unwrap()
        .expect("the old password still verifies");
    // Values, not ids, are copied: the revocation counter is the old one.
    assert_eq!(user.auth_version(), 3);

    // TOTP: a wrong code fails, the right one passes once, and the spent step is a replay.
    let right = totp_code(&enrolled.secret_base32, tokens::now_secs());
    let wrong = if right == "123456" {
        "654321"
    } else {
        "123456"
    };
    assert!(
        !verify_and_consume_totp_code::<User>(&repo, &[SECRET], user.id, wrong)
            .await
            .unwrap()
    );
    let code = totp_code(&enrolled.secret_base32, tokens::now_secs());
    assert!(
        verify_and_consume_totp_code::<User>(&repo, &[SECRET], user.id, &code)
            .await
            .unwrap(),
        "the migrated user passes TOTP with the secret enrolled before the migration"
    );
    assert!(
        !verify_and_consume_totp_code::<User>(&repo, &[SECRET], user.id, &code)
            .await
            .unwrap(),
        "the replay ratchet survived the migration"
    );

    // A recovery code (its row's user_id was rewritten) works once.
    let recovery = &enrolled.recovery_plain[0];
    assert!(
        consume_recovery_code::<UserRecoveryCode>(&repo, user.id, recovery)
            .await
            .unwrap()
    );
    assert!(
        !consume_recovery_code::<UserRecoveryCode>(&repo, user.id, recovery)
            .await
            .unwrap()
    );
    // Another user's id never matches the migrated codes.
    assert!(
        !consume_recovery_code::<UserRecoveryCode>(
            &repo,
            Uuid::now_v7(),
            &enrolled.recovery_plain[1]
        )
        .await
        .unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
