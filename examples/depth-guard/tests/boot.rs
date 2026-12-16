//! The guarded app still serves its pages and runs its actions. The guard itself is the compile
//! of `src/main.rs` (see the library docs); this test proves that the boxed handlers answer.

use onrush::prelude::*;
use onrush_test::TestClient;

async fn client() -> TestClient {
    let (app, router) = depth_guard::build_app(Config::for_test()).await.unwrap();
    let state = app.state().clone();
    let router = app.final_router(router).await.unwrap();
    let client = TestClient::from_final(router, state);
    client
        .log_in_new(Changeset::<depth_guard::User>::new().put(depth_guard::User::ROLE, "manager"))
        .await;
    client
}

#[tokio::test]
async fn pages_and_actions_answer_through_the_boxed_handlers() {
    let client = client().await;
    client.get("/orders").await.assert_ok();
    client.get("/orders/new").await.assert_ok();

    // A collection action creates a row; the member pages and actions follow.
    let opened = client.post_form("/orders/open", &[]).await;
    opened.assert_status(303);
    let id: String = opened.created_id();
    client
        .get(&format!("/orders/{id}"))
        .await
        .assert_ok()
        .assert_text_contains("open");
    client
        .post_form(&format!("/orders/{id}/add_item"), &[])
        .await
        .assert_status(303);

    // The nested children: their index pages answer too.
    client.get(&format!("/orders/{id}/lines")).await.assert_ok();
    client
        .get(&format!("/orders/{id}/payments"))
        .await
        .assert_ok();

    // The bulk route over the checked rows, then the member action of the same name.
    client
        .post_form("/orders/void", &[("ids[]", id.as_str())])
        .await
        .assert_status(303);
    client
        .get(&format!("/orders/{id}"))
        .await
        .assert_ok()
        .assert_text_contains("void");

    // The admin mount boxes its handlers too.
    client.get("/admin/orders").await.assert_ok();
}
