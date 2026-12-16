//! Scaffold smoke (i64 lane) regression: copied into the generated PostgreSQL app by CI.
//! The i64 twin of `actor_isolation_uuid.rs`: record ids are row numbers, and the app
//! boots on the fresh database `tests/common/mod.rs` creates (`TEST_DATABASE_URL`).
mod common;

use onrush_test::TestClient;

#[tokio::test]
async fn generated_actor_routes_hide_other_owners_and_protect_attachments() {
    let (app, routes) = smoke_i64::build_app(common::test_config().await).await.unwrap();
    let state = app.state().clone();
    let router = app.final_router(routes).await.unwrap();
    let alice = TestClient::from_final(router.clone(), state.clone());
    let bob = TestClient::from_final(router.clone(), state.clone());
    let anonymous = TestClient::from_final(router, state);
    for (client, email) in [(&alice, "alice@example.test"), (&bob, "bob@example.test")] {
        client
            .post_form(
                "/register",
                &[
                    ("email", email),
                    ("password", "correct horse battery staple"),
                ],
            )
            .await
            .assert_redirect("/dashboard");
    }
    alice
        .post_form("/notes", &[("title", "Alice private note")])
        .await
        .assert_redirect("/notes/1");
    anonymous.get("/notes").await.assert_status(401);
    bob.get("/notes/1").await.assert_status(404);
    bob.get("/notes/1/edit").await.assert_status(404);
    let listing = bob.get("/notes").await;
    listing.assert_ok();
    assert!(!listing.text().contains("Alice private note"));
    bob.submit("put", "/notes/1", &[("title", "intrusion")])
        .await
        .assert_status(404);
    bob.post_multipart(
        "/notes/1/cover",
        &[],
        &[(
            "cover",
            "intrusion.txt",
            "text/plain",
            b"blocked".as_slice(),
        )],
    )
    .await
    .assert_status(404);
    bob.submit("delete", "/notes/1", &[])
        .await
        .assert_status(404);
    alice
        .get("/notes/1")
        .await
        .assert_ok()
        .assert_text_contains("Alice private note");
}
