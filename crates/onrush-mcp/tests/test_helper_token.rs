//! `TestClient::mcp_token` / `mcp_call`: the helpers of `onrush-test` run the real flow of the
//! built-in OAuth server, so the token they return is one that the server issued.

mod common;

use onrush_mcp::{Mcp, OAuth};
use onrush_test::TestClient;
use serde_json::json;

const CLIENT: &str = "pos-agent";
const REDIRECT: &str = "http://localhost:9999/callback";

async fn client(oauth: OAuth) -> TestClient {
    let state = onrush_test::app_state().build().await;
    let router = Mcp::new("helper-test")
        .add_tool(common::whoami_tool())
        .oauth(oauth)
        .routes("/mcp");
    TestClient::new(router, state)
}

#[allow(deprecated)] // the deprecated-but-working dynamic registration opt-in
fn dynamic() -> OAuth {
    OAuth::builtin()
        .require_scope("mcp:read")
        .allow_dynamic_registration()
}

fn enrolled() -> OAuth {
    OAuth::builtin()
        .require_scope("mcp:read")
        .client(CLIENT, [REDIRECT])
}

#[tokio::test]
async fn a_dynamically_registered_client_gets_a_token_that_the_server_accepts() {
    let client = client(dynamic()).await;

    // No token: the endpoint refuses.
    client
        .mcp_rpc("/mcp", None, "tools/list", json!({}))
        .await
        .assert_status(401);

    let token = client.mcp_token(7_i64, &["mcp:read"]).await;
    let reply = client.mcp_call(&token, "whoami", json!({})).await;
    reply.assert_ok();
    assert_eq!(reply.mcp_content(), json!({"user": 7}));
}

#[tokio::test]
async fn an_enrolled_client_is_named_with_the_builder() {
    let client = client(enrolled()).await;
    let token = client
        .mcp_oauth(9_i64)
        .client(CLIENT, REDIRECT)
        .scopes(["mcp:read"])
        .token()
        .await;
    let reply = client.mcp_call(&token, "whoami", json!({})).await;
    assert_eq!(reply.mcp_content(), json!({"user": 9}));
}

#[tokio::test]
async fn the_token_belongs_to_the_user_that_was_asked_for() {
    let client = client(dynamic()).await;
    let first = client.mcp_token(1_i64, &["mcp:read"]).await;
    let second = client.mcp_token(2_i64, &["mcp:read"]).await;
    assert_eq!(
        client
            .mcp_call(&first, "whoami", json!({}))
            .await
            .mcp_content(),
        json!({"user": 1})
    );
    assert_eq!(
        client
            .mcp_call(&second, "whoami", json!({}))
            .await
            .mcp_content(),
        json!({"user": 2})
    );
}

#[tokio::test]
async fn the_callers_own_session_is_untouched() {
    let client = client(dynamic()).await;
    client.log_in(5_i64);
    let before = client.cookie("_rush_session");
    let _ = client.mcp_token(7_i64, &["mcp:read"]).await;
    assert_eq!(client.cookie("_rush_session"), before);
}

#[tokio::test]
#[should_panic(expected = "does not allow dynamic client registration")]
async fn an_app_without_registration_needs_a_named_client() {
    let client = client(enrolled()).await;
    let _ = client.mcp_token(7_i64, &["mcp:read"]).await;
}

#[tokio::test]
#[should_panic(expected = "GET /authorize did not redirect")]
async fn an_unenrolled_client_is_refused_by_the_real_server() {
    let client = client(enrolled()).await;
    let _ = client
        .mcp_oauth(7_i64)
        .client("someone-else", REDIRECT)
        .token()
        .await;
}

#[tokio::test]
#[should_panic(expected = "invalid_scope")]
async fn an_unsupported_scope_is_refused_by_the_real_server() {
    let client = client(enrolled()).await;
    let _ = client
        .mcp_oauth(7_i64)
        .client(CLIENT, REDIRECT)
        .scopes(["admin:everything"])
        .token()
        .await;
}

#[tokio::test]
async fn two_scopes_pass_the_consent_page_of_a_registered_client() {
    // Two scopes travel through the hidden fields of the consent page as one value.
    #[allow(deprecated)]
    let oauth = OAuth::builtin()
        .require_scope("mcp:read")
        .scope("mcp:write")
        .allow_dynamic_registration();
    let client = client(oauth).await;
    let token = client.mcp_token(3_i64, &["mcp:read", "mcp:write"]).await;
    let reply = client.mcp_call(&token, "whoami", json!({})).await;
    assert_eq!(reply.mcp_content(), json!({"user": 3}));
}

/// `scopes` takes any list of strings: the old slice form, an array and a `Vec<String>` all
/// compile (a compile check, so it never runs).
/// Clippy asks to drop the `&` of the old form: the check keeps it on purpose.
#[allow(dead_code, clippy::needless_borrows_for_generic_args)]
fn scopes_take_any_list_of_strings(client: &onrush_test::TestClient) {
    let _ = client.mcp_oauth(1_i64).scopes(&["mcp:read"]);
    let slice: &[&str] = &["mcp:read", "mcp:write"];
    let _ = client.mcp_oauth(1_i64).scopes(slice);
    let _ = client.mcp_oauth(1_i64).scopes(["mcp:read"]);
    let _ = client.mcp_oauth(1_i64).scopes(vec!["mcp:read".to_string()]);
    let _ = client.mcp_oauth(1_i64).scopes(Vec::<&str>::new());
}
