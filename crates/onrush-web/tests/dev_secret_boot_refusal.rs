//! `Onrush::serve` refuses to expose a listener whose sessions would be signed with
//! the published development `SECRET_KEY_BASE`.
//!
//! `Config::from_env` only rejects that constant under `RUSH_ENV=production`, and
//! `RUSH_ENV` silently defaults to development — so a deployment that forgot the
//! variable used to boot on a signing key anyone can read in this repository, which
//! is enough to forge a session cookie for any user.

use onrush_core::Config;
use onrush_orm::Repo;
use onrush_web::app::Onrush;

#[tokio::test]
async fn serve_refuses_the_dev_secret_on_a_non_loopback_bind() {
    let mut config = Config::for_test(); // carries Config::DEV_SECRET
    // A documentation-only (TEST-NET-1) address: never assigned to a local
    // interface, so should the refusal ever regress the bind fails immediately and
    // this test reports a mismatched message instead of serving forever.
    config.bind_addr = "192.0.2.1:4321".parse().unwrap();

    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let app = Onrush::new(config, repo);
    let err = app
        .serve(axum::Router::new())
        .await
        .expect_err("serve must refuse to bind a public address with the dev secret");

    let msg = err.to_string();
    assert!(
        msg.contains("SECRET_KEY_BASE"),
        "boot error should name the dev secret as the reason: {msg}"
    );
    assert!(
        msg.contains("generate one with `rush gen secret`"),
        "boot error should say how to fix it: {msg}"
    );
}

#[tokio::test]
async fn startup_refuses_unmarked_loopback_with_published_secret() {
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Development;
    config.local_dev_run = false;
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let app = Onrush::new(config, repo);
    let error = app
        .startup()
        .await
        .err()
        .expect("unmarked dev secret must fail");
    assert!(error.to_string().contains("SECRET_KEY_BASE"));
}
