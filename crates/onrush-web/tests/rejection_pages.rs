//! Every framework rejection (413, 415, 429, extractor 400s, panics, CSRF and
//! origin 403s) is drawn by the error-page renderer, not by the layer that raised it.
//!
//! Own integration binary: the dev-mode panic test builds a development app.

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::DefaultBodyLimit,
    http::{HeaderMap, Request, StatusCode, header},
    middleware::from_fn_with_state,
    response::IntoResponse,
    routing::{get, post},
};
use onrush_core::{Config, Environment};
use onrush_web::error_pages;
use onrush_web::ratelimit::{RateLimit, rate_limit_layer};
use onrush_web::{AppState, FormData, Onrush, Params, PolicyRouter, UploadLimits};
use std::time::Duration;
use tower::ServiceExt;

async fn app_with(config: Config, hooks: Router<AppState>, browser: Router<AppState>) -> Router {
    let onrush = Onrush::stateless(config).await.unwrap();
    let state = onrush.state().clone();
    onrush
        .final_router(
            PolicyRouter::browser(browser, state)
                .merge(PolicyRouter::independently_authenticated(hooks)),
        )
        .await
        .unwrap()
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

fn req(method: &str, uri: &str, accept: Option<&str>, body: Body) -> Request<Body> {
    let mut r = Request::builder().method(method).uri(uri);
    if let Some(a) = accept {
        r = r.header(header::ACCEPT, a);
    }
    r.body(body).unwrap()
}

fn small_body_config() -> Config {
    let mut config = Config::for_test();
    config.max_body_bytes = 32;
    config
}

fn is_page(body: &str) -> bool {
    body.contains("<html") && body.contains("</html>")
}

#[tokio::test]
async fn an_oversized_content_length_is_a_negotiated_413() {
    let hooks = Router::new().route(
        "/hook/echo",
        post(|body: Bytes| async move { body.len().to_string() }),
    );
    let app = app_with(small_body_config(), hooks, Router::new()).await;

    let big = || "x".repeat(64);
    let (s, h, b) = send(&app, req("POST", "/hook/echo", None, Body::from(big()))).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(is_page(&b) && b.contains("413"), "{b}");
    assert!(b.contains("The request body is too large."), "{b}");
    assert_eq!(h[header::VARY], "Accept");

    let (s, h, b) = send(
        &app,
        req(
            "POST",
            "/hook/echo",
            Some("application/json"),
            Body::from(big()),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        b,
        r#"{"code":"payload_too_large","error":"The request body is too large."}"#
    );
}

#[tokio::test]
async fn a_streaming_overflow_is_the_same_413() {
    let hooks = Router::new()
        .route(
            "/hook/read",
            post(|body: Bytes| async move { body.len().to_string() }),
        )
        .layer(DefaultBodyLimit::disable());
    let app = app_with(small_body_config(), hooks, Router::new()).await;

    let stream = || {
        Body::from_stream(tokio_stream::iter(
            (0..8).map(|_| Ok::<_, std::io::Error>(Bytes::from_static(b"0123456789"))),
        ))
    };
    let (s, _, b) = send(&app, req("POST", "/hook/read", None, stream())).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(is_page(&b) && b.contains("413"), "{b}");

    let (s, h, b) = send(
        &app,
        req("POST", "/hook/read", Some("application/json"), stream()),
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert!(b.starts_with(r#"{"code":"#), "{b}");
}

fn multipart(parts: &[(&str, Option<&str>, &[u8])]) -> Request<Body> {
    let boundary = "rejection-boundary";
    let mut body: Vec<u8> = Vec::new();
    for (name, filename, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match filename {
            Some(f) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\n\
                     Content-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            ),
        }
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Request::builder()
        .method("POST")
        .uri("/hook/up")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn upload_and_extractor_rejections_are_styled_and_name_their_limit() {
    let hooks = Router::new()
        .route(
            "/hook/up",
            post(|form: FormData| async move { form.files("f").len().to_string() }),
        )
        .layer(axum::Extension(UploadLimits::new().per_file(64)))
        .route(
            "/hook/params",
            post(|p: Params| async move { p.0.len().to_string() }),
        );
    let app = app_with(Config::for_test(), hooks, Router::new()).await;

    // A part over the per-file limit.
    let (s, _, b) = send(&app, multipart(&[("f", Some("a.bin"), &[0u8; 200])])).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(is_page(&b), "{b}");
    assert!(
        b.contains("The upload is too large (limit: 64 bytes)."),
        "{b}"
    );
    let (s, _, b) = send(&app, {
        let mut r = multipart(&[("f", Some("a.bin"), &[0u8; 200])]);
        r.headers_mut()
            .insert(header::ACCEPT, "application/json".parse().unwrap());
        r
    })
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        b,
        r#"{"code":"payload_too_large","error":"The upload is too large (limit: 64 bytes)."}"#
    );

    // Not a form at all: 415.
    let mut r = req("POST", "/hook/up", None, Body::from("{}"));
    r.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let (s, _, b) = send(&app, r).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(is_page(&b) && b.contains("415"), "{b}");
    assert!(b.contains("Unsupported form encoding"), "{b}");

    // Too many parameters.
    let many = (0..1100)
        .map(|i| format!("k{i}=v"))
        .collect::<Vec<_>>()
        .join("&");
    let mut r = req("POST", "/hook/params", None, Body::from(many));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    let (s, _, b) = send(&app, r).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(is_page(&b) && b.contains("Too many parameters."), "{b}");

    // A broken multipart envelope is a styled 400 that does not echo the parser's text.
    let mut r = req("POST", "/hook/up", None, Body::from("garbage"));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        "multipart/form-data; boundary=zzz".parse().unwrap(),
    );
    let (s, _, b) = send(&app, r).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(is_page(&b) && b.contains("400"), "{b}");
    assert!(!b.contains("invalid multipart"), "{b}");
}

#[tokio::test]
async fn a_429_is_titled_and_carries_retry_after() {
    let limiter = RateLimit::new(1, Duration::from_secs(60));
    let hooks = Router::new()
        .route("/hook/r", get(|| async { "ok" }))
        .layer(from_fn_with_state(limiter, rate_limit_layer));
    let app = app_with(Config::for_test(), hooks, Router::new()).await;

    let (s, _, _) = send(&app, req("GET", "/hook/r", None, Body::empty())).await;
    assert_eq!(s, StatusCode::OK);

    let (s, h, b) = send(&app, req("GET", "/hook/r", None, Body::empty())).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(b.contains("429 Too Many Requests"), "{b}");
    assert!(b.contains("Too many requests. Please slow down."), "{b}");
    assert!(!b.contains("bad request"), "{b}");
    assert!(
        h[header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            >= 1
    );

    let (s, h, b) = send(
        &app,
        req("GET", "/hook/r", Some("application/json"), Body::empty()),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert!(h.contains_key(header::RETRY_AFTER));
    assert!(b.starts_with(r#"{"code":"#), "{b}");
}

fn panicking() -> Router<AppState> {
    Router::new().route(
        "/hook/boom",
        get(|| async {
            if true {
                panic!("kaboom secret: no such table");
            }
            "unreachable".into_response()
        }),
    )
}

#[tokio::test]
async fn a_production_panic_is_a_styled_500_without_the_payload() {
    // Not development, so the panic detail must stay out of the response.
    let config = Config::for_test();
    let app = app_with(config, panicking(), Router::new()).await;

    let (s, h, b) = send(&app, req("GET", "/hook/boom", None, Body::empty())).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(is_page(&b) && b.contains("500"), "{b}");
    assert!(b.contains("Something went wrong on our end."), "{b}");
    assert!(!b.contains("kaboom") && !b.contains("no such table"), "{b}");
    assert!(
        h[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );

    let (s, h, b) = send(
        &app,
        req("GET", "/hook/boom", Some("application/json"), Body::empty()),
    )
    .await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        b,
        r#"{"code":"panic","error":"Something went wrong on our end."}"#
    );
}

#[tokio::test]
async fn a_development_panic_still_shows_its_hints() {
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let app = app_with(config, panicking(), Router::new()).await;

    let (s, _, b) = send(&app, req("GET", "/hook/boom", None, Body::empty())).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(b.contains("The handler panicked."), "{b}");
    assert!(
        b.contains("the table doesn&#x27;t exist yet") || b.contains("the table doesn't exist yet"),
        "{b}"
    );
}

#[tokio::test]
async fn csrf_and_origin_rejections_carry_their_own_kinds() {
    let pages = error_pages::from_fn(|_, page| {
        Some(
            (
                page.status,
                format!("kind={} msg={}", page.kind.as_str(), page.message),
            )
                .into_response(),
        )
    });
    let onrush = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .error_pages(pages);
    let state = onrush.state().clone();
    let raw = Router::new().route("/things", post(|| async { "created" }));
    let app = onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap();

    let form = |extra: &[(&str, &str)]| {
        let mut r = Request::builder()
            .method("POST")
            .uri("/things")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::HOST, "localhost");
        for (k, v) in extra {
            r = r.header(*k, *v);
        }
        r.body(Body::from("title=hi")).unwrap()
    };

    // No token: CSRF.
    let (s, _, b) = send(&app, form(&[])).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.starts_with("kind=csrf msg="), "{b}");

    // Cross-site: the origin check fires first.
    let (s, _, b) = send(
        &app,
        form(&[
            ("origin", "https://evil.example"),
            ("sec-fetch-site", "cross-site"),
        ]),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.starts_with("kind=origin msg="), "{b}");
}
