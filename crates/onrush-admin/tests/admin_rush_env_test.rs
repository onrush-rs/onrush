//! `RUSH_ENV=test` read by `Config::from_env()` on a public bind (a staging or preview server)
//! must not open the admin. Only `Config::for_test()` does. A remote client controls the `Host`
//! header, so it sends `Host: localhost`, and the admin must still answer `404`.
//!
//! This file has one test: it sets process environment variables.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A note.
#[derive(Clone, toasty::Model, Resource)]
#[table = "re_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

#[tokio::test]
async fn rush_env_test_from_env_on_a_public_bind_keeps_the_admin_closed() {
    // SAFETY: the only test in this binary, and it sets the variables before any other thread
    // reads the environment.
    unsafe {
        std::env::set_var("RUSH_ENV", "test");
        std::env::set_var("BIND_IP", "0.0.0.0");
        std::env::set_var(
            "SECRET_KEY_BASE",
            "staging-secret-0123456789-abcdefghijklmnopqrstuvwxyz",
        );
        std::env::remove_var("DATABASE_URL");
    }
    let config = Config::from_env().expect("a test-environment config on a public bind");
    assert!(config.environment.is_test());
    assert!(!config.test_harness, "from_env never sets the marker");

    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let app = Onrush::new(config, repo).startup().await.unwrap();
    let state = app.state().clone();
    assert!(state.is_test() && !state.is_test_harness());
    let raw = Router::new().admin_resource::<Note>("/admin/notes");
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let client = TestClient::from_final(router, state);

    // `TestClient` sends `Host: localhost`, as a remote attacker can.
    client.get("/admin/notes").await.assert_status(404);
    client
        .request("GET", "/admin/notes", &[("host", "127.0.0.1")], "")
        .await
        .assert_status(404);
}
