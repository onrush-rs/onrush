//! `TestResponse::visible_text`, `created_id`, and a `TestClient` that several tasks share.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use onrush_test::TestClient;
use onrush_web::AppState;
use onrush_web::middleware::session_from_state;

const ID: &str = "018f4c52-7a3b-7c1e-9a52-3f1d2b6c8e01";

async fn page() -> Html<&'static str> {
    Html(
        "<!doctype html><html><head><title>Shop</title><style>p { color: red }</style>\
         <script>var hidden = 1 < 2;</script></head><body><!-- note -->\
         <h1>Order</h1><p>Total: <b>12</b>.50 &amp; tax</p>\
         <ul><li>can&#x27;t</li><li>a\n\n   b</li></ul><br>Done&nbsp;now \u{2068}7\u{2069}\
         <a href=\"/x\">link</a>\n</body></html>",
    )
}

async fn created_json() -> Response {
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, "application/json")],
        format!("{{\"id\":\"{ID}\",\"title\":\"Hi\"}}"),
    )
        .into_response()
}

async fn created_number() -> Response {
    (StatusCode::CREATED, "{\"id\":42}").into_response()
}

async fn created_redirect() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, format!("/posts/{ID}?flash=1"))],
    )
        .into_response()
}

async fn edit_redirect() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(
            header::LOCATION,
            format!("http://localhost/posts/{ID}/edit"),
        )],
    )
        .into_response()
}

async fn nested_redirect() -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, "/orders/7/lines/9")],
    )
        .into_response()
}

async fn htmx_redirect() -> Response {
    ([("hx-redirect", format!("/posts/{ID}"))], "").into_response()
}

async fn nothing() -> &'static str {
    "ok"
}

/// Reports the flag that `prime_session` put in the session.
async fn seen(State(state): State<AppState>, headers: HeaderMap) -> String {
    let session = session_from_state(&headers, &state);
    session.get("seen").unwrap_or_else(|| "no".into())
}

async fn client() -> TestClient {
    let state = onrush_test::app_state().build().await;
    let router: Router<AppState> = Router::new()
        .route("/page", get(page))
        .route("/json", post(created_json))
        .route("/number", post(created_number))
        .route("/redirect", post(created_redirect))
        .route("/edit", post(edit_redirect))
        .route("/nested", post(nested_redirect))
        .route("/htmx", post(htmx_redirect))
        .route("/nothing", get(nothing))
        .route("/seen", get(seen));
    TestClient::new(router, state)
}

#[tokio::test]
async fn visible_text_is_what_a_person_reads() {
    let client = client().await;
    let text = client.get("/page").await.visible_text();
    assert_eq!(
        text, "Shop Order Total: 12.50 & tax can't a b Done now 7link",
        "{text}"
    );
    assert!(!text.contains('<') && !text.contains("hidden") && !text.contains("note"));
}

#[tokio::test]
async fn created_id_reads_a_json_body_or_a_redirect() {
    let client = client().await;
    // `post` of a route with no CSRF pipeline: the plain request helper is enough here.
    let json = client.request("POST", "/json", &[], "").await;
    assert_eq!(json.created_id::<String>(), ID);
    assert_eq!(
        client
            .request("POST", "/number", &[], "")
            .await
            .created_id::<i64>(),
        42
    );
    let redirect = client.request("POST", "/redirect", &[], "").await;
    assert_eq!(redirect.created_id::<String>(), ID);
    let edit = client.request("POST", "/edit", &[], "").await;
    assert_eq!(edit.created_id::<String>(), ID);
    // A nested member page gives the id of the child, not of the parent.
    let nested = client.request("POST", "/nested", &[], "").await;
    assert_eq!(nested.created_id::<i64>(), 9);
    // An htmx request gets a 2xx with `HX-Redirect`.
    let htmx = client.request("POST", "/htmx", &[], "").await;
    assert_eq!(htmx.created_id::<String>(), ID);
}

#[tokio::test]
async fn created_id_names_the_response_when_it_has_none() {
    let client = client().await;
    let response = client.get("/nothing").await;
    let panic = std::panic::catch_unwind(|| response.created_id::<String>()).unwrap_err();
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(message.contains("carries no id"), "{message}");
    assert!(message.contains("GET /nothing"), "{message}");
}

/// A clone is the same browser: it shares the cookie jar, and it serves parallel tasks.
/// `new_browser` is another person: it starts with an empty jar.
#[tokio::test]
async fn a_clone_shares_the_session_and_runs_in_parallel() {
    let client = client().await;
    client.prime_session(|s| s.put("seen", "yes"));
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let handle = client.clone();
            tokio::spawn(async move { handle.get("/seen").await.text() })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap(), "yes");
    }
    assert_eq!(client.new_browser().get("/seen").await.text(), "no");
}
