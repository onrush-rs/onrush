//! Signed, expiring, **single-use** tokens for email flows — password reset and
//! email confirmation links.
//!
//! ## The shape of a token
//!
//! [`issue`] produces `base64url(purpose:subject:expiry:nonce) . base64url(hmac)`:
//! an HMAC-SHA256 over the payload, keyed by the app's `secret_key_base` (the same
//! secret that signs sessions, but under a distinct MAC context so a session cookie
//! can never pass as a token or vice versa). [`verify_as`] checks the signature first
//! (constant-time), then the purpose and the embedded expiry, and returns the
//! `subject` the token was issued for. The token is URL-safe by construction, so it
//! can ride in a path segment (`/password/reset/{token}`).
//!
//! The **subject** is an id of any kind: an integer, or a `Uuid` in canonical lowercase
//! hyphenated form (the text [`AnyId`]'s `Display` writes). An integer subject produces
//! exactly the bytes earlier versions did, so links already sent keep verifying. Read it
//! back with the kind you issued: [`verify_as`]/[`verify_any_as`] give any [`RecordId`] (`::<Uuid>`, the
//! default, or `::<i64>`) and are `None` for a token of another kind.
//!
//! ## Single use: the digest dance
//!
//! A signature can prove *authenticity* and *freshness*, but not that a token
//! hasn't been used before — that needs server state. rush uses the same pattern
//! Rails does: store a **SHA-256 digest** of the most recently issued token on the
//! user row (`password_reset_token_digest` + `password_reset_sent_at`), and clear
//! it when the token is consumed.
//!
//! - **Single use**: consuming the token clears the digest, so a replay finds
//!   nothing to match.
//! - **Newest wins**: issuing a new token overwrites the digest, invalidating any
//!   older link still sitting in an inbox.
//! - **A database leak yields no usable tokens**: only the digest is stored; the
//!   token itself exists once, in the email.
//! - **Server-side expiry**: `sent_at` bounds the token's life from the server's
//!   clock, independent of the expiry signed *into* the token.
//!
//! Issue side ([`issue`] + [`digest`]), then verify side ([`verify_as`] +
//! [`digest_is_current`]):
//!
//! ```ignore
//! // Issuing (e.g. POST /password/reset):
//! let token = tokens::issue(state.secret(), "password_reset", user.id, ttl);
//! let cs = Changeset::new()
//!     .put(User::PASSWORD_RESET_TOKEN_DIGEST, tokens::digest(&token))
//!     .put(User::PASSWORD_RESET_SENT_AT, tokens::now_secs());
//! repo.update_with::<User>(user.id, cs).await?;
//! // …email the link carrying `token`…
//!
//! // Consuming (e.g. POST /password/reset/{token}):
//! let Some(uid) = tokens::verify_any_as::<Uuid>(&state.secrets(), "password_reset", &token) else { /* invalid */ };
//! let user = repo.fetch::<User>(uid).await?.expect("the user exists");
//! if !tokens::digest_is_current(&token, user.password_reset_token_digest.as_deref(),
//!                               user.password_reset_sent_at, ttl) { /* used, replaced, or stale */ }
//! // …consume: set the new password AND clear both columns in one update…
//! ```
//!
//! This module is deliberately storage-free — the app owns the two columns (the
//! generator emits them on the `User`), this module owns the cryptography.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use onrush_core::crypto::constant_time_eq;
use onrush_core::{AnyId, RecordId};

/// Seconds since the Unix epoch — the timestamp to `put` into `…_sent_at` /
/// `confirmed_at` columns, so the issue and verify sides share one clock.
///
/// Re-exported from [`onrush_core::crypto`] rather than implemented here, so this
/// crate, the session layer and the generated app code all read the epoch the same
/// way. The generator emits `tokens::now_secs()` into scaffolded apps, so this path
/// stays public and stable.
pub use onrush_core::crypto::now_secs_i64 as now_secs;

type HmacSha256 = Hmac<Sha256>;

/// Domain separation for the MAC: tokens are signed with the same
/// `secret_key_base` as sessions, so the MAC input is prefixed with a context
/// string sessions never use — a signed session cookie can't be replayed as a
/// token (or the other way around), even though the key is shared.
const MAC_CONTEXT: &str = "onrush-auth.token.v1:";

/// Issue a signed token for `purpose` (e.g. `"password_reset"`), tied to
/// `subject` (a user id of any kind, or any record id you sign) and expiring `ttl` from now. The result is URL-safe (base64url),
/// so it can be embedded directly in a link's path segment.
///
/// Each token carries a random nonce, so two tokens issued in the same second
/// are still distinct — which keeps the [`digest`] of the *latest* token
/// unambiguous when enforcing single use.
pub fn issue(secret: &str, purpose: &str, subject: impl Into<AnyId>, ttl: Duration) -> String {
    let subject: AnyId = subject.into();
    let exp = now_secs().saturating_add(ttl.as_secs() as i64);
    let nonce = {
        use rand::Rng;
        let mut bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut bytes);
        URL_SAFE_NO_PAD.encode(bytes)
    };
    let payload = URL_SAFE_NO_PAD.encode(format!("{purpose}:{subject}:{exp}:{nonce}"));
    let mac = sign(secret, &payload);
    format!("{payload}.{mac}")
}

/// Verify a token's signature, purpose, and expiry; return the `subject` it was issued for,
/// read as the key type `K` (`i64`, `Uuid` or an app newtype). The result is `None` for anything
/// invalid: bad signature, wrong purpose, expired, malformed, or a subject of another kind.
/// A uuid token through `verify_as::<i64>` and an integer token through `verify_as::<Uuid>` both
/// fail, so a link can never be redeemed as a different record than the one it was issued for.
/// The signature is checked first (in constant time), so a forged token learns nothing from
/// how far parsing got.
///
/// **This alone is not single use**: pair it with [`digest_is_current`] against
/// the stored digest column.
pub fn verify_as<K: RecordId>(secret: &str, purpose: &str, token: &str) -> Option<K> {
    let (payload, mac) = token.split_once('.')?;
    let expected = sign(secret, payload);
    if !constant_time_eq(expected.as_bytes(), mac.as_bytes()) {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    // Parse from the right so a purpose may itself contain `:`.
    let mut parts = decoded.rsplitn(4, ':');
    let _nonce = parts.next()?;
    let exp: i64 = parts.next()?.parse().ok()?;
    let subject: AnyId = parts.next()?.parse().ok()?;
    let token_purpose = parts.next()?;
    if token_purpose != purpose {
        return None;
    }
    if now_secs() >= exp {
        return None;
    }
    K::try_from(subject).ok()
}

/// Like [`verify_as`], but tries each secret in order (current first). This is the token
/// sibling of the session layer's `SECRET_KEY_BASE` rotation: links issued under
/// the previous secret keep working while it stays in the ring. Use with
/// `AppState::secrets()`.
pub fn verify_any_as<K: RecordId>(secrets: &[&str], purpose: &str, token: &str) -> Option<K> {
    secrets
        .iter()
        .find_map(|s| verify_as::<K>(s, purpose, token))
}

/// [`verify_any_as::<Uuid>`](verify_any_as), then, for a link signed before the app moved to
/// uuid ids (U3), the integer subject translated through `onrush_id_map` to the uuid of the
/// `R` row it named.
///
/// The signature, purpose and expiry checks are the existing ones and the token format is
/// unchanged; only the subject is translated, so a forged, expired or wrong-purpose token
/// is `None` and so is an integer subject the map does not know (or a database that was
/// never migrated). A uuid token is accepted as it is and never touches the map. Keep
/// `secret_key_base` across the move: the old MACs have to verify.
///
/// This alone is not single use: pair it with [`digest_is_current`].
pub async fn verify_any_or_legacy<R: onrush_orm::Resource<Id = onrush_orm::uuid::Uuid>>(
    repo: &onrush_orm::Repo,
    secrets: &[&str],
    purpose: &str,
    token: &str,
) -> onrush_orm::Result<Option<onrush_orm::uuid::Uuid>> {
    if let Some(id) = verify_any_as::<onrush_orm::uuid::Uuid>(secrets, purpose, token) {
        return Ok(Some(id));
    }
    match verify_any_as::<i64>(secrets, purpose, token) {
        Some(old) => onrush_orm::migrate_ids::legacy_id::<R>(repo, old).await,
        None => Ok(None),
    }
}

/// The SHA-256 digest of a token, base64url-encoded — what gets **stored** on the
/// user row. Storing the digest (never the token) means a database leak doesn't
/// hand out live reset links.
pub fn digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

/// The single-use check: does `token` match the stored digest, and was it sent
/// within `ttl` (by the **server's** clock, via the stored `sent_at`)?
///
/// `false` when the digest column is empty (token already consumed), when the
/// digest doesn't match (a newer token has replaced this one), or when `sent_at`
/// is missing or older than `ttl`. The comparison is constant-time.
pub fn digest_is_current(
    token: &str,
    stored_digest: Option<&str>,
    sent_at: Option<i64>,
    ttl: Duration,
) -> bool {
    let (Some(stored), Some(sent)) = (stored_digest, sent_at) else {
        return false;
    };
    if now_secs().saturating_sub(sent) > ttl.as_secs() as i64 {
        return false;
    }
    constant_time_eq(digest(token).as_bytes(), stored.as_bytes())
}

/// base64url HMAC-SHA256 of `payload` under `secret`, in the token MAC context.
fn sign(secret: &str, payload: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(MAC_CONTEXT.as_bytes());
    mac.update(payload.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "tokens-test-secret-key-base-000000000000";

    #[test]
    fn issue_verify_round_trip() {
        let token = issue(SECRET, "password_reset", 42, Duration::from_secs(3600));
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", &token), Some(42));
        // URL-safe: no characters that need escaping in a path segment.
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        );
    }

    #[test]
    fn wrong_purpose_secret_or_tamper_is_rejected() {
        let token = issue(SECRET, "password_reset", 42, Duration::from_secs(3600));
        // A confirmation endpoint must not accept a reset token.
        assert_eq!(verify_as::<i64>(SECRET, "email_confirm", &token), None);
        // A different secret must not verify.
        assert_eq!(
            verify_as::<i64>("other-secret", "password_reset", &token),
            None
        );
        // Flipping any character breaks the MAC.
        let mut tampered = token.clone();
        let flipped = if tampered.starts_with('A') { "B" } else { "A" };
        tampered.replace_range(0..1, flipped);
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", &tampered), None);
        // Garbage shapes never panic.
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", ""), None);
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", "a.b.c"), None);
        assert_eq!(
            verify_as::<i64>(SECRET, "password_reset", "no-dot-here"),
            None
        );
    }

    #[test]
    fn expired_tokens_are_rejected() {
        // ttl 0 → exp == now → `now >= exp` rejects immediately.
        let token = issue(SECRET, "password_reset", 7, Duration::ZERO);
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", &token), None);
        // A still-live token verifies.
        let live = issue(SECRET, "password_reset", 7, Duration::from_secs(60));
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", &live), Some(7));
    }

    #[test]
    fn verify_any_supports_secret_rotation() {
        let token = issue("old-secret", "password_reset", 9, Duration::from_secs(60));
        // Current secret first, previous second — the rotation ring shape.
        assert_eq!(
            verify_any_as::<i64>(&[SECRET, "old-secret"], "password_reset", &token),
            Some(9)
        );
        assert_eq!(
            verify_any_as::<i64>(&[SECRET], "password_reset", &token),
            None
        );
    }

    #[test]
    fn digest_dance_enforces_single_use_and_newest_wins() {
        let ttl = Duration::from_secs(3600);
        let token = issue(SECRET, "password_reset", 1, ttl);
        let stored = digest(&token);
        let sent = now_secs();

        // Fresh and matching → current.
        assert!(digest_is_current(&token, Some(&stored), Some(sent), ttl));
        // Consumed (columns cleared) → no longer current.
        assert!(!digest_is_current(&token, None, None, ttl));
        // Replaced by a newer token → the old one no longer matches.
        let newer = issue(SECRET, "password_reset", 1, ttl);
        assert!(!digest_is_current(
            &token,
            Some(&digest(&newer)),
            Some(sent),
            ttl
        ));
        // Stale by the server clock, even though the digest matches.
        let long_ago = sent - 7200;
        assert!(!digest_is_current(
            &token,
            Some(&stored),
            Some(long_ago),
            ttl
        ));
    }

    #[test]
    fn tokens_are_unique_per_issue() {
        // Same purpose, user, and second — the nonce still distinguishes them, so
        // "newest wins" is well-defined.
        let a = issue(SECRET, "password_reset", 1, Duration::from_secs(60));
        let b = issue(SECRET, "password_reset", 1, Duration::from_secs(60));
        assert_ne!(a, b);
        assert_ne!(digest(&a), digest(&b));
    }

    // The storage half of the digest dance, against a real model: the generated
    // columns are written with `Changeset::put` and **cleared with `None`** on
    // consumption — this pins the `put(None) → NULL` bridge the generated reset
    // flow depends on.
    #[tokio::test]
    async fn digest_columns_set_and_clear_through_the_changeset() {
        use onrush_orm::{Changeset, Repo, Resource, toasty};

        #[derive(Clone, toasty::Model, Resource)]
        struct User {
            #[key]
            #[auto]
            id: onrush_orm::uuid::Uuid,
            #[unique]
            #[rush(required)]
            email: String,
            #[rush(private)]
            password_reset_token_digest: Option<String>,
            #[rush(private)]
            password_reset_sent_at: Option<i64>,
        }

        let repo = Repo::builder()
            .register::<User>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        let mut params = std::collections::BTreeMap::new();
        params.insert("email".to_string(), "ada@example.com".to_string());
        let user: User = repo
            .create_with::<User>(Changeset::new().cast(&params, User::EMAIL))
            .await
            .unwrap();
        assert!(user.password_reset_token_digest.is_none());

        // Issue: store the digest + sent_at.
        let ttl = Duration::from_secs(3600);
        let token = issue(SECRET, "password_reset", user.id, ttl);
        let user: User = repo
            .update_with::<User>(
                user.id,
                Changeset::new()
                    .put(User::PASSWORD_RESET_TOKEN_DIGEST, digest(&token))
                    .put(User::PASSWORD_RESET_SENT_AT, now_secs()),
            )
            .await
            .unwrap();
        assert!(digest_is_current(
            &token,
            user.password_reset_token_digest.as_deref(),
            user.password_reset_sent_at,
            ttl
        ));

        // Consume: clear both columns with `None` — the token dies with them.
        let user: User = repo
            .update_with::<User>(
                user.id,
                Changeset::new()
                    .put(User::PASSWORD_RESET_TOKEN_DIGEST, None::<String>)
                    .put(User::PASSWORD_RESET_SENT_AT, None::<i64>),
            )
            .await
            .unwrap();
        assert!(user.password_reset_token_digest.is_none());
        assert!(user.password_reset_sent_at.is_none());
        assert!(!digest_is_current(
            &token,
            user.password_reset_token_digest.as_deref(),
            user.password_reset_sent_at,
            ttl
        ));
    }

    #[test]
    fn a_session_cookie_cannot_pass_as_a_token() {
        // Both are `base64url(payload).base64url(hmac)` under the same secret; the
        // MAC context is what keeps them in separate universes.
        let session = onrush_web::Session::empty();
        session.put("user_id", "1");
        let cookie = session.sign(SECRET);
        assert_eq!(verify_as::<i64>(SECRET, "password_reset", &cookie), None);
    }

    // --- K8 goldens: bytes minted by the v0.17.0 code (4c85fab) -------------------------------
    //
    // Minted from a `git archive` export of the base with a fixed secret and a far-future expiry
    // (year 2343). Emailed links stay valid for up to a year, so these must verify forever.

    const GOLDEN_SECRET: &str = "k8-golden-secret-key-base-0000000000000000";
    const GOLDEN_RESET_42: &str = "cGFzc3dvcmRfcmVzZXQ6NDI6MTE3OTIyMzc4NDA6cFdSTkVLZTdrLW5rOXd0WjQzT0pmZw.O7sVQc8k6L5PIeN0U68hNlOJi5GqGJR5_54DT7zrXJA";
    const GOLDEN_CONFIRM_42: &str = "ZW1haWxfY29uZmlybTo0MjoxMTc5MjIzNzg0MDplVWRWTzkzY2lGSVpDLWhRWW9YYXZB.-LvFroh04c5lzBMddT36Hc7L2oRJycinjQd1Pz5oXbQ";

    #[test]
    fn golden_tokens_minted_by_v0_17_still_verify() {
        assert_eq!(
            verify_as::<i64>(GOLDEN_SECRET, "password_reset", GOLDEN_RESET_42),
            Some(42)
        );
        assert_eq!(
            verify_any_as::<i64>(
                &["other", GOLDEN_SECRET],
                "email_confirm",
                GOLDEN_CONFIRM_42
            ),
            Some(42)
        );
        // Purpose and secret still bind.
        assert_eq!(
            verify_as::<i64>(GOLDEN_SECRET, "email_confirm", GOLDEN_RESET_42),
            None
        );
        assert_eq!(
            verify_as::<i64>("other", "password_reset", GOLDEN_RESET_42),
            None
        );
    }

    #[test]
    fn golden_payload_is_purpose_subject_expiry_nonce() {
        // The payload text itself is frozen too: purpose:{subject}:{exp}:{nonce}.
        let (payload, _) = GOLDEN_RESET_42.split_once('.').unwrap();
        let text = String::from_utf8(URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        assert_eq!(text, "password_reset:42:11792237840:pWRNEKe7k-nk9wtZ43OJfg");
    }

    #[test]
    fn an_i64_issue_still_writes_the_v0_17_payload() {
        let token = issue(GOLDEN_SECRET, "password_reset", 42, Duration::from_secs(60));
        let (payload, _) = token.split_once('.').unwrap();
        let text = String::from_utf8(URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        let mut parts = text.splitn(4, ':');
        assert_eq!(parts.next(), Some("password_reset"));
        assert_eq!(parts.next(), Some("42"));
    }

    #[test]
    fn a_uuid_subject_never_verifies_as_an_i64() {
        // A validly signed token whose subject is a uuid: the i64 reader must not coerce it.
        let exp = now_secs() + 3600;
        let payload = URL_SAFE_NO_PAD.encode(format!(
            "password_reset:0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60:{exp}:nonce"
        ));
        let token = format!("{payload}.{}", sign(GOLDEN_SECRET, &payload));
        assert_eq!(
            verify_as::<i64>(GOLDEN_SECRET, "password_reset", &token),
            None
        );
        assert_eq!(
            verify_any_as::<i64>(&[GOLDEN_SECRET], "password_reset", &token),
            None
        );
    }

    /// A validly signed token for `subject`, bypassing `issue` (which only writes canonical text).
    fn signed_with_subject(subject: &str) -> String {
        let exp = now_secs() + 3600;
        let payload = URL_SAFE_NO_PAD.encode(format!("password_reset:{subject}:{exp}:nonce"));
        format!("{payload}.{}", sign(GOLDEN_SECRET, &payload))
    }

    #[test]
    fn only_the_canonical_uuid_text_is_a_uuid_subject() {
        use onrush_core::uuid::Uuid;
        let canonical = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
        for spelling in [
            "0190F3B0-7C41-7A52-8F4E-3B1C2D4E5F60",
            "0190f3b07c417a528f4e3b1c2d4e5f60",
            "{0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60}",
            "urn:uuid:0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60",
            " 0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60",
            "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60 ",
        ] {
            let token = signed_with_subject(spelling);
            assert_eq!(
                verify_as::<Uuid>(GOLDEN_SECRET, "password_reset", &token),
                None,
                "{spelling:?} is no canonical uuid"
            );
            assert_eq!(
                verify_as::<i64>(GOLDEN_SECRET, "password_reset", &token),
                None
            );
        }
        let token = signed_with_subject(canonical);
        assert_eq!(
            verify_as::<Uuid>(GOLDEN_SECRET, "password_reset", &token),
            Some(canonical.parse().unwrap())
        );
    }
}
