//! The admin runs only in development, so this test boots the blog with a development
//! config. It lives in its own test binary on purpose: a development app mounts the dev
//! agent routes into the process-wide route registry, and the unit tests in `src/lib.rs`
//! assert that a non-development app has none.

use blog::build_app;
use onrush::prelude::*;
use onrush_test::TestClient;

async fn dev_app() -> (TestClient, Repo) {
    let mut config = Config::for_test();
    config.environment = onrush::core::Environment::Development;
    let (app, router) = build_app(config)
        .await
        .expect("the app boots in development");
    let state = app.state().clone();
    let repo = state.repo().clone();
    let router = app.final_router(router).await.expect("final router");
    // `TestClient` sends no `Host`, and the development gate of the admin needs one.
    let router = router.layer(onrush::web::axum::middleware::from_fn(
        |mut req: onrush::web::axum::extract::Request,
         next: onrush::web::axum::middleware::Next| async move {
            req.headers_mut()
                .entry(onrush::web::axum::http::header::HOST)
                .or_insert(onrush::web::axum::http::HeaderValue::from_static(
                    "localhost",
                ));
            next.run(req).await
        },
    ));
    (TestClient::from_final(router, state), repo)
}

/// The actor picker of the admin offers the users of the blog (`AdminActorChoices`) in a
/// select list.
#[tokio::test]
async fn the_admin_picker_lists_the_blogs_users() {
    let (client, repo) = dev_app().await;
    for email in ["ada@example.com", "bea@example.com"] {
        let changeset = Changeset::new()
            .put(blog::User::EMAIL, email)
            .put(blog::User::PASSWORD_HASH, "x");
        repo.create_with::<blog::User>(changeset).await.unwrap();
    }
    let page = client.get("/admin/posts").await;
    page.assert_ok()
        .assert_text_contains("<select")
        .assert_text_contains("ada@example.com")
        .assert_text_contains("bea@example.com");
}

/// The admin index offers the collection action `draft` to an actor that may create a post.
/// A visitor who has not signed in acts as Anonymous, who cannot create, so the form is
/// hidden for them.
#[tokio::test]
async fn the_admin_index_offers_the_draft_action_to_a_signed_in_user() {
    let (client, repo) = dev_app().await;
    let anonymous = client.get("/admin/posts").await;
    anonymous.assert_ok();
    assert!(!anonymous.text().contains("/admin/posts/draft"));

    let changeset = Changeset::new()
        .put(blog::User::EMAIL, "ada@example.com")
        .put(blog::User::PASSWORD_HASH, "x");
    let ada = repo.create_with::<blog::User>(changeset).await.unwrap();
    // The key is private to the crate, but the row serializes it.
    let id: Uuid = serde_json::to_value(&ada).unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    client.log_in(id);
    client
        .get("/admin/posts")
        .await
        .assert_ok()
        .assert_text_contains("/admin/posts/draft");
}
