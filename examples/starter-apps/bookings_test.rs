mod common;

#[tokio::test]
async fn a_room_is_available_again_after_cancellation() {
    let host = common::signed_in_client().await;
    let guest = second_browser(&host).await;
    let slot = [("room", "A"), ("slot", "10")];
    let created = host.post_form("/reservations", &slot).await;
    let path = created.redirect_target().unwrap();
    let later = host
        .post_form("/reservations", &[("room", "A"), ("slot", "11")])
        .await;
    assert!(later.redirect_target().is_some());
    guest.get(path).await.assert_status(404);
    guest.submit("delete", path, &[]).await.assert_status(404);
    guest
        .post_form("/reservations", &slot)
        .await
        .assert_status(409);
    let other = guest
        .post_form("/reservations", &[("room", "B"), ("slot", "10")])
        .await;
    let other_path = other.redirect_target().unwrap();
    guest
        .submit("put", other_path, &slot)
        .await
        .assert_status(409);
    host.submit("delete", path, &[])
        .await
        .assert_redirect("/reservations");
    guest
        .submit("put", other_path, &slot)
        .await
        .assert_redirect(other_path);
}
