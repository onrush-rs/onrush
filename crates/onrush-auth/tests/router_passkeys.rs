//! ADR 0003, slice 5: the passkey routes of the library router (`passkey_routes_with`), end to
//! end through `onrush_test::TestClient` with a **software authenticator**.
//!
//! The authenticator (`support/fake_authenticator.rs`, shared with the unit tests of
//! `passkey.rs`) makes a real P-256 key and signs real registrations and assertions, so the real
//! `webauthn-rs` verification runs (origin, RP id, signature, sign count). These tests prove:
//!
//! * the register ceremony (password first), and the challenge ceremony that elevates the session;
//! * the session cycles when a passkey elevates it;
//! * a wrong origin, a replayed assertion and a stranger's assertion never elevate;
//! * the cross-factor gate: a passkey-only account is not exempt, so a password alone cannot add
//!   a TOTP device or another passkey over it;
//! * the first passkey of an account with no factor elevates the session that registers it;
//! * the write step decides the first-factor exemption again under the user-row lock, so a
//!   factor that a parallel request commits after the snapshot still needs elevation;
//! * the right assertion clears the challenge budget, and failures still count;
//! * the last factor cannot be removed, and a removal needs elevation;
//! * `keep_last_factor` leaves TOTP on when no passkey exists, and allows its removal when one does;
//! * a foreign passkey id reads back like a missing one;
//! * the begin routes are rate-limited;
//! * turning TOTP off keeps the passkeys, and a passkey-only account has nothing to turn off;
//! * the ceremony scripts carry the CSP nonce of the request.

#![cfg(feature = "passkeys")]

use std::time::Duration;

// Names that the included authenticator reads from its parent module.
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use onrush_auth::RateLimiter;
use onrush_auth::passkey::{
    CreationChallengeResponse, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse,
};
use onrush_auth::router::AuthConfig;
use onrush_test::TestClient;
use serde_json::{Value, json};

mod fake_authenticator {
    include!("support/fake_authenticator.rs");
}
use fake_authenticator::FakeAuthenticator;

mod router_app;
use router_app::{ORIGIN, RP_ID, RPasskey, RRecoveryCode, RUser, passkey_harness_with};

const EMAIL: &str = "ada@example.com";
const PASSWORD: &str = "correct horse battery";
const ELEVATED_PAGE: &str = "/settings/security";

fn roomy() -> AuthConfig {
    AuthConfig::new().mfa_limiter(RateLimiter::new(100, Duration::from_secs(900)))
}

async fn sign_up(client: &TestClient, email: &str) {
    client
        .post_form("/register", &[("email", email), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

async fn log_in(client: &TestClient) {
    client
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

/// Run the register ceremony over HTTP with `fake`: the password form, `begin`, the device, then
/// `finish`. Returns the `finish` response.
async fn register_passkey(
    client: &TestClient,
    fake: &FakeAuthenticator,
    nickname: &str,
) -> onrush_test::TestResponse {
    let begin = client
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": PASSWORD }),
        )
        .await;
    begin.assert_ok();
    let options: CreationChallengeResponse = serde_json::from_value(begin.json()).unwrap();
    let credential: RegisterPublicKeyCredential = fake.register(&options, ORIGIN, RP_ID, 0);
    client
        .post_json(
            "/mfa/passkeys/register/finish",
            &json!({ "nickname": nickname, "credential": serde_json::to_value(&credential).unwrap() }),
        )
        .await
}

/// The `begin` of a challenge, and the device's answer to it.
async fn assertion(
    client: &TestClient,
    fake: &FakeAuthenticator,
    origin: &str,
    counter: u32,
) -> Value {
    let begin = client
        .post_json("/mfa/challenge/passkey/begin", &json!({}))
        .await;
    begin.assert_ok();
    let options: RequestChallengeResponse = serde_json::from_value(begin.json()).unwrap();
    let credential: PublicKeyCredential = fake.authenticate(&options, origin, RP_ID, counter);
    serde_json::to_value(&credential).unwrap()
}

/// A passkey-only account: signed up, one passkey registered, no TOTP. Returns the client, the
/// authenticator and the harness.
async fn passkey_only() -> (TestClient, FakeAuthenticator, router_app::Harness) {
    let h = passkey_harness_with(roomy()).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;
    let fake = FakeAuthenticator::new();
    let resp = register_passkey(&client, &fake, "Laptop").await;
    resp.assert_ok();
    assert_eq!(resp.json()["ok"], true);
    (client, fake, h)
}

async fn passkey_rows(h: &router_app::Harness) -> Vec<RPasskey> {
    h.state.repo().list::<RPasskey>().await.unwrap()
}

#[tokio::test]
async fn a_passkey_registers_and_then_elevates_a_new_login_and_the_session_cycles() {
    let (client, fake, h) = passkey_only().await;
    let rows = passkey_rows(&h).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].nickname, "Laptop");

    // The management page lists it with a rename and a remove form.
    client
        .get("/mfa/passkeys")
        .await
        .assert_ok()
        .assert_text_contains("Laptop");

    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    // A login alone is not elevated, and a passkey-only account reaches the challenge form (no
    // redirect loop to /mfa/enroll).
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
    client
        .get("/mfa/challenge")
        .await
        .assert_ok()
        .assert_text_contains("Use a passkey instead");

    let before = client.cookie("_rush_session");
    let credential = assertion(&client, &fake, ORIGIN, 1).await;
    let resp = client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await;
    resp.assert_ok();
    assert_eq!(resp.json()["ok"], true);
    assert_eq!(resp.json()["redirect"], "/dashboard");
    assert_ne!(
        before,
        client.cookie("_rush_session"),
        "a passkey that elevates must cycle the session"
    );
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_ok()
        .assert_text_contains(EMAIL);
    // The sign count moved on the row.
    assert_eq!(passkey_rows(&h).await[0].sign_count, Some(1));
}

#[tokio::test]
async fn an_assertion_for_the_wrong_origin_never_elevates() {
    let (client, fake, _h) = passkey_only().await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    let credential = assertion(&client, &fake, "https://evil.example", 1).await;
    let resp = client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await;
    resp.assert_status(401);
    assert_eq!(resp.json()["ok"], false);
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn a_replayed_assertion_is_refused() {
    let (client, fake, _h) = passkey_only().await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    let credential = assertion(&client, &fake, ORIGIN, 1).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_ok();

    // A second login replays the same bytes with no new `begin`: the ceremony is single-use.
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_status(401);
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
    // And a fresh `begin` with a stale counter (a cloned key) is refused too.
    let stale = assertion(&client, &fake, ORIGIN, 1).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &stale)
        .await
        .assert_status(401);
}

#[tokio::test]
async fn another_accounts_passkey_cannot_answer_my_challenge() {
    let (client, _fake, h) = passkey_only().await;
    // A second account with its own device.
    let other = h.client();
    sign_up(&other, "grace@example.com").await;
    let other_fake = FakeAuthenticator::new();
    register_passkey(&other, &other_fake, "Phone")
        .await
        .assert_ok();

    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    // The begin of the first account lists only its own credential, so the stranger's device
    // signs a challenge the server will not accept for this account.
    let credential = assertion(&client, &other_fake, ORIGIN, 1).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_status(401);
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn a_password_alone_cannot_register_a_factor_over_a_passkey_only_account() {
    let (_client, _fake, h) = passkey_only().await;
    // The attacker holds only the password: a second session on the same account.
    let attacker = h.client();
    log_in(&attacker).await;

    // The bug that the gate closes: a TOTP-only check reads `totp_verified_at == None` for a
    // passkey-only account and exempts it. Every route must demand the challenge instead.
    attacker
        .get("/mfa/enroll")
        .await
        .assert_redirect("/mfa/challenge");
    let resp = attacker
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_redirect("/mfa/challenge");
    attacker
        .post_form("/mfa/enroll/confirm", &[("code", "000000")])
        .await
        .assert_redirect("/mfa/challenge");
    attacker
        .get("/mfa/passkeys/register")
        .await
        .assert_redirect("/mfa/challenge");
    attacker
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": PASSWORD }),
        )
        .await
        .assert_redirect("/mfa/challenge");
    // `finish` is gated too, so a stolen password cannot complete a registration it could not
    // begin (the body does not even need to be valid: the gate answers first).
    let fake = FakeAuthenticator::new();
    let credential = {
        // A registration made in the victim's session would be the attacker's own device.
        let own = h.client();
        sign_up(&own, "mallory@example.com").await;
        let begin = own
            .post_json(
                "/mfa/passkeys/register/begin",
                &json!({ "password": PASSWORD }),
            )
            .await;
        let options: CreationChallengeResponse = serde_json::from_value(begin.json()).unwrap();
        serde_json::to_value(fake.register(&options, ORIGIN, RP_ID, 0)).unwrap()
    };
    attacker
        .post_json(
            "/mfa/passkeys/register/finish",
            &json!({ "nickname": "Attacker", "credential": credential }),
        )
        .await
        .assert_redirect("/mfa/challenge");
    assert_eq!(passkey_rows(&h).await.len(), 1, "no second passkey exists");
}

#[tokio::test]
async fn the_last_factor_cannot_be_removed_even_when_elevated() {
    let (client, fake, h) = passkey_only().await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    let credential = assertion(&client, &fake, ORIGIN, 1).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_ok();

    let key = passkey_rows(&h).await[0].id;
    let resp = client
        .post_form(&format!("/mfa/passkeys/{key}/remove"), &[])
        .await;
    resp.assert_redirect("/mfa/passkeys");
    client
        .follow_redirect(&resp)
        .await
        .assert_text_contains("last remaining two-factor credential");
    assert_eq!(passkey_rows(&h).await.len(), 1);

    // With a second passkey the first may go.
    let second = FakeAuthenticator::new();
    register_passkey(&client, &second, "Phone")
        .await
        .assert_ok();
    assert_eq!(passkey_rows(&h).await.len(), 2);
    client
        .post_form(&format!("/mfa/passkeys/{key}/remove"), &[])
        .await
        .assert_redirect("/mfa/passkeys");
    assert_eq!(passkey_rows(&h).await.len(), 1);
}

#[tokio::test]
async fn a_removal_needs_an_elevated_session() {
    let (_registering, _fake, h) = passkey_only().await;
    // A new login is not elevated: a second registration is refused by the gate.
    let client = h.client();
    log_in(&client).await;
    client
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": PASSWORD }),
        )
        .await
        .assert_redirect("/mfa/challenge");
    // Seed a second row directly so a removal would be allowed by the last-factor rule alone.
    let first = passkey_rows(&h).await[0].id;
    h.state
        .repo()
        .create_with::<RPasskey>(
            onrush_orm::Changeset::new()
                .put(RPasskey::USER_ID, first_user(&h).await)
                .put(RPasskey::CREDENTIAL_ID, "second")
                .put(RPasskey::CREDENTIAL_STATE, "{}")
                .put(RPasskey::NICKNAME, "Phone")
                .put(RPasskey::CREATED_AT, 0i64),
        )
        .await
        .unwrap();
    client
        .post_form(&format!("/mfa/passkeys/{first}/remove"), &[])
        .await
        .assert_redirect("/mfa/challenge");
    assert_eq!(passkey_rows(&h).await.len(), 2, "nothing was removed");
}

async fn first_user(h: &router_app::Harness) -> onrush_orm::uuid::Uuid {
    h.state
        .repo()
        .find_by_column::<RUser>("email", EMAIL)
        .await
        .unwrap()
        .unwrap()
        .id
}

#[tokio::test]
async fn another_accounts_passkey_reads_back_like_a_missing_one() {
    let (_owner, _fake, h) = passkey_only().await;
    let stranger = h.client();
    sign_up(&stranger, "grace@example.com").await;
    let key = passkey_rows(&h).await[0].id;

    let rename = stranger
        .post_form(
            &format!("/mfa/passkeys/{key}/rename"),
            &[("nickname", "pwned")],
        )
        .await;
    rename.assert_redirect("/mfa/passkeys");
    stranger
        .follow_redirect(&rename)
        .await
        .assert_text_contains("no longer exists");
    stranger
        .post_form(&format!("/mfa/passkeys/{key}/remove"), &[])
        .await
        .assert_redirect("/mfa/passkeys");
    let gone = onrush_orm::uuid::Uuid::now_v7();
    let missing = stranger
        .post_form(
            &format!("/mfa/passkeys/{gone}/rename"),
            &[("nickname", "x")],
        )
        .await;
    missing.assert_redirect("/mfa/passkeys");

    let rows = passkey_rows(&h).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].nickname, "Laptop",
        "the foreign rename changed nothing"
    );
}

#[tokio::test]
async fn a_wrong_password_starts_no_ceremony_and_the_begin_routes_are_limited() {
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = passkey_harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;

    let wrong = client
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": "definitely not it" }),
        )
        .await;
    wrong.assert_status(401);
    // The first call spent one try, this one spends the second, the third is locked.
    client
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": "still not it" }),
        )
        .await
        .assert_status(401);
    client
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": PASSWORD }),
        )
        .await
        .assert_status(429);

    // The challenge `begin` has its own bucket, so a hostile co-session cannot churn the
    // ceremony state of the account without bound.
    for _ in 0..2 {
        client
            .post_json("/mfa/challenge/passkey/begin", &json!({}))
            .await
            .assert_status(404);
    }
    client
        .post_json("/mfa/challenge/passkey/begin", &json!({}))
        .await
        .assert_status(429);
    // Nothing was stored.
    assert!(passkey_rows(&h).await.is_empty());
}

// ---- turning TOTP off, and the CSP nonce ----

#[tokio::test]
async fn a_passkey_only_account_has_no_totp_to_turn_off() {
    let (client, _fake, _h) = passkey_only().await;
    client
        .get("/mfa/disable")
        .await
        .assert_redirect("/mfa/enroll");
    client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/mfa/enroll");
}

/// A TOTP code the way an authenticator app makes it.
fn totp_code(secret_base32: &str, unix_time: i64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let secret = data_encoding::BASE32_NOPAD
        .decode(secret_base32.as_bytes())
        .unwrap();
    let counter = (unix_time / 30) as u64;
    let mut mac = <Hmac<sha1::Sha1> as KeyInit>::new_from_slice(&secret).unwrap();
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin = ((u32::from(hash[offset]) & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

#[tokio::test]
async fn turning_totp_off_keeps_the_passkeys() {
    let (client, fake, h) = passkey_only().await;
    // Elevate with the passkey, then add TOTP from the elevated session.
    let credential = assertion(&client, &fake, ORIGIN, 1).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_ok();
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_ok();
    let html = resp.text().to_string();
    let start = html.find("<code>").unwrap() + "<code>".len();
    let secret = html[start..start + html[start..].find("</code>").unwrap()].to_string();
    client
        .post_form(
            "/mfa/enroll/confirm",
            &[("code", &totp_code(&secret, onrush_auth::tokens::now_secs()))],
        )
        .await
        .assert_ok();

    client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    let row = h
        .state
        .repo()
        .find_by_column::<RUser>("email", EMAIL)
        .await
        .unwrap()
        .unwrap();
    assert!(row.totp_verified_at.is_none());
    assert_eq!(passkey_rows(&h).await.len(), 1);

    // The passkey still elevates a new login, and it is still the last factor.
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    let credential = assertion(&client, &fake, ORIGIN, 2).await;
    client
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_ok();
    client.get(ELEVATED_PAGE).await.assert_ok();
    let key = passkey_rows(&h).await[0].id;
    client
        .post_form(&format!("/mfa/passkeys/{key}/remove"), &[])
        .await
        .assert_redirect("/mfa/passkeys");
    assert_eq!(passkey_rows(&h).await.len(), 1);
}

#[tokio::test]
async fn the_ceremony_scripts_carry_the_csp_nonce_of_the_request() {
    let h = router_app::passkey_harness_with_csp(roomy()).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;
    // No factor yet, so the register page needs no elevation.
    let page = client.get("/mfa/passkeys/register").await;
    page.assert_ok();
    assert!(
        page.text()
            .contains(format!("<script nonce=\"{}\">", router_app::CSP_NONCE).as_str()),
        "{}",
        page.text()
    );
    assert!(!page.text().contains("<script>\n"), "a bare inline script");

    let fake = FakeAuthenticator::new();
    register_passkey(&client, &fake, "Laptop").await.assert_ok();
    let page = client.get("/mfa/challenge").await;
    page.assert_ok()
        .assert_text_contains("Use a passkey instead");
    assert!(
        page.text()
            .contains(format!("<script nonce=\"{}\">", router_app::CSP_NONCE).as_str())
    );
    assert!(!page.text().contains("<script>\n"), "a bare inline script");
    // The list of passkeys is a security state: never cached.
    assert_eq!(
        client.get("/mfa/passkeys").await.header("cache-control"),
        Some("no-store")
    );
}

// ---- the first passkey elevates; the challenge budget; keep_last_factor ----

#[tokio::test]
async fn the_first_passkey_elevates_the_session_that_registers_it() {
    let h = passkey_harness_with(roomy()).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;
    // A fresh account is not elevated and holds no factor.
    let before = client.cookie("_rush_session");
    register_passkey(&client, &FakeAuthenticator::new(), "Laptop")
        .await
        .assert_ok();
    assert_ne!(before, client.cookie("_rush_session"), "the session cycles");
    // Property: the elevated-only route opens without a challenge.
    client.get(ELEVATED_PAGE).await.assert_ok();

    // A second registration on an elevated session needs no new elevation.
    register_passkey(&client, &FakeAuthenticator::new(), "Phone")
        .await
        .assert_ok();
    client.get(ELEVATED_PAGE).await.assert_ok();
    assert_eq!(passkey_rows(&h).await.len(), 2);

    // Another session of the same account is not elevated by it.
    let other = h.client();
    log_in(&other).await;
    other
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn right_passkey_assertions_never_spend_the_challenge_budget_but_failures_do() {
    // Budget of 2: each ceremony spends one `begin`, so three good ceremonies would lock.
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = passkey_harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;
    let fake = FakeAuthenticator::new();
    register_passkey(&client, &fake, "Laptop").await.assert_ok();
    for counter in 1..=5 {
        client
            .submit("delete", "/logout", &[])
            .await
            .assert_redirect("/login");
        log_in(&client).await;
        let credential = assertion(&client, &fake, ORIGIN, counter).await;
        let resp = client
            .post_json("/mfa/challenge/passkey/finish", &credential)
            .await;
        resp.assert_ok();
        assert_eq!(resp.json()["ok"], true);
    }
    // Failures still count: two failed ceremonies lock the next `begin`.
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    for counter in 6..=7 {
        let credential = assertion(&client, &fake, "https://evil.example", counter).await;
        client
            .post_json("/mfa/challenge/passkey/finish", &credential)
            .await
            .assert_status(401);
    }
    client
        .post_json("/mfa/challenge/passkey/begin", &json!({}))
        .await
        .assert_status(429);
}

/// A passkey account that then adds TOTP, elevated. Returns the client and the harness.
async fn passkey_and_totp(
    config: AuthConfig,
) -> (TestClient, FakeAuthenticator, router_app::Harness) {
    let h = passkey_harness_with(config).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;
    let fake = FakeAuthenticator::new();
    register_passkey(&client, &fake, "Laptop").await.assert_ok();
    enrol_totp(&client).await;
    (client, fake, h)
}

/// Enrol and confirm TOTP from a session that may do it (a first factor, or an elevated one).
async fn enrol_totp(client: &TestClient) {
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_ok();
    let html = resp.text().to_string();
    let start = html.find("<code>").unwrap() + "<code>".len();
    let secret = html[start..start + html[start..].find("</code>").unwrap()].to_string();
    client
        .post_form(
            "/mfa/enroll/confirm",
            &[("code", &totp_code(&secret, onrush_auth::tokens::now_secs()))],
        )
        .await
        .assert_ok();
}

#[tokio::test]
async fn keep_last_factor_asks_for_a_passkey_before_totp_goes() {
    let h = passkey_harness_with(roomy().keep_last_factor(true)).await;
    let client = h.client();
    sign_up(&client, EMAIL).await;
    // TOTP is the only factor. This mount offers passkeys, so the refusal points at them.
    enrol_totp(&client).await;
    for resp in [
        client.get("/mfa/disable").await,
        client
            .post_form("/mfa/disable", &[("password", PASSWORD)])
            .await,
    ] {
        resp.assert_status(403)
            .assert_text_contains("Add a passkey before you turn it off.");
        assert!(!resp.text().contains("Current password"));
    }
    // After the user adds a passkey, the same session may turn TOTP off.
    register_passkey(&client, &FakeAuthenticator::new(), "Laptop")
        .await
        .assert_ok();
    client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    assert_eq!(passkey_rows(&h).await.len(), 1);
}

#[tokio::test]
async fn keep_last_factor_allows_turning_totp_off_while_a_passkey_remains() {
    let (client, _fake, h) = passkey_and_totp(roomy().keep_last_factor(true)).await;
    client
        .get("/mfa/disable")
        .await
        .assert_ok()
        .assert_text_contains("Current password");
    client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    assert_eq!(passkey_rows(&h).await.len(), 1);
}

#[tokio::test]
async fn keep_last_factor_keeps_the_last_passkey_when_no_totp_exists() {
    // The passkey route already refuses the last factor. The setting must not loosen it.
    let (client, _fake, h) = {
        let h = passkey_harness_with(roomy().keep_last_factor(true)).await;
        let client = h.client();
        sign_up(&client, EMAIL).await;
        let fake = FakeAuthenticator::new();
        register_passkey(&client, &fake, "Laptop").await.assert_ok();
        (client, fake, h)
    };
    let key = passkey_rows(&h).await[0].id;
    client
        .post_form(&format!("/mfa/passkeys/{key}/remove"), &[])
        .await
        .assert_redirect("/mfa/passkeys");
    assert_eq!(passkey_rows(&h).await.len(), 1);
}

// ---- the last-factor race ----

/// How many accounts race a TOTP disable against the removal of the last passkey through the
/// routes. Against the 0.25 code (a removal that trusted a TOTP snapshot), an early round ends
/// with no factor on PostgreSQL. The disable route spends Argon2 time before its transaction, so
/// the removal nearly always commits first: this loop does not prove the user-row lock. The
/// `*_waits_for_*` tests below force the interleaving that only the lock excludes.
const LAST_FACTOR_ROUNDS: usize = 24;

/// One account with TOTP and exactly one passkey, and two elevated sessions of it.
async fn totp_and_one_passkey(
    h: &router_app::Harness,
    email: &str,
) -> (TestClient, TestClient, onrush_orm::uuid::Uuid) {
    let first = h.client();
    sign_up(&first, email).await;
    let fake = FakeAuthenticator::new();
    register_passkey(&first, &fake, "Laptop").await.assert_ok();
    enrol_totp(&first).await;
    // The second session logs in and elevates with the passkey.
    let second = h.client();
    second
        .post_form("/login", &[("email", email), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    let credential = assertion(&second, &fake, ORIGIN, 1).await;
    second
        .post_json("/mfa/challenge/passkey/finish", &credential)
        .await
        .assert_ok();
    let key = h
        .state
        .repo()
        .list::<RPasskey>()
        .await
        .unwrap()
        .into_iter()
        .max_by_key(|p| p.id)
        .unwrap()
        .id;
    (first, second, key)
}

/// How many confirmed factors the account of `email` holds.
async fn factors_of(h: &router_app::Harness, email: &str) -> usize {
    let user = h
        .state
        .repo()
        .find_by_column::<RUser>("email", email)
        .await
        .unwrap()
        .unwrap();
    let passkeys = h
        .state
        .repo()
        .list::<RPasskey>()
        .await
        .unwrap()
        .into_iter()
        .filter(|p| p.user_id == user.id)
        .count();
    passkeys + usize::from(user.totp_verified_at.is_some())
}

async fn race_disable_against_removal(config: AuthConfig, keep: bool) {
    // Many accounts share one test peer: lift the per-peer limit of the router.
    let config = config.peer_limit(onrush_web::ratelimit::RateLimit::new(
        100_000,
        Duration::from_secs(60),
    ));
    let h = passkey_harness_with(config).await;
    let mut ended_with_none = 0;
    for round in 0..LAST_FACTOR_ROUNDS {
        let email = format!("race{round}@example.com");
        let (first, second, key) = totp_and_one_passkey(&h, &email).await;
        let (first, second) = (std::sync::Arc::new(first), std::sync::Arc::new(second));
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let disable = {
            let (client, barrier) = (first.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                client
                    .post_form("/mfa/disable", &[("password", PASSWORD)])
                    .await
                    .status()
            })
        };
        let remove = {
            let (client, barrier) = (second.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                client
                    .post_form(&format!("/mfa/passkeys/{key}/remove"), &[])
                    .await
                    .status()
            })
        };
        let (disable, remove) = (disable.await.unwrap(), remove.await.unwrap());
        let left = factors_of(&h, &email).await;
        if left == 0 {
            ended_with_none += 1;
            if keep {
                panic!(
                    "round {round}: no factor left (disable answered {disable}, \
                     removal answered {remove})"
                );
            }
        }
    }
    // Without `keep_last_factor`, the disable may legitimately leave no factor when it runs
    // after the removal; the point of the loop is that the test never crashes or deadlocks.
    let _ = ended_with_none;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabling_totp_and_removing_the_last_passkey_in_parallel_keep_a_factor() {
    race_disable_against_removal(roomy().keep_last_factor(true), true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_race_without_keep_last_factor_never_deadlocks_or_fails() {
    race_disable_against_removal(roomy(), false).await;
}

// ---- the user-row lock, with a forced interleaving ----

/// The account of `email`.
async fn user_of(h: &router_app::Harness, email: &str) -> RUser {
    h.state
        .repo()
        .find_by_column::<RUser>("email", email)
        .await
        .unwrap()
        .unwrap()
}

/// A removal that starts while a disable holds the lock must wait for it, then see TOTP off and
/// keep the last passkey. Without the lock, the removal reads TOTP as confirmed and deletes the
/// passkey that the disable already counted, so the account ends with no factor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_waits_for_a_disable_that_holds_the_user_row() {
    let h = passkey_harness_with(roomy()).await;
    let email = "interleave-disable@example.com";
    let (_first, _second, key) = totp_and_one_passkey(&h, email).await;
    let user = user_of(&h, email).await;
    let repo = h.state.repo().clone();
    let (read, has_read) = tokio::sync::oneshot::channel::<()>();
    let disable = {
        let (repo, user) = (repo.clone(), user.clone());
        tokio::spawn(async move {
            let id = user.id;
            onrush_auth::mfa::disable_totp_keeping_factor::<RUser, RRecoveryCode, _>(
                &repo,
                &user,
                async move |tx| {
                    let has = onrush_auth::passkey::has_passkey_in_tx::<RPasskey>(tx, id).await?;
                    // The disable has counted the passkey. Let the removal start now.
                    let _ = read.send(());
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(has)
                },
            )
            .await
        })
    };
    has_read.await.unwrap();
    let removed =
        onrush_auth::passkey::remove_unless_last_factor::<RUser, RPasskey>(&repo, user.id, key)
            .await
            .unwrap();
    let outcome = disable.await.unwrap().unwrap();
    assert!(
        matches!(outcome, onrush_auth::mfa::DisableOutcome::Disabled(_)),
        "the disable ran first: {outcome:?}"
    );
    assert!(
        !removed,
        "the removal must see TOTP off and keep the last passkey"
    );
    assert_eq!(factors_of(&h, email).await, 1);
}

/// The mirror: a disable that starts while a removal holds the lock must wait for it, then see no
/// passkey and refuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disable_waits_for_a_removal_that_holds_the_user_row() {
    let h = passkey_harness_with(roomy()).await;
    let email = "interleave-remove@example.com";
    let (_first, _second, key) = totp_and_one_passkey(&h, email).await;
    let user = user_of(&h, email).await;
    let repo = h.state.repo().clone();
    let id = user.id;
    // Hold the user-row lock as the removal does, delete the passkey, and wait before the commit.
    let (locked, has_locked) = tokio::sync::oneshot::channel::<()>();
    let remove = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.transaction(async |tx| {
                tx.lock_row::<RUser>(id).await?;
                let _ = locked.send(());
                tokio::time::sleep(Duration::from_millis(300)).await;
                tx.destroy::<RPasskey>(key).await
            })
            .await
        })
    };
    has_locked.await.unwrap();
    let outcome = onrush_auth::mfa::disable_totp_keeping_factor::<RUser, RRecoveryCode, _>(
        &repo,
        &user,
        async |tx| onrush_auth::passkey::has_passkey_in_tx::<RPasskey>(tx, id).await,
    )
    .await
    .unwrap();
    assert!(remove.await.unwrap().unwrap());
    assert_eq!(outcome, onrush_auth::mfa::DisableOutcome::LastFactor);
    assert_eq!(factors_of(&h, email).await, 1);
}

// ---- the first-factor exemption, decided under the user-row lock ----

/// Start a TOTP enrolment (the password form) and return the pending secret.
async fn begin_totp(client: &TestClient) -> String {
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_ok();
    let html = resp.text().to_string();
    let start = html.find("<code>").unwrap() + "<code>".len();
    html[start..start + html[start..].find("</code>").unwrap()].to_string()
}

/// Start a passkey ceremony and let `fake` answer it. The `finish` body is returned unsent.
async fn begin_passkey(client: &TestClient, fake: &FakeAuthenticator) -> Value {
    let begin = client
        .post_json(
            "/mfa/passkeys/register/begin",
            &json!({ "password": PASSWORD }),
        )
        .await;
    begin.assert_ok();
    let options: CreationChallengeResponse = serde_json::from_value(begin.json()).unwrap();
    let credential: RegisterPublicKeyCredential = fake.register(&options, ORIGIN, RP_ID, 0);
    json!({ "nickname": "Racer", "credential": serde_json::to_value(&credential).unwrap() })
}

/// What a parallel request commits as the first factor while this one waits.
#[derive(Clone, Copy)]
enum FirstFactor {
    Passkey,
    Totp,
}

/// The lock that a parallel request holds while it confirms a first factor: locked, the factor
/// written, not committed yet. [`Self::commit`] lets it commit.
struct HeldFactor {
    release: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl HeldFactor {
    /// Lock the user row of `id` the way a request that confirms a first factor does, and write
    /// the factor. Returns once the lock is held and the factor is written.
    async fn hold(
        h: &router_app::Harness,
        id: onrush_orm::uuid::Uuid,
        factor: FirstFactor,
    ) -> Self {
        let repo = h.state.repo().clone();
        let (locked, has_locked) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            repo.transaction(async |tx| {
                tx.lock_row::<RUser>(id).await?;
                match factor {
                    FirstFactor::Passkey => {
                        tx.create_with::<RPasskey>(
                            onrush_orm::Changeset::new()
                                .put(RPasskey::USER_ID, id)
                                .put(RPasskey::CREDENTIAL_ID, "held-by-the-other-request")
                                .put(RPasskey::CREDENTIAL_STATE, "{}")
                                .put(RPasskey::NICKNAME, "Other")
                                .put(RPasskey::CREATED_AT, 0i64),
                        )
                        .await?;
                    }
                    FirstFactor::Totp => {
                        tx.update_with_skipping_hook::<RUser>(
                            id,
                            onrush_orm::Changeset::new()
                                .put(RUser::TOTP_VERIFIED_AT, onrush_auth::tokens::now_secs()),
                        )
                        .await?;
                    }
                }
                let _ = locked.send(());
                let _ = released.await;
                Ok(())
            })
            .await
            .unwrap();
        });
        has_locked.await.unwrap();
        Self { release, task }
    }

    /// Commit the factor and wait for the commit.
    async fn commit(self) {
        let _ = self.release.send(());
        self.task.await.unwrap();
    }
}

/// Whether the harness runs on PostgreSQL.
fn on_postgres() -> bool {
    std::env::var("TEST_DATABASE_URL").is_ok_and(|url| url.starts_with("postgres"))
}

/// Wait until another connection waits for a row lock. Only PostgreSQL shows this
/// (`pg_locks`). There, the request has loaded its snapshot and waits in the write step, so
/// the interleaving is exact. SQLite serializes the request behind the held write lock before
/// its snapshot, so there the call returns at once and the test checks only the outcome.
async fn until_a_request_waits_for_the_lock(h: &router_app::Harness) {
    if !on_postgres() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let mut conn = h.state.repo().db().connection().await.unwrap();
        let rows = toasty::sql::query("SELECT pid FROM pg_locks WHERE NOT granted")
            .column_types([toasty::stmt::Type::I32])
            .exec(&mut conn)
            .await
            .unwrap();
        drop(conn);
        if !rows.is_empty() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the request never waited for the user-row lock"
        );
        tokio::task::yield_now().await;
    }
}

/// A non-elevated session confirms TOTP while a parallel request commits a first factor. The
/// snapshot of the request shows no factor. The write must see the factor under the lock and
/// refuse. Without the re-check, the account ends with two factors and a session that never
/// passed a challenge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_totp_confirmation_waits_for_a_first_factor_and_then_needs_elevation() {
    let h = passkey_harness_with(roomy()).await;
    let email = "enrol-lock-totp@example.com";
    let session = std::sync::Arc::new(h.client());
    sign_up(&session, email).await;
    let secret = begin_totp(&session).await;
    let id = user_of(&h, email).await.id;
    let held = HeldFactor::hold(&h, id, FirstFactor::Passkey).await;
    // The request loads its snapshot while the other request holds the lock, so it sees no
    // factor. Then it waits for the lock in the write step.
    let code = totp_code(&secret, onrush_auth::tokens::now_secs());
    let request = {
        let session = session.clone();
        tokio::spawn(async move {
            session
                .post_form("/mfa/enroll/confirm", &[("code", &code)])
                .await
        })
    };
    until_a_request_waits_for_the_lock(&h).await;
    held.commit().await;
    let resp = request.await.unwrap();
    resp.assert_redirect("/mfa/challenge");
    assert!(
        user_of(&h, email).await.totp_verified_at.is_none(),
        "the refused confirmation wrote nothing"
    );
    assert_eq!(factors_of(&h, email).await, 1);
    session
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

/// The same for a passkey registration, while a parallel request confirms TOTP.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_passkey_registration_waits_for_a_first_factor_and_then_needs_elevation() {
    let h = passkey_harness_with(roomy()).await;
    let email = "enrol-lock-passkey@example.com";
    let session = std::sync::Arc::new(h.client());
    sign_up(&session, email).await;
    let body = begin_passkey(&session, &FakeAuthenticator::new()).await;
    let id = user_of(&h, email).await.id;
    let held = HeldFactor::hold(&h, id, FirstFactor::Totp).await;
    let request = {
        let session = session.clone();
        tokio::spawn(async move {
            session
                .post_json("/mfa/passkeys/register/finish", &body)
                .await
        })
    };
    until_a_request_waits_for_the_lock(&h).await;
    held.commit().await;
    let resp = request.await.unwrap();
    resp.assert_redirect("/mfa/challenge");
    assert!(passkey_rows(&h).await.is_empty(), "no passkey was stored");
    assert_eq!(factors_of(&h, email).await, 1);
    session
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

/// With no parallel factor, the first one still goes through and elevates the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_true_first_factor_still_passes_the_locked_check_and_elevates() {
    let h = passkey_harness_with(roomy()).await;
    let session = h.client();
    sign_up(&session, "enrol-lock-first@example.com").await;
    enrol_totp(&session).await;
    session.get(ELEVATED_PAGE).await.assert_ok();
    assert_eq!(factors_of(&h, "enrol-lock-first@example.com").await, 1);
}

/// Two non-elevated sessions of one fresh account add a factor in parallel: one confirms TOTP,
/// the other registers a passkey. Exactly one may win, whatever the order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sessions_adding_a_first_factor_in_parallel_leave_one_factor() {
    let config = roomy().peer_limit(onrush_web::ratelimit::RateLimit::new(
        100_000,
        Duration::from_secs(60),
    ));
    let h = passkey_harness_with(config).await;
    for round in 0..12 {
        let email = format!("enrol-race{round}@example.com");
        let first = std::sync::Arc::new(h.client());
        sign_up(&first, &email).await;
        let second = std::sync::Arc::new(h.client());
        second
            .post_form("/login", &[("email", &email), ("password", PASSWORD)])
            .await
            .assert_redirect("/dashboard");
        let secret = begin_totp(&first).await;
        let body = begin_passkey(&second, &FakeAuthenticator::new()).await;
        let code = totp_code(&secret, onrush_auth::tokens::now_secs());
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let confirm = {
            let (client, barrier) = (first.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                client
                    .post_form("/mfa/enroll/confirm", &[("code", &code)])
                    .await
                    .status()
            })
        };
        let finish = {
            let (client, barrier) = (second.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                client
                    .post_json("/mfa/passkeys/register/finish", &body)
                    .await
                    .status()
            })
        };
        let (confirm, finish) = (confirm.await.unwrap(), finish.await.unwrap());
        assert_eq!(
            factors_of(&h, &email).await,
            1,
            "round {round}: confirm answered {confirm}, finish answered {finish}"
        );
    }
}
