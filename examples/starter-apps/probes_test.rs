mod common;

#[tokio::test]
async fn failure_is_emitted_once_and_the_dashboard_is_private() {
    let client = common::signed_in_client().await;
    let mut failures = client.state().pubsub().listen::<probes::workflow::Failed>();
    let failed = [
        ("sample", "a"),
        ("host", "down.test"),
        ("latency", "42"),
        ("healthy", "false"),
    ];
    let slow = [
        ("sample", "b"),
        ("host", "slow.test"),
        ("latency", "501"),
        ("healthy", "true"),
    ];
    client
        .post_form("/probe", &failed)
        .await
        .assert_redirect("/status");
    let id = failures.try_recv().unwrap().0;
    client
        .get(&format!("/readings/{id}"))
        .await
        .assert_ok()
        .assert_text_contains("down.test");
    client.post_form("/probe", &failed).await.assert_status(409);
    client
        .post_form("/probe", &slow)
        .await
        .assert_redirect("/status");
    client
        .post_form("/probe", &[("latency", "-1")])
        .await
        .assert_status(422);
    let mut normal = slow;
    normal[0] = ("sample", "c");
    normal[1] = ("host", "normal.test");
    normal[2] = ("latency", "500");
    client
        .post_form("/probe", &normal)
        .await
        .assert_redirect("/status");
    assert!(failures.try_recv().is_err());
    let board = client.get("/status").await;
    board
        .assert_ok()
        .assert_text_contains("down.test")
        .assert_text_contains("slow.test");
    assert!(!board.text().contains("normal.test"));
    assert!(!board.text().contains("Recent changes"));
    client.new_browser().get("/status").await.assert_status(401);
    let other = second_browser(&client).await;
    let board = other.get("/status").await;
    board.assert_ok();
    assert!(!board.text().contains(".test"));
    // The same sample ID is valid in a different account.
    other
        .post_form("/probe", &slow)
        .await
        .assert_redirect("/status");
}
