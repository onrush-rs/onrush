//! The flows of the auth router, shared by two test crates: `router.rs` runs them against the
//! library router, and `ejected_router.rs` against the handlers that `rush eject auth
//! --controller` writes into an app. The parent crate provides `AuthConfig` (the knobs of what it
//! mounts), `harness` and `harness_with`.

use std::time::Duration;

use onrush_auth::router::LOCKOUT_MESSAGE;
use onrush_auth::{RateLimiter, ResetWork, tokens};
use onrush_core::Actor;
use onrush_mailer::{Email, MemoryAdapter};
use onrush_test::TestClient;
use onrush_web::authz::actor_from_session_checked;
use onrush_web::{AppState, RateLimit, Session};

use super::{AuthConfig, harness, harness_with};
use crate::router_app::RUser;

const EMAIL: &str = "ada@example.com";
const PASSWORD: &str = "correct horse battery";
const NEW_PASSWORD: &str = "brand new horse battery";

async fn sign_up(client: &TestClient) {
    client
        .post_form("/register", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

async fn mail_with_subject(mailbox: &MemoryAdapter, subject: &str) -> Email {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(mail) = mailbox
                .delivered()
                .into_iter()
                .rev()
                .find(|m| m.subject == subject)
            {
                return mail;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no email with subject {subject:?} was delivered"))
}

/// Waits until `count` emails with this subject have arrived. The router sends some mail from a
/// background worker, so a fixed sleep is too short on a slow machine.
async fn mails_with_subject(mailbox: &MemoryAdapter, subject: &str, count: usize) -> Vec<Email> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mails: Vec<Email> = mailbox
                .delivered()
                .into_iter()
                .filter(|m| m.subject == subject)
                .collect();
            if mails.len() >= count {
                return mails;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fewer than {count} emails with subject {subject:?} were delivered"))
}

fn scrape_link(mail: &Email, prefix: &str) -> String {
    let body = mail.text_body.as_deref().expect("a text body");
    let start = body.find(prefix).expect("the tokened link");
    let rest = &body[start..];
    rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())].to_string()
}

async fn user_row(state: &AppState) -> RUser {
    state
        .repo()
        .find_by_column::<RUser>("email", EMAIL)
        .await
        .unwrap()
        .expect("the account exists")
}

// ---- sign-up, log-in, log-out ----

#[tokio::test]
async fn register_logs_in_cycles_the_session_and_mails_a_confirmation() {
    let h = harness().await;
    let client = h.client();
    client.get("/").await;
    let before = client.cookie("_rush_session");
    sign_up(&client).await;
    assert_ne!(
        before,
        client.cookie("_rush_session"),
        "the session must cycle"
    );
    client
        .get("/dashboard")
        .await
        .assert_ok()
        .assert_text_contains(EMAIL);
    let mail = mail_with_subject(&h.mailbox, "Confirm your email").await;
    assert!(scrape_link(&mail, "/confirm/").len() > "/confirm/".len());
    // The row has a real Argon2 hash and the first auth version.
    let row = user_row(&h.state).await;
    assert!(onrush_auth::verify_password(PASSWORD, &row.password_hash));
}

#[tokio::test]
async fn registration_shows_errors_and_never_the_password() {
    let h = harness().await;
    let client = h.client();
    let resp = client
        .post_form(
            "/register",
            &[("email", "not-an-email"), ("password", "short")],
        )
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("must be a valid email");
    resp.assert_text_contains("should be at least 12 character(s)");
    resp.assert_text_contains("not-an-email");
    assert!(
        !resp.text().contains("short\""),
        "the password is never echoed"
    );
    client.get("/dashboard").await.assert_status(303);

    sign_up(&client).await;
    // A used email is a `422` (the unique constraint decides, not a pre-check).
    client
        .post_form("/register", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_status(422)
        .assert_text_contains("has already been taken");
}

#[tokio::test]
async fn login_is_generic_and_locks_out() {
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().login_limiter(limiter)).await;
    let client = h.client();
    sign_up(&client).await;
    client
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");

    for (email, password) in [
        (EMAIL, "wrong password!!"),
        ("nobody@example.com", PASSWORD),
    ] {
        client
            .post_form("/login", &[("email", email), ("password", password)])
            .await
            .assert_ok()
            .assert_text_contains("Invalid email or password.");
    }
    client.get("/dashboard").await.assert_status(303);
    // The second attempt on this key (still wrong) uses the last of its budget; then even
    // the correct password is refused before any work.
    client
        .post_form("/login", &[("email", EMAIL), ("password", "wrong again!!")])
        .await
        .assert_ok();
    client
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_ok()
        .assert_text_contains(LOCKOUT_MESSAGE);
    client.get("/dashboard").await.assert_status(303);
    // Another identity has its own bucket.
    client
        .post_form(
            "/login",
            &[("email", "other@example.com"), ("password", "wrong")],
        )
        .await
        .assert_text_contains("Invalid email or password.");
}

#[tokio::test]
async fn login_cycles_the_session_and_logout_ends_it() {
    let h = harness().await;
    let a = h.client();
    sign_up(&a).await;
    let b = h.client();
    b.get("/").await;
    let before = b.cookie("_rush_session");
    b.post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    assert_ne!(before, b.cookie("_rush_session"));
    b.get("/dashboard").await.assert_ok();
    b.submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    b.get("/dashboard").await.assert_status(303);
    // The other device is not signed out by a plain logout.
    a.get("/dashboard").await.assert_ok();
}

#[tokio::test]
async fn require_confirmed_refuses_a_login_until_the_email_is_confirmed() {
    let h = harness_with(AuthConfig::new().require_confirmed(true)).await;
    let a = h.client();
    sign_up(&a).await;
    let b = h.client();
    let refused = b
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await;
    refused.assert_redirect("/login");
    b.follow_redirect(&refused)
        .await
        .assert_text_contains("confirm your email");
    b.get("/dashboard").await.assert_status(303);
    // A wrong password still gets the generic reply, not the confirmation hint.
    b.post_form(
        "/login",
        &[("email", EMAIL), ("password", "wrong password!!")],
    )
    .await
    .assert_ok()
    .assert_text_contains("Invalid email or password.");

    let link = scrape_link(
        &mail_with_subject(&h.mailbox, "Confirm your email").await,
        "/confirm/",
    );
    let token = link.strip_prefix("/confirm/").unwrap().to_string();
    a.post_form("/confirm", &[("token", &token)])
        .await
        .assert_redirect("/login");
    b.post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

// ---- reset ----

#[tokio::test]
async fn reset_round_trip_is_single_use_and_signs_out_other_devices() {
    let h = harness().await;
    let alice = h.client();
    let mallory = h.client();
    sign_up(&alice).await;
    mallory
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");

    alice
        .post_form("/password/reset", &[("email", EMAIL)])
        .await
        .assert_redirect("/login");
    let link = scrape_link(
        &mail_with_subject(&h.mailbox, "Reset your password").await,
        "/password/reset/",
    );
    // The page keeps the token out of the `Referer`.
    let page = alice.get(&link).await;
    page.assert_ok();
    assert_eq!(page.header("referrer-policy"), Some("no-referrer"));

    // A short password re-renders the form (the link stays good), without the value.
    let weak = alice.post_form(&link, &[("password", "short")]).await;
    weak.assert_status(422)
        .assert_text_contains("should be at least 12 character(s)");
    assert_eq!(weak.header("referrer-policy"), Some("no-referrer"));

    let before = alice.cookie("_rush_session");
    alice
        .post_form(&link, &[("password", NEW_PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    assert_ne!(
        before,
        alice.cookie("_rush_session"),
        "the session must cycle"
    );
    // This device is re-issued at the new version; the other device is out.
    alice.get("/dashboard").await.assert_ok();
    mallory.get("/dashboard").await.assert_status(303);

    // Used: the link is dead on the form and on a direct post.
    alice.get(&link).await.assert_redirect("/password/reset");
    alice
        .post_form(&link, &[("password", "some other password!")])
        .await
        .assert_redirect("/password/reset");

    // The old password is dead and the new one works.
    alice
        .submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    alice
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_text_contains("Invalid email or password.");
    alice
        .post_form("/login", &[("email", EMAIL), ("password", NEW_PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn a_reset_request_answers_the_same_for_every_input() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let before = h.mailbox.len();
    let known = client
        .post_form("/password/reset", &[("email", EMAIL)])
        .await;
    let unknown = client
        .post_form("/password/reset", &[("email", "nobody@example.com")])
        .await;
    for r in [&known, &unknown] {
        r.assert_redirect("/login");
    }
    assert_eq!(known.status(), unknown.status());
    assert_eq!(known.header("location"), unknown.header("location"));
    client
        .follow_redirect(&unknown)
        .await
        .assert_text_contains("If that email exists");
    mail_with_subject(&h.mailbox, "Reset your password").await;
    assert_eq!(
        h.mailbox.len(),
        before + 1,
        "only the real account got mail"
    );

    // Over the limit (one request for each identity), the reply is still the same. The first
    // harness goes first: on PostgreSQL a harness holds the lock of the shared database.
    drop(client);
    drop(h);
    let capped = harness_with(AuthConfig::new().reset_work(ResetWork::new(
        4,
        RateLimiter::new(1, Duration::from_secs(60)),
        Duration::from_secs(5),
    )))
    .await;
    let c = capped.client();
    sign_up(&c).await;
    let first = c.post_form("/password/reset", &[("email", EMAIL)]).await;
    let second = c.post_form("/password/reset", &[("email", EMAIL)]).await;
    assert_eq!(first.status(), second.status());
    assert_eq!(first.header("location"), second.header("location"));
}

#[tokio::test]
async fn forged_expired_wrong_purpose_and_replaced_tokens_get_one_reply() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let user = user_row(&h.state).await;
    let secret = h.state.secret();
    let purpose = onrush_auth::router::reset_token_purpose::<RUser>();
    assert_eq!(purpose, "ruser.password_reset");
    // Signed for this user, but expired, for another purpose, or with no digest on the row.
    let expired = tokens::issue(secret, &purpose, user.id, Duration::ZERO);
    let other = tokens::issue(secret, "somewhere.else", user.id, Duration::from_secs(60));
    let unissued = tokens::issue(secret, &purpose, user.id, Duration::from_secs(60));
    for token in ["not-a-token", &expired, &other, &unissued] {
        client
            .get(&format!("/password/reset/{token}"))
            .await
            .assert_redirect("/password/reset");
        client
            .post_form(
                &format!("/password/reset/{token}"),
                &[("password", NEW_PASSWORD)],
            )
            .await
            .assert_redirect("/password/reset");
    }
    // A replaced link: the newest request wins. Wait for each mail, so the second request runs
    // after the first one wrote its digest.
    for sent in 1..=2 {
        client
            .post_form("/password/reset", &[("email", EMAIL)])
            .await
            .assert_redirect("/login");
        mails_with_subject(&h.mailbox, "Reset your password", sent).await;
    }
    let links: Vec<_> = mails_with_subject(&h.mailbox, "Reset your password", 2)
        .await
        .iter()
        .map(|m| scrape_link(m, "/password/reset/"))
        .collect();
    assert_eq!(links.len(), 2);
    client
        .get(&links[0])
        .await
        .assert_redirect("/password/reset");
    client.get(&links[1]).await.assert_ok();
}

/// A link that the library router mailed must keep working after `rush eject auth --controller`,
/// so both mounts accept tokens of the default purposes (`{model}.password_reset`,
/// `{model}.email_confirm`), with the model name as the library spells it.
#[tokio::test]
async fn links_of_the_default_purposes_are_accepted() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let user = user_row(&h.state).await;
    let secret = h.state.secret();
    let confirm = tokens::issue(
        secret,
        &onrush_auth::router::confirm_token_purpose::<RUser>(),
        user.id,
        Duration::from_secs(60),
    );
    client
        .get(&format!("/confirm/{confirm}"))
        .await
        .assert_ok()
        .assert_text_contains("Confirm my email");
    let reset = tokens::issue(
        secret,
        &onrush_auth::router::reset_token_purpose::<RUser>(),
        user.id,
        Duration::from_secs(60),
    );
    // What the reset request stores: the digest of the token and the time it was sent.
    h.state
        .repo()
        .query::<RUser>()
        .filter(RUser::ID.eq(user.id))
        .update_all_skipping_hook(
            onrush_orm::Changeset::new()
                .put(RUser::PASSWORD_RESET_TOKEN_DIGEST, tokens::digest(&reset))
                .put(RUser::PASSWORD_RESET_SENT_AT, tokens::now_secs()),
        )
        .await
        .unwrap();
    client
        .get(&format!("/password/reset/{reset}"))
        .await
        .assert_ok()
        .assert_text_contains("Set new password");
}

// ---- confirmation ----

#[tokio::test]
async fn confirmation_is_a_page_and_a_csrf_post() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let link = scrape_link(
        &mail_with_subject(&h.mailbox, "Confirm your email").await,
        "/confirm/",
    );
    let token = link.strip_prefix("/confirm/").unwrap().to_string();
    let page = client.get(&link).await;
    page.assert_ok()
        .assert_text_contains("Confirm my email")
        .assert_text_contains(&token);
    assert_eq!(page.header("referrer-policy"), Some("no-referrer"));
    // A scanner that fetches the page confirms nobody.
    client.get(&link).await.assert_ok();
    assert!(user_row(&h.state).await.confirmed_at.is_none());

    // Without a CSRF token the post is refused.
    client
        .request(
            "POST",
            "/confirm",
            &[("content-type", "application/x-www-form-urlencoded")],
            format!("token={token}"),
        )
        .await
        .assert_status(403);
    assert!(user_row(&h.state).await.confirmed_at.is_none());

    let done = client.post_form("/confirm", &[("token", &token)]).await;
    done.assert_redirect("/login");
    client
        .follow_redirect(&done)
        .await
        .assert_text_contains("Email confirmed");
    let at = user_row(&h.state).await.confirmed_at;
    assert!(at.is_some());
    // A second post is a no-op latch and keeps the first time.
    let again = client.post_form("/confirm", &[("token", &token)]).await;
    client
        .follow_redirect(&again)
        .await
        .assert_text_contains("already confirmed");
    assert_eq!(user_row(&h.state).await.confirmed_at, at);
    // A confirmed account opens no page.
    client.get(&link).await.assert_redirect("/login");

    // Garbage gets one reply, with and without a token.
    for resp in [
        client.get("/confirm/not-a-real-token").await,
        client
            .post_form("/confirm", &[("token", "not-a-real-token")])
            .await,
        client.post_form("/confirm", &[]).await,
    ] {
        resp.assert_redirect("/login");
    }
}

// ---- change password and "log out everywhere" ----

#[tokio::test]
async fn change_password_checks_the_current_one_and_cycles_the_session() {
    let h = harness().await;
    let here = h.client();
    let there = h.client();
    // Anonymous: the login page.
    here.get("/password/change").await.assert_status(303);
    sign_up(&here).await;
    there
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");

    here.get("/password/change")
        .await
        .assert_ok()
        .assert_text_contains("Change password")
        .assert_text_contains("Log out everywhere");
    // A wrong current password is one fixed message, and nothing changes.
    let wrong = here
        .post_form(
            "/password/change",
            &[
                ("current_password", "not my password"),
                ("password", NEW_PASSWORD),
            ],
        )
        .await;
    wrong
        .assert_status(422)
        .assert_text_contains("is incorrect");
    assert!(!wrong.text().contains(NEW_PASSWORD));
    there.get("/dashboard").await.assert_ok();

    let before = here.cookie("_rush_session");
    here.post_form(
        "/password/change",
        &[("current_password", PASSWORD), ("password", NEW_PASSWORD)],
    )
    .await
    .assert_redirect("/dashboard");
    assert_ne!(
        before,
        here.cookie("_rush_session"),
        "the session must cycle"
    );
    here.get("/dashboard").await.assert_ok();
    there.get("/dashboard").await.assert_status(303);
    here.submit("delete", "/logout", &[])
        .await
        .assert_redirect("/login");
    here.post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_text_contains("Invalid email or password.");
    here.post_form("/login", &[("email", EMAIL), ("password", NEW_PASSWORD)])
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn change_password_is_limited_by_the_user_id() {
    let limiter = RateLimiter::new(2, Duration::from_secs(900));
    let h = harness_with(AuthConfig::new().password_limiter(limiter)).await;
    let client = h.client();
    sign_up(&client).await;
    for _ in 0..2 {
        client
            .post_form(
                "/password/change",
                &[
                    ("current_password", "wrong password!!"),
                    ("password", NEW_PASSWORD),
                ],
            )
            .await
            .assert_status(422);
    }
    // The budget is spent: even the right current password is refused, with no hashing.
    client
        .post_form(
            "/password/change",
            &[("current_password", PASSWORD), ("password", NEW_PASSWORD)],
        )
        .await
        .assert_status(429);
    assert!(onrush_auth::verify_password(
        PASSWORD,
        &user_row(&h.state).await.password_hash
    ));
    // Another account is not affected: it has its own key.
    let other = h.client();
    other
        .post_form(
            "/register",
            &[("email", "bob@example.com"), ("password", PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
    other
        .post_form(
            "/password/change",
            &[("current_password", PASSWORD), ("password", NEW_PASSWORD)],
        )
        .await
        .assert_redirect("/dashboard");
}

#[tokio::test]
async fn log_out_everywhere_keeps_this_device_and_ends_the_others() {
    let h = harness().await;
    let here = h.client();
    let there = h.client();
    sign_up(&here).await;
    there
        .post_form("/login", &[("email", EMAIL), ("password", PASSWORD)])
        .await
        .assert_redirect("/dashboard");
    let before = here.cookie("_rush_session");
    here.post_form("/sessions/revoke", &[])
        .await
        .assert_redirect("/dashboard");
    assert_ne!(before, here.cookie("_rush_session"));
    here.get("/dashboard").await.assert_ok();
    there.get("/dashboard").await.assert_status(303);
    assert_eq!(user_row(&h.state).await.auth_version, Some(1));
}

#[tokio::test]
async fn a_revoked_cookie_names_no_actor_even_without_loading_the_row() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let user = user_row(&h.state).await;
    let session = Session::empty();
    session.put_user_id(user.id);
    session.put("_rush_auth_version", "0".to_string());
    assert_eq!(
        actor_from_session_checked(&session, &h.state).await,
        Actor::user(user.id)
    );
    onrush_auth::revoke_sessions::<RUser>(h.state.repo(), user.id)
        .await
        .unwrap();
    assert_eq!(
        actor_from_session_checked(&session, &h.state).await,
        Actor::Anonymous
    );
}

// ---- CSRF and the peer limit ----

#[tokio::test]
async fn every_post_needs_a_csrf_token() {
    let h = harness().await;
    let client = h.client();
    sign_up(&client).await;
    let form = [("content-type", "application/x-www-form-urlencoded")];
    for path in [
        "/register",
        "/login",
        "/logout",
        "/password/reset",
        "/password/reset/anything",
        "/confirm",
        "/password/change",
        "/sessions/revoke",
    ] {
        client
            .request("POST", path, &form, "email=a%40b.c&password=x".to_string())
            .await
            .assert_status(403);
    }
    // The refused posts changed nothing.
    client.get("/dashboard").await.assert_ok();
    assert_eq!(user_row(&h.state).await.auth_version, None);
}

#[tokio::test]
async fn the_peer_limit_comes_before_any_work() {
    let h = harness_with(AuthConfig::new().peer_limit(RateLimit::new(3, Duration::from_secs(60))))
        .await;
    let client = h.client();
    for _ in 0..3 {
        client.get("/login").await.assert_ok();
    }
    client.get("/login").await.assert_status(429);
}

#[tokio::test]
async fn sign_ups_are_limited_for_each_identity() {
    let h = harness_with(
        AuthConfig::new().register_limiter(RateLimiter::new(2, Duration::from_secs(900))),
    )
    .await;
    let client = h.client();
    for _ in 0..2 {
        client
            .post_form("/register", &[("email", "bad"), ("password", PASSWORD)])
            .await
            .assert_status(422);
    }
    client
        .post_form("/register", &[("email", "bad"), ("password", PASSWORD)])
        .await
        .assert_status(429);
    sign_up(&client).await;
}
