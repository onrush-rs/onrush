//! htmx-aware error fragments, with the app's `errors/_{status}.html` templates.
//!
//! Own integration binary: the template environment is process-global.

use std::path::PathBuf;
use std::sync::OnceLock;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    routing::get,
};
use onrush_core::{Config, Error};
use onrush_web::{Onrush, PolicyRouter};
use tower::ServiceExt;

fn templates() {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("error-fragments").remove_at_exit();
        std::fs::create_dir_all(dir.join("errors")).unwrap();
        let w = |name: &str, body: &str| std::fs::write(dir.join(name), body).unwrap();
        w("errors/404.html", "FULL404 {{ message }}");
        w("errors/default.html", "FULLDEF {{ status }}");
        w(
            "errors/_404.html",
            "FRAG404 {{ message }} fragment={{ fragment }}",
        );
        w(
            "errors/_default.html",
            "FRAGDEF {{ status }} {{ kind }}{% for e in errors %}[{{ e.field }}]{% endfor %}",
        );
        onrush_view::templating::configure_dir(dir.clone());
        dir
    });
}

async fn app() -> Router {
    templates();
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    let raw = Router::new()
        .route(
            "/missing",
            get(|| async { Err::<&str, _>(Error::not_found("the post")) }),
        )
        .route(
            "/invalid",
            get(|| async {
                let mut e = onrush_core::error::ValidationErrors::new();
                e.add("title", "can't be blank");
                Err::<&str, _>(Error::Validation(e))
            }),
        )
        .route(
            "/boom",
            get(|| async { Err::<&str, _>(Error::internal("db exploded")) }),
        )
        .route("/only-post", axum::routing::post(|| async { "ok" }));
    onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap()
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

const HX: &[(&str, &str)] = &[("HX-Request", "true"), ("Accept", "text/html")];

fn assert_retargeted(h: &axum::http::HeaderMap) {
    assert_eq!(h["hx-retarget"], "#rush-flash");
    assert_eq!(h["hx-reswap"], "innerHTML");
    let vary = h
        .get_all(header::VARY)
        .iter()
        .map(|v| v.to_str().unwrap().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(",");
    for name in [
        "accept",
        "hx-request",
        "hx-request-type",
        "hx-boosted",
        "hx-history-restore-request",
    ] {
        assert!(vary.contains(name), "{name} missing from Vary: {vary}");
    }
    assert!(!h.contains_key("hx-refresh"));
}

#[tokio::test]
async fn htmx_404_gets_the_status_fragment_and_retarget_headers() {
    let app = app().await;
    let (s, h, b) = call(&app, "GET", "/missing", HX).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the error status is kept");
    assert_eq!(b, "FRAG404 the post fragment=true");
    assert_retargeted(&h);
    // Security headers and the request id survive.
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(h.contains_key("x-request-id"));

    // An unmatched URL never reaches a pipeline: the outer layer does the same.
    let (s, h, b) = call(&app, "GET", "/nope", HX).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(b.starts_with("FRAG404"), "{b}");
    assert_retargeted(&h);
}

#[tokio::test]
async fn htmx_403_422_and_500_use_the_default_fragment() {
    let app = app().await;

    let (s, h, b) = call(&app, "POST", "/only-post", HX).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(b, "FRAGDEF 403 csrf");
    assert_retargeted(&h);

    let (s, h, b) = call(&app, "GET", "/invalid", HX).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(b, "FRAGDEF 422 validation[title]");
    assert_retargeted(&h);

    let (s, h, b) = call(&app, "GET", "/boom", HX).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(b, "FRAGDEF 500 internal");
    assert!(!b.contains("exploded"));
    assert_retargeted(&h);
}

#[tokio::test]
async fn boosted_history_restore_and_full_requests_get_the_whole_page() {
    let app = app().await;
    for extra in [
        ("HX-Boosted", "true"),
        ("HX-History-Restore-Request", "true"),
        ("HX-Request-Type", "full"),
    ] {
        let mut headers = HX.to_vec();
        headers.push(extra);
        let (s, h, b) = call(&app, "GET", "/missing", &headers).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(b, "FULL404 the post", "{extra:?}");
        assert!(!h.contains_key("hx-retarget"), "{extra:?}");
        assert!(!h.contains_key("hx-reswap"), "{extra:?}");
    }
}

#[tokio::test]
async fn a_plain_browser_request_still_gets_the_whole_page() {
    let app = app().await;
    let (_, h, b) = call(&app, "GET", "/missing", &[("Accept", "text/html")]).await;
    assert_eq!(b, "FULL404 the post");
    assert!(!h.contains_key("hx-retarget"));
    // The page varies on the htmx headers, so a cache cannot hand it to htmx.
    let vary = h
        .get_all(header::VARY)
        .iter()
        .map(|v| v.to_str().unwrap().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(",");
    assert!(vary.contains("hx-request"), "{vary}");
}

#[tokio::test]
async fn json_is_unaffected_by_the_htmx_header() {
    let app = app().await;
    let (s, h, b) = call(
        &app,
        "GET",
        "/missing",
        &[("HX-Request", "true"), ("Accept", "application/json")],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(b, r#"{"code":"not_found","error":"the post"}"#);
    assert!(!h.contains_key("hx-retarget"));
    assert!(!h.contains_key("hx-reswap"));
}
