use onrush::prelude::Changeset;
use onrush_test::TestClient;

async fn second_browser(first: &TestClient) -> TestClient {
    let browser = first.new_browser();
    browser
        .log_in_new(
            Changeset::<User>::new()
                .put(User::EMAIL, "other@example.test")
                .put(User::PASSWORD_HASH, "fake".to_owned()),
        )
        .await;
    browser
}
