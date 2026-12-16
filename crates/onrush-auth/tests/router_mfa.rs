//! ADR 0003, slice 5: the two-factor routes of the library router (`mfa_routes_with`), end to end
//! through `onrush_test::TestClient`.
//!
//! The user in `router_app` declares the TOTP columns and has **no handler code**. The tests
//! compute their own TOTP codes, as an authenticator app would. They prove these properties:
//!
//! * enrolment: password first, a pending secret, a first code that confirms it, ten recovery
//!   codes that show once;
//! * the second step: a new login is **not** elevated until a code (or a recovery code) passes;
//! * the session **cycles** when a second factor elevates it;
//! * a wrong, malformed, blank or replayed code gets one reply;
//! * a right code never spends the challenge budget, and failures still lock;
//! * `keep_last_factor` makes `/mfa/disable` refuse when TOTP is the only factor;
//! * the rate limit on the code step, the confirmation and the password check of enrolment;
//! * the gate: a session with only the password cannot enrol, confirm or replace a factor;
//! * no secret, recovery code, password or code value leaks into a page that must not show it;
//! * `/mfa/disable` needs an elevated session and the password, clears the factor and its codes,
//!   and signs out the other devices;
//! * parallel submits of one TOTP code, or of one recovery code, elevate one session.
//!
//! The `TEST_DATABASE_URL` database runs the same tests (CI's `postgres` job, one thread).

use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use onrush_auth::router::{AuthConfig, MFA_LOCKOUT_MESSAGE};
use onrush_auth::{RateLimiter, tokens};
use onrush_test::TestClient;
use sha1::Sha1;

mod router_app;
use router_app::{harness, harness_with};

const EMAIL: &str = "ada@example.com";
const PASSWORD: &str = "correct horse battery";
const ELEVATED_PAGE: &str = "/settings/security";

/// A TOTP code the way an authenticator app makes it (RFC 6238: HMAC-SHA1, six digits, a 30 s
/// step).
fn totp_code(secret_base32: &str, unix_time: i64) -> String {
    let secret = data_encoding::BASE32_NOPAD
        .decode(secret_base32.as_bytes())
        .expect("the enrolment page shows a base32 secret");
    let counter = (unix_time / 30) as u64;
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(&secret).expect("any key size");
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let bin = ((u32::from(hash[offset]) & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]);
    format!("{:06}", bin % 1_000_000)
}

/// Every `<code>..</code>` fragment, in order: the secret on the enrolment page, each recovery
/// code on the recovery page.
fn scrape_codes(html: &str) -> Vec<String> {
    let mut codes = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<code>") {
        rest = &rest[start + "<code>".len()..];
        let Some(end) = rest.find("</code>") else {
            break;
        };
        codes.push(rest[..end].to_string());
        rest = &rest[end + "</code>".len()..];
    }
    codes
}

/// A provisioning URI in its raw or its auto-escaped form (`/` becomes `&#x2f;`).
fn leaks_uri(html: &str) -> bool {
    html.contains("otpauth://") || html.contains("otpauth:&#x2f;&#x2f;")
}

async fn sign_up(client: &TestClient) {
    client
        .post_form("/register", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

async fn log_in(client: &TestClient) {
    client
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

/// Sign up and finish a real enrolment. Returns the secret and the ten recovery codes.
async fn enrolled(client: &TestClient) -> (String, Vec<String>) {
    let (secret, recovery, _) = enrolled_at(client).await;
    (secret, recovery)
}

/// [`enrolled`], plus the Unix time of the code that confirmed the enrolment. A test that needs
/// the spent step uses this time, never a later clock read: a later read can fall in the next
/// step, and that step is still fresh.
async fn enrolled_at(client: &TestClient) -> (String, Vec<String>, i64) {
    sign_up(client).await;
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_ok().assert_text_contains("Scan this code");
    // A page that shows a secret is never cached.
    assert_eq!(resp.header("cache-control"), Some("no-store"));
    let secret = scrape_codes(&resp.text()).remove(0);
    let confirmed_at = tokens::now_secs();
    let code = totp_code(&secret, confirmed_at);
    let resp = client
        .post_form("/mfa/enroll/confirm", &[("code", &code)])
        .await;
    resp.assert_ok()
        .assert_text_contains("only time they will ever be shown");
    assert_eq!(resp.header("cache-control"), Some("no-store"));
    let recovery = scrape_codes(&resp.text());
    assert_eq!(recovery.len(), 10);
    (secret, recovery, confirmed_at)
}

// ---- enrolment and the second step ----

#[tokio::test]
async fn enrolment_confirms_with_a_code_and_the_session_cycles_and_elevates() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;

    // Not elevated yet.
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
    // The password form comes first. No secret exists yet.
    client
        .get("/mfa/enroll")
        .await
        .assert_ok()
        .assert_text_contains("Current password");
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_ok().assert_text_contains("otpauth://totp/");
    // The issuer and the account label come from the config and the row.
    resp.assert_text_contains("Onrush");
    resp.assert_text_contains("ada%40example.com");
    let secret = scrape_codes(&resp.text()).remove(0);
    // A pending secret is not a factor: the page that needs elevation still redirects.
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");

    let before = client.cookie("_rush_session");
    let code = totp_code(&secret, tokens::now_secs());
    let resp = client
        .post_form("/mfa/enroll/confirm", &[("code", &code)])
        .await;
    assert_eq!(scrape_codes(&resp.text()).len(), 10);
    // Property: the session cycles when the first factor elevates it.
    assert_ne!(
        before,
        client.cookie("_rush_session"),
        "confirming a first factor must cycle the session"
    );
    // Property: and the new session is elevated right away (no 30 s of broken 2FA).
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_ok()
        .assert_text_contains(EMAIL);
}

#[tokio::test]
async fn a_new_login_is_not_elevated_until_the_second_step_passes() {
    let h = harness().await;
    let client = h.client();
    let (secret, _codes) = enrolled(&client).await;

    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    // Property: a login alone never elevates.
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
    client
        .get("/mfa/challenge")
        .await
        .assert_ok()
        .assert_text_contains("Authentication code");

    let before = client.cookie("_rush_session");
    // One step ahead is safely inside the verifier's window. (The confirming code's own step is
    // claimed, so it could not be used again.)
    let code = totp_code(&secret, tokens::now_secs() + 30);
    client
        .post_form("/mfa/challenge", &[("code", &code)])
        .await
        .assert_redirect("/dashboard");
    assert_ne!(
        before,
        client.cookie("_rush_session"),
        "the second step must cycle the session"
    );
    client.get(ELEVATED_PAGE).await.assert_ok();
}

#[tokio::test]
async fn the_session_cycle_drops_what_was_planted_before_the_second_step() {
    let h = harness().await;
    let client = h.client();
    let (secret, _codes) = enrolled(&client).await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    client.prime_session(|session| session.put("planted", "attacker"));
    let code = totp_code(&secret, tokens::now_secs() + 30);
    client
        .post_form("/mfa/challenge", &[("code", &code)])
        .await
        .assert_redirect("/dashboard");
    // The one cookie after the cycle holds no `planted` key: read the session back.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let probe = seen.clone();
    client.prime_session(move |session| {
        *probe.lock().unwrap() = Some(session.get("planted"));
    });
    assert_eq!(seen.lock().unwrap().clone().unwrap(), None);
}

#[tokio::test]
async fn a_recovery_code_is_a_second_factor_and_works_once() {
    let h = harness().await;
    let client = h.client();
    let (_secret, codes) = enrolled(&client).await;

    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    client
        .post_form("/mfa/challenge", &[("code", &codes[0])])
        .await
        .assert_redirect("/dashboard");
    client.get(ELEVATED_PAGE).await.assert_ok();

    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    client
        .post_form("/mfa/challenge", &[("code", &codes[0])])
        .await
        .assert_ok()
        .assert_text_contains("Invalid code.");
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn a_used_totp_code_cannot_be_replayed() {
    let h = harness().await;
    let client = h.client();
    let (secret, _codes, confirmed_at) = enrolled_at(&client).await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;

    // The code that confirmed the enrolment is spent: the same step is refused. Use the time of
    // that code: a fresh clock read can fall in the next step, which is still unspent.
    let spent = totp_code(&secret, confirmed_at);
    client
        .post_form("/mfa/challenge", &[("code", &spent)])
        .await
        .assert_ok()
        .assert_text_contains("Invalid code.");
    // A fresh step works once, then never again (a second login, same code).
    let fresh = totp_code(&secret, tokens::now_secs() + 30);
    client
        .post_form("/mfa/challenge", &[("code", &fresh)])
        .await
        .assert_redirect("/dashboard");
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    client
        .post_form("/mfa/challenge", &[("code", &fresh)])
        .await
        .assert_ok()
        .assert_text_contains("Invalid code.");
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn every_wrong_code_gets_one_reply() {
    let h = harness().await;
    let client = h.client();
    let (secret, _codes) = enrolled(&client).await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;

    let wrong_totp = totp_code(&secret, tokens::now_secs() + 600);
    // A wrong six-digit code, a wrong recovery-shaped code, a near-miss with a hyphen, an empty
    // submit and garbage: the same status, the same banner, no elevation.
    for submitted in [
        wrong_totp.as_str(),
        "ABCD-EFGH-JKMN",
        "123-456",
        "",
        "not a code at all",
    ] {
        let resp = client
            .post_form("/mfa/challenge", &[("code", submitted)])
            .await;
        resp.assert_status(200)
            .assert_text_contains("Invalid code.");
        assert!(
            !resp.text().contains("Verified"),
            "{submitted:?} must not verify"
        );
    }
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn the_challenge_before_enrolment_sends_you_to_set_up_and_hides_the_status_from_strangers() {
    let h = harness().await;
    let client = h.client();
    // No login: the same redirect for every route, so nothing shows whether 2FA exists.
    for path in ["/mfa/challenge", "/mfa/enroll"] {
        client.get(path).await.assert_redirect("/login");
    }
    client
        .post_form("/mfa/challenge", &[("code", "123456")])
        .await
        .assert_redirect("/login");
    client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await
        .assert_redirect("/login");
    client
        .post_form("/mfa/enroll/confirm", &[("code", "123456")])
        .await
        .assert_redirect("/login");

    sign_up(&client).await;
    let resp = client.get("/mfa/challenge").await;
    resp.assert_redirect("/mfa/enroll");
    client
        .follow_redirect(&resp)
        .await
        .assert_text_contains("isn't set up on your account yet");
}

// ---- rate limits ----

#[tokio::test]
async fn the_code_step_locks_out_after_repeated_wrong_codes() {
    let limiter = RateLimiter::new(3, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let client = h.client();
    let (secret, _codes) = enrolled(&client).await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;

    for _ in 0..3 {
        client
            .post_form("/mfa/challenge", &[("code", "000000")])
            .await
            .assert_ok()
            .assert_text_contains("Invalid code.");
    }
    // Property: past the budget even the right code is refused. The lockout shows no hint
    // about the code.
    let right = totp_code(&secret, tokens::now_secs() + 30);
    let resp = client
        .post_form("/mfa/challenge", &[("code", &right)])
        .await;
    resp.assert_status(429)
        .assert_text_contains(MFA_LOCKOUT_MESSAGE);
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

#[tokio::test]
async fn a_blank_submit_still_spends_the_budget() {
    // A blank POST costs no verification work, but it is an attempt like any other.
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let client = h.client();
    let (_secret, codes) = enrolled(&client).await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    for _ in 0..2 {
        client
            .post_form("/mfa/challenge", &[("code", "")])
            .await
            .assert_text_contains("Invalid code.");
    }
    client
        .post_form("/mfa/challenge", &[("code", &codes[0])])
        .await
        .assert_status(429);
}

#[tokio::test]
async fn the_password_check_and_the_confirmation_have_their_own_budgets() {
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let client = h.client();
    sign_up(&client).await;

    // The password check of enrolment: two wrong passwords, then a lockout, and no secret.
    for _ in 0..2 {
        let resp = client
            .post_form("/mfa/enroll", &[("password", "definitely not it")])
            .await;
        resp.assert_ok()
            .assert_text_contains("wasn't your current password");
        assert!(!leaks_uri(&resp.text()));
    }
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_status(429)
        .assert_text_contains(MFA_LOCKOUT_MESSAGE);
    assert!(!leaks_uri(&resp.text()), "a lockout shows no secret");

    // The confirmation is its own bucket: it is a 10^6-guess oracle, so it has a budget too.
    for _ in 0..2 {
        client
            .post_form("/mfa/enroll/confirm", &[("code", "000000")])
            .await
            .assert_ok();
    }
    client
        .post_form("/mfa/enroll/confirm", &[("code", "000000")])
        .await
        .assert_status(429)
        .assert_text_contains(MFA_LOCKOUT_MESSAGE);
}

// ---- the gate ----

/// Two sessions on one account: the real user, who is enrolled, and an attacker who knows only
/// the password. The attacker never sees a code.
async fn victim_and_attacker() -> (
    router_app::Harness,
    TestClient,
    TestClient,
    String,
    Vec<String>,
) {
    let h = harness_with(
        AuthConfig::new().mfa_limiter(RateLimiter::new(100, Duration::from_secs(900))),
    )
    .await;
    let victim = h.client();
    let (secret, codes) = enrolled(&victim).await;
    let attacker = h.client();
    log_in(&attacker).await;
    (h, victim, attacker, secret, codes)
}

#[tokio::test]
async fn a_password_alone_cannot_replace_or_wipe_an_existing_factor() {
    let (_h, victim, attacker, secret, codes) = victim_and_attacker().await;

    // Every enrolment route answers the attacker with the challenge redirect, before
    // `begin_enrollment` runs: no pending secret is made, stored or shown.
    attacker
        .get("/mfa/enroll")
        .await
        .assert_redirect("/mfa/challenge");
    let resp = attacker
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_redirect("/mfa/challenge");
    assert!(!leaks_uri(&resp.text()));
    attacker
        .post_form("/mfa/enroll/confirm", &[("code", "000000")])
        .await
        .assert_redirect("/mfa/challenge");

    // The victim's factor is untouched: a fresh code elevates, and the recovery codes are live.
    let code = totp_code(&secret, tokens::now_secs() + 30);
    victim
        .post_form("/mfa/challenge", &[("code", &code)])
        .await
        .assert_redirect("/dashboard");
    victim
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&victim).await;
    victim
        .post_form("/mfa/challenge", &[("code", &codes[0])])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn an_elevated_session_may_start_a_replacement_and_the_old_factor_keeps_working() {
    let (_h, victim, attacker, secret, codes) = victim_and_attacker().await;
    // The victim's session is elevated (confirmation elevated it), so it may re-enrol.
    let resp = victim
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    resp.assert_ok().assert_text_contains("otpauth://totp/");
    // The re-enrolment is pending, and a pending secret changes nothing for the gate: the
    // attacker is still turned away.
    attacker
        .post_form("/mfa/enroll/confirm", &[("code", "000000")])
        .await
        .assert_redirect("/mfa/challenge");
    // The old factor and its codes still work until a code of the new secret confirms it.
    victim
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&victim).await;
    let code = totp_code(&secret, tokens::now_secs() + 30);
    victim
        .post_form("/mfa/challenge", &[("code", &code)])
        .await
        .assert_redirect("/dashboard");
    victim
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&victim).await;
    victim
        .post_form("/mfa/challenge", &[("code", &codes[1])])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn a_password_change_ends_the_elevation() {
    let h = harness().await;
    let client = h.client();
    enrolled(&client).await;
    client.get(ELEVATED_PAGE).await.assert_ok();
    // A password change cycles the session and re-issues it without the elevation: a stolen
    // password change cannot leave a second factor behind.
    client
        .post_form(
            "/password/change",
            &[
                ("current_password", PASSWORD),
                ("password", "brand new horse battery"),
            ],
        )
        .await
        .assert_redirect("/dashboard");
    client
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
}

// ---- secrets ----

#[tokio::test]
async fn no_page_that_must_not_show_a_secret_shows_one() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    let secret = scrape_codes(&resp.text()).remove(0);

    // A wrong code re-renders the confirm step with neither the secret nor the URI.
    let resp = client
        .post_form("/mfa/enroll/confirm", &[("code", "000000")])
        .await;
    resp.assert_ok().assert_text_contains("didn't match");
    assert!(!leaks_uri(&resp.text()));
    assert!(!resp.text().contains(&secret));
    // The pending secret survived: the code of right now still confirms it.
    let code = totp_code(&secret, tokens::now_secs());
    let resp = client
        .post_form("/mfa/enroll/confirm", &[("code", &code)])
        .await;
    let recovery = scrape_codes(&resp.text());
    assert_eq!(recovery.len(), 10);

    // The recovery codes appear in that one response and nowhere else.
    for path in [
        "/dashboard",
        ELEVATED_PAGE,
        "/mfa/enroll",
        "/mfa/challenge",
        "/password/change",
    ] {
        let page = client.get(path).await;
        for code in recovery.iter().chain([&secret]) {
            assert!(!page.text().contains(code), "{path} shows a secret");
        }
        assert!(!leaks_uri(&page.text()), "{path} shows the URI");
    }
    // The stored row holds an encrypted secret and no recovery code in the clear.
    let row = h
        .state
        .repo()
        .find_by_column::<router_app::RUser>("email", EMAIL)
        .await
        .unwrap()
        .unwrap();
    let stored = format!(
        "{:?}",
        (
            row.totp_secret_encrypted.clone(),
            row.totp_pending_secret_encrypted.clone()
        )
    );
    assert!(!stored.contains(&secret));
    // `Debug` of the row redacts the private columns.
    let debug = format!("{row:?}");
    assert!(!debug.contains(&secret) && !debug.contains("totp_secret_encrypted: Some(\"e"));
}

// ---- turning TOTP off ----

async fn user_row(h: &router_app::Harness) -> router_app::RUser {
    h.state
        .repo()
        .find_by_column::<router_app::RUser>("email", EMAIL)
        .await
        .unwrap()
        .unwrap()
}

async fn live_recovery_codes(h: &router_app::Harness) -> u64 {
    h.state
        .repo()
        .query::<router_app::RRecoveryCode>()
        .count()
        .await
        .unwrap() as u64
}

#[tokio::test]
async fn a_password_alone_cannot_turn_the_factor_off() {
    let (h, victim, attacker, secret, _codes) = victim_and_attacker().await;
    attacker
        .get("/mfa/disable")
        .await
        .assert_redirect("/mfa/challenge");
    attacker
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/mfa/challenge");
    // Nothing changed: the factor, its codes and the other session.
    let row = user_row(&h).await;
    assert!(row.totp_verified_at.is_some() && row.totp_secret_encrypted.is_some());
    assert_eq!(live_recovery_codes(&h).await, 10);
    let code = totp_code(&secret, tokens::now_secs() + 30);
    victim
        .post_form("/mfa/challenge", &[("code", &code)])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn an_elevated_session_turns_the_factor_off_with_the_password_and_signs_out_the_rest() {
    let (h, victim, attacker, secret, codes) = victim_and_attacker().await;
    let before = user_row(&h).await.auth_version.unwrap_or(0);

    // The confirmation elevated the victim. The page shows no secret and is not cached.
    let resp = victim.get("/mfa/disable").await;
    resp.assert_ok().assert_text_contains("Current password");
    assert_eq!(resp.header("cache-control"), Some("no-store"));

    // Elevation alone is not enough: the password is checked too.
    victim
        .post_form("/mfa/disable", &[("password", "not the password")])
        .await
        .assert_ok()
        .assert_text_contains("That wasn't your current password.");
    assert!(user_row(&h).await.totp_verified_at.is_some());

    victim
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");

    // The secret, the pending secret, the ratchet and every recovery code are gone. The version
    // went up by one.
    let row = user_row(&h).await;
    assert!(row.totp_secret_encrypted.is_none());
    assert!(row.totp_pending_secret_encrypted.is_none());
    assert!(row.totp_verified_at.is_none());
    assert!(row.totp_last_used_step.is_none());
    assert_eq!(row.auth_version.unwrap_or(0), before + 1);
    assert_eq!(live_recovery_codes(&h).await, 0);

    // This device stays signed in, without the elevation. The other device is signed out.
    victim.get("/dashboard").await.assert_ok();
    victim
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
    attacker.get("/dashboard").await.assert_redirect("/login");

    // No old code and no old recovery code elevates a new login.
    log_in(&attacker).await;
    for code in [
        totp_code(&secret, tokens::now_secs() + 60),
        codes[0].clone(),
    ] {
        attacker
            .post_form("/mfa/challenge", &[("code", &code)])
            .await
            .assert_ok()
            .assert_text_contains("Invalid code.");
    }
    attacker
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");
    // A recovery code belongs to the TOTP factor. A code row that outlived it (a race with the
    // disable) elevates nothing.
    let leftover = "ABCD-EFGH-JKMN";
    h.state
        .repo()
        .create_with::<router_app::RRecoveryCode>(
            onrush_orm::Changeset::new()
                .put(router_app::RRecoveryCode::USER_ID, row.id)
                .put(
                    router_app::RRecoveryCode::CODE_HASH,
                    onrush_auth::hash_password(&leftover.replace('-', "")).unwrap(),
                ),
        )
        .await
        .unwrap();
    attacker
        .post_form("/mfa/challenge", &[("code", leftover)])
        .await
        .assert_ok()
        .assert_text_contains("Invalid code.");
    attacker
        .get(ELEVATED_PAGE)
        .await
        .assert_redirect("/mfa/challenge");

    // With no factor left, the challenge page sends the user to set one up again.
    attacker
        .get("/mfa/challenge")
        .await
        .assert_redirect("/mfa/enroll");
}

#[tokio::test]
async fn the_disable_page_needs_a_factor_and_its_password_check_has_a_budget() {
    let h =
        harness_with(AuthConfig::new().mfa_limiter(RateLimiter::new(2, Duration::from_secs(900))))
            .await;
    let client = h.client();
    sign_up(&client).await;
    // No factor: nothing to turn off.
    client
        .get("/mfa/disable")
        .await
        .assert_redirect("/mfa/enroll");
    client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/mfa/enroll");

    // With a factor, the password check spends its own budget, before any Argon2 work.
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    let secret = scrape_codes(&resp.text()).remove(0);
    let code = totp_code(&secret, tokens::now_secs());
    client
        .post_form("/mfa/enroll/confirm", &[("code", &code)])
        .await
        .assert_ok();
    for _ in 0..2 {
        client
            .post_form("/mfa/disable", &[("password", "wrong")])
            .await
            .assert_ok();
    }
    let resp = client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await;
    resp.assert_status(429)
        .assert_text_contains(MFA_LOCKOUT_MESSAGE);
    // The right password, past the budget, changed nothing.
    assert!(user_row(&h).await.totp_verified_at.is_some());
}

// ---- the challenge budget counts failures only ----

#[tokio::test]
async fn right_codes_never_lock_the_code_step_but_failures_still_do() {
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let client = h.client();
    let (secret, codes) = enrolled(&client).await;
    // More successes than the budget: one TOTP code (the clock window allows one new step), then
    // recovery codes.
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    let code = totp_code(&secret, tokens::now_secs() + 30);
    client
        .post_form("/mfa/challenge", &[("code", &code)])
        .await
        .assert_redirect("/dashboard");
    for code in &codes[..4] {
        client
            .submit("delete", "/logout", &[])
            .await
            .assert_redirect("/login");
        log_in(&client).await;
        client
            .post_form("/mfa/challenge", &[("code", code)])
            .await
            .assert_redirect("/dashboard");
    }
    // A failure in between still counts: after two wrong codes the right one is locked out.
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    log_in(&client).await;
    for _ in 0..2 {
        client
            .post_form("/mfa/challenge", &[("code", "000000")])
            .await
            .assert_text_contains("Invalid code.");
    }
    client
        .post_form("/mfa/challenge", &[("code", &codes[4])])
        .await
        .assert_status(429);
}

// ---- keep_last_factor ----

#[tokio::test]
async fn keep_last_factor_refuses_to_turn_off_the_only_factor() {
    let h = harness_with(AuthConfig::new().keep_last_factor(true)).await;
    let client = h.client();
    enrolled(&client).await;
    // The page and the route both refuse. Nothing changes and no device is signed out.
    let before = user_row(&h).await.auth_version.unwrap_or(0);
    // This mount has no passkey routes, so the page does not tell the user to add a passkey. It
    // shows no password field, because no password changes the answer.
    for resp in [
        client.get("/mfa/disable").await,
        client
            .post_form("/mfa/disable", &[("password", PASSWORD)])
            .await,
    ] {
        resp.assert_status(403)
            .assert_text_contains("so it must stay on");
        assert!(!resp.text().contains("passkey"));
        assert!(!resp.text().contains("Current password"));
        assert_eq!(resp.header("cache-control"), Some("no-store"));
    }
    let row = user_row(&h).await;
    assert!(row.totp_verified_at.is_some() && row.totp_secret_encrypted.is_some());
    assert_eq!(row.auth_version.unwrap_or(0), before);
    assert_eq!(live_recovery_codes(&h).await, 10);
    client.get(ELEVATED_PAGE).await.assert_ok();
}

#[tokio::test]
async fn keep_last_factor_does_not_force_enrolment() {
    let h = harness_with(AuthConfig::new().keep_last_factor(true)).await;
    let client = h.client();
    sign_up(&client).await;
    client
        .get("/mfa/disable")
        .await
        .assert_redirect("/mfa/enroll");
}

// ---- races ----

/// How many sessions race one code: enough that, on PostgreSQL, several requests pass the read
/// of the replay ratchet before the first write lands, so only the conditional write decides.
const RACERS: usize = 6;

/// `RACERS` signed-in sessions of one enrolled account, none elevated.
async fn racers() -> (
    router_app::Harness,
    Vec<std::sync::Arc<TestClient>>,
    String,
    Vec<String>,
) {
    let (h, victim, _attacker, secret, codes) = victim_and_attacker().await;
    drop(victim);
    let mut clients = Vec::new();
    for _ in 0..RACERS {
        let client = h.client();
        log_in(&client).await;
        clients.push(std::sync::Arc::new(client));
    }
    (h, clients, secret, codes)
}

/// Submit `code` from every session at once. Returns how many passed and how many sessions reach
/// the elevated page afterwards.
async fn race(clients: &[std::sync::Arc<TestClient>], code: &str) -> (usize, usize) {
    let tasks: Vec<_> = clients
        .iter()
        .map(|client| {
            let client = client.clone();
            let code = code.to_string();
            tokio::spawn(async move {
                client
                    .post_form("/mfa/challenge", &[("code", code.as_str())])
                    .await
                    .status()
                    == 303
            })
        })
        .collect();
    let mut passed = 0;
    for task in tasks {
        if task.await.unwrap() {
            passed += 1;
        }
    }
    let mut elevated = 0;
    for client in clients {
        if client.get(ELEVATED_PAGE).await.status() == 200 {
            elevated += 1;
        }
    }
    (passed, elevated)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_submits_of_one_totp_code_elevate_one_session() {
    let (_h, clients, secret, _codes) = racers().await;
    let code = totp_code(&secret, tokens::now_secs() + 30);
    assert_eq!(
        race(&clients, &code).await,
        (1, 1),
        "exactly one submit of a TOTP code may pass"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_submits_of_one_recovery_code_elevate_one_session() {
    let (h, clients, _secret, codes) = racers().await;
    assert_eq!(
        race(&clients, &codes[3]).await,
        (1, 1),
        "a recovery code works once"
    );
    let used = h
        .state
        .repo()
        .query::<router_app::RRecoveryCode>()
        .all()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.used_at.is_some())
        .count();
    assert_eq!(used, 1);
}
