//! Scaffold smoke (uuid lane) regression: copied into the generated app by CI.
//! The uuid twin of `actor_isolation_i64.rs`: the same owner scoping, with record ids
//! that are uuids read off the create redirect instead of "row 1".
use onrush::prelude::*;
use onrush_test::TestClient;

#[tokio::test]
async fn generated_uuid_actor_routes_hide_other_owners_and_protect_attachments() {
    let (app, routes) = smoke::build_app(Config::for_test()).await.unwrap();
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
    let created = alice
        .post_form("/notes", &[("title", "Alice private note")])
        .await;
    let note = created
        .redirect_target()
        .expect("create redirects to the new note")
        .to_string();
    assert!(note.starts_with("/notes/"), "unexpected redirect {note}");
    // The id is a uuid, not a row number.
    let id = note.trim_start_matches("/notes/");
    assert!(
        Uuid::parse_str(id).is_ok(),
        "the note id should be a uuid, got {id:?}"
    );

    anonymous.get("/notes").await.assert_status(401);
    bob.get(&note).await.assert_status(404);
    bob.get(&format!("{note}/edit")).await.assert_status(404);
    let listing = bob.get("/notes").await;
    listing.assert_ok();
    assert!(!listing.text().contains("Alice private note"));
    bob.submit("put", &note, &[("title", "intrusion")])
        .await
        .assert_status(404);
    bob.post_multipart(
        &format!("{note}/cover"),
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
    bob.submit("delete", &note, &[]).await.assert_status(404);
    alice
        .get(&note)
        .await
        .assert_ok()
        .assert_text_contains("Alice private note");
}
