//! ADR 0003, slice 5: nothing secret leaks out of the two-factor routes.
//!
//! One whole journey runs (enrol, a wrong code, the second step, a recovery code, a lockout,
//! turning TOTP off) under a **global `tracing` subscriber at TRACE** (`toasty` at INFO, as the
//! deployment chapter says) that captures every event of every thread. Then the capture and the change notices are searched for the TOTP secret and
//! its ciphertext, every recovery code and its hash, the password, the submitted codes and the
//! encrypted column names. This file has one test
//! because the subscriber is global.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use onrush_auth::RateLimiter;
use onrush_auth::router::AuthConfig;
use onrush_auth::tokens;
use onrush_test::change_log::ChangeLog;
use sha1::Sha1;

mod router_app;
use router_app::harness_with;

const EMAIL: &str = "ada@example.com";
const PASSWORD: &str = "correct horse battery";

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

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

#[tokio::test]
async fn the_two_factor_journey_leaks_nothing_into_the_log_or_the_notices() {
    use tracing_subscriber::layer::SubscriberExt;
    let capture = Capture::default();
    // Every target at TRACE, except `toasty` at INFO: at TRACE toasty prints whole rows (the
    // password hash too). The deployment chapter tells an operator to add `toasty=info`.
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish()
            .with(
                tracing_subscriber::filter::Targets::new()
                    .with_default(tracing::Level::TRACE)
                    .with_target("toasty", tracing::Level::INFO),
            ),
    )
    .expect("this is the only test of the binary");

    let limiter = RateLimiter::new(3, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().mfa_limiter(limiter)).await;
    let log = ChangeLog::attach(&h.state);
    let client = h.client();
    client
        .post_form("/register", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");

    // Enrol, with a wrong password and a wrong code on the way.
    client
        .post_form("/mfa/enroll", &[("password", "wrong password value")])
        .await;
    let resp = client
        .post_form("/mfa/enroll", &[("password", PASSWORD)])
        .await;
    let secret = scrape_codes(&resp.text()).remove(0);
    client
        .post_form("/mfa/enroll/confirm", &[("code", "135790")])
        .await;
    let confirm = totp_code(&secret, tokens::now_secs());
    let resp = client
        .post_form("/mfa/enroll/confirm", &[("code", &confirm)])
        .await;
    let recovery = scrape_codes(&resp.text());
    assert_eq!(recovery.len(), 10);

    // The second step: a wrong code, a right one and a recovery code, then the lockout.
    client.submit("delete", "/logout", &[]).await;
    client
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    client
        .post_form("/mfa/challenge", &[("code", "246810")])
        .await
        .assert_ok();
    let next = totp_code(&secret, tokens::now_secs() + 30);
    client
        .post_form("/mfa/challenge", &[("code", &next)])
        .await
        .assert_redirect("/dashboard");
    client.submit("delete", "/logout", &[]).await;
    client
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    client
        .post_form("/mfa/challenge", &[("code", &recovery[0])])
        .await
        .assert_redirect("/dashboard");
    // A right code clears the budget, so only failures count. Three wrong codes spend the budget
    // of three, and the next one is the lockout.
    for _ in 0..3 {
        client
            .post_form("/mfa/challenge", &[("code", "111111")])
            .await
            .assert_ok();
    }
    client
        .post_form("/mfa/challenge", &[("code", "111111")])
        .await
        .assert_status(429);

    // Read the stored secrets before they go: the ciphertext and the recovery-code hashes.
    let row = h
        .state
        .repo()
        .find_by_column::<router_app::RUser>("email", EMAIL)
        .await
        .unwrap()
        .unwrap();
    let ciphertext = row.totp_secret_encrypted.clone().unwrap();
    let hashes: Vec<String> = h
        .state
        .repo()
        .list::<router_app::RRecoveryCode>()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.code_hash)
        .collect();
    assert_eq!(hashes.len(), 10);

    // Turn TOTP off from the elevated session: a wrong password, then the right one.
    client
        .post_form("/mfa/disable", &[("password", "another wrong value")])
        .await
        .assert_ok();
    client
        .post_form("/mfa/disable", &[("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");

    // Give a detached task its turn, then read the capture.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let captured = String::from_utf8_lossy(&capture.0.lock().unwrap()).to_string();
    assert!(
        captured.len() > 200,
        "the capture saw the journey ({} bytes)",
        captured.len()
    );
    let notices = format!("{:?}", log.notices());
    let mut secrets: Vec<&str> = vec![
        secret.as_str(),
        PASSWORD,
        "wrong password value",
        confirm.as_str(),
        next.as_str(),
        "135790",
        "246810",
        "111111",
        "another wrong value",
        ciphertext.as_str(),
    ];
    secrets.extend(recovery.iter().map(String::as_str));
    secrets.extend(hashes.iter().map(String::as_str));
    for value in &secrets {
        if let Some(at) = captured.find(value) {
            let from = captured[..at].rfind('\n').map_or(0, |i| i + 1);
            let to = captured[at..].find('\n').map_or(captured.len(), |i| at + i);
            panic!(
                "the log shows {value:?} in: {}",
                &captured[from..to.min(from + 600)]
            );
        }
        assert!(!notices.contains(value), "a change notice shows {value:?}");
    }
    // The change notices name columns only, and never a private one.
    for column in [
        "totp_secret_encrypted",
        "totp_pending_secret_encrypted",
        "code_hash",
    ] {
        assert!(
            !notices.contains(column),
            "a change notice names the private column {column}"
        );
    }
}
