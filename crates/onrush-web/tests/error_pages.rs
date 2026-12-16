//! Per-app `ErrorPages` and the `errors/{status}.html` convention.
//!
//! Own integration binary: the template environment is process-global.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use onrush_core::{Config, Error};
use onrush_web::error::ErrorLocale;
use onrush_web::error_pages::{self, ErrorPages};
use onrush_web::{Onrush, PolicyRouter};
use tower::ServiceExt;

fn templates() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("error-pages").remove_at_exit();
        std::fs::create_dir_all(dir.join("errors")).unwrap();
        let w = |name: &str, body: &str| std::fs::write(dir.join(name), body).unwrap();
        w("errors/404.html", "T404 {{ status }} {{ kind }} {{ message }} lang={{ lang }}");
        w(
            "errors/default.html",
            "TDEF {{ status }} {{ heading }} {{ message }}{% for e in errors %}[{{ e.field }}]{% endfor %}",
        );
        w(
            "errors/401.html",
            "{% extends \"onrush:layout\" %}{% block content %}L401 {{ message }}{% endblock %}",
        );
        // Fails at render time: must fall back to the built-in page, status intact.
        w("errors/409.html", "{{ nothing.field }}");
        // A 500 template that fails while a panic is being rendered.
        w("errors/500.html", "{{ nothing.field }}");
        // Panics at render time: same fallback, and never a dropped request.
        w("errors/413.html", "X {{ boom() }}");
        onrush_view::templating::configure_env(|env| {
            env.add_function("boom", || -> String { panic!("template global bug") });
        });
        onrush_view::templating::configure_dir(dir.clone());
        dir
    })
}

async fn build(pages: Option<impl ErrorPages>) -> Router {
    templates();
    let mut onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    if let Some(p) = pages {
        onrush = onrush.error_pages(p);
    }
    let state = onrush.state().clone();
    let raw = Router::new()
        .route("/only-post", post(|| async { "ok" }))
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
            "/denied",
            get(|| async { Err::<&str, _>(Error::unauthorized("log in")) }),
        )
        .route(
            "/conflict",
            get(|| async { Err::<&str, _>(Error::conflict("taken")) }),
        )
        .route(
            "/toolarge",
            get(|| async { Err::<&str, _>(Error::payload_too_large("no")) }),
        )
        .route(
            "/bare",
            get(|| async { StatusCode::NOT_FOUND.into_response() }),
        )
        .route("/ok", get(|| async { "fine" }));
    // Pipeline-free routes: only the outermost layer renders their errors.
    let hooks = Router::new()
        .route(
            "/hook/busy",
            get(|| async {
                (
                    [
                        (header::RETRY_AFTER, "30"),
                        (header::WWW_AUTHENTICATE, "Bearer"),
                    ],
                    Error::conflict("busy"),
                )
            }),
        )
        .route(
            "/hook/toolarge",
            get(|| async { Err::<&str, _>(Error::payload_too_large("no")) }),
        )
        .route(
            "/hook/boom",
            get(|| async {
                if true {
                    panic!("kaboom secret");
                }
                "unreachable"
            }),
        )
        .route(
            "/hook/missing",
            get(|| async { Err::<&str, _>(Error::not_found("the hook")) }),
        );
    onrush
        .final_router(
            PolicyRouter::browser(raw, state)
                .merge(PolicyRouter::independently_authenticated(hooks)),
        )
        .await
        .unwrap()
}

type NoPages = error_pages::FnErrorPages<
    fn(&error_pages::ErrorRequest<'_>, &error_pages::ErrorPage) -> Option<axum::response::Response>,
>;

async fn plain() -> Router {
    build(None::<NoPages>).await
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    accept: Option<&str>,
    host: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(a) = accept {
        req = req.header(header::ACCEPT, a);
    }
    if let Some(h) = host {
        req = req.header(header::HOST, h);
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

#[tokio::test]
async fn app_404_template_serves_every_404_path() {
    let app = plain().await;

    let (s, h, b) = call(&app, "GET", "/nope", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "T404 404 not_found Page not found. lang=en");
    // The outer-layer / pipeline render keeps what the response already had.
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h["x-frame-options"], "DENY");
    assert!(h.contains_key("x-request-id"));
    assert_eq!(h[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert!(
        h.get_all(header::VARY)
            .iter()
            .any(|v| v.to_str().unwrap().contains("Accept"))
    );

    // `?`-bubbled NotFound: the message is the variant's own text.
    let (s, _, b) = call(&app, "GET", "/missing", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "T404 404 not_found the post lang=en");

    // A handler's own empty 404 is restyled too.
    let (s, _, b) = call(&app, "GET", "/bare", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(b.starts_with("T404"), "{b}");
}

#[tokio::test]
async fn default_template_covers_statuses_without_their_own() {
    let app = plain().await;

    // Wrong method: 405 has no template of its own.
    let (s, h, b) = call(&app, "GET", "/only-post", None, None).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert!(h.contains_key(header::ALLOW));
    assert_eq!(b, "TDEF 405 Method Not Allowed Method not allowed.");

    // CSRF rejection.
    let (s, _, b) = call(&app, "POST", "/only-post", None, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.starts_with("TDEF 403 Forbidden"), "{b}");

    // `?`-bubbled validation failure: field errors reach the template.
    let (s, _, b) = call(&app, "GET", "/invalid", None, None).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(b.contains("TDEF 422 Please fix the following"), "{b}");
    assert!(b.contains("[title]"), "{b}");
}

#[tokio::test]
async fn error_template_can_extend_the_onrush_layout() {
    let app = plain().await;
    let (s, _, b) = call(&app, "GET", "/denied", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(b.contains("L401 log in"), "{b}");
    assert!(b.contains("<html"), "{b}");
}

#[tokio::test]
async fn broken_template_falls_back_to_the_builtin_page_with_status_intact() {
    let app = plain().await;
    let (s, _, b) = call(&app, "GET", "/conflict", None, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(b.contains("409 Conflict"), "{b}");
    assert!(b.contains("taken"), "{b}");
}

#[tokio::test]
async fn json_clients_keep_the_envelope() {
    let app = plain().await;
    let (s, h, b) = call(&app, "GET", "/missing", Some("application/json"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(b, r#"{"code":"not_found","error":"the post"}"#);
    let (_, _, b) = call(&app, "GET", "/nope", Some("application/json"), None).await;
    assert_eq!(b, r#"{"code":"not_found","error":"Page not found."}"#);
}

#[tokio::test]
async fn from_fn_renderer_sees_the_request_and_none_falls_through() {
    let app = build(Some(error_pages::from_fn(|req, page| {
        if req.path() == "/skip" {
            return None;
        }
        let body = format!(
            "APP {} host={} session={} status={} kind={}",
            req.path(),
            req.host().unwrap_or("-"),
            req.session().is_some(),
            page.status.as_u16(),
            page.kind.as_str(),
        );
        Some((StatusCode::OK, body).into_response())
    })))
    .await;

    let (s, _, b) = call(&app, "GET", "/missing", None, Some("shop.example")).await;
    // The status stays that of the error, whatever the renderer's response says.
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        b,
        "APP /missing host=shop.example session=true status=404 kind=not_found"
    );

    let (s, _, b) = call(&app, "GET", "/skip", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "T404 404 not_found Page not found. lang=en");

    // JSON is never offered to the renderer.
    let (_, _, b) = call(&app, "GET", "/missing", Some("application/json"), None).await;
    assert!(b.starts_with("{\"code\""), "{b}");
}

#[tokio::test]
async fn a_panicking_renderer_falls_through_instead_of_failing() {
    let app = build(Some(error_pages::from_fn(|_, _| -> Option<_> {
        panic!("renderer bug")
    })))
    .await;
    let (s, _, b) = call(&app, "GET", "/nope", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(b.starts_with("T404"), "{b}");
}

#[tokio::test]
async fn a_panicking_template_falls_back_with_the_original_status() {
    let app = plain().await;
    for path in ["/toolarge", "/hook/toolarge"] {
        let (s, _, b) = call(&app, "GET", path, None, None).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        assert!(!b.starts_with("X ") && b.contains("413"), "{path}: {b}");
    }
}

#[tokio::test]
async fn a_failing_500_template_during_a_panic_falls_back_to_the_built_in_page() {
    let app = plain().await;
    let (s, _, b) = call(&app, "GET", "/hook/boom", None, None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(b.contains("<html") && b.contains("500"), "{b}");
    assert!(!b.contains("kaboom"), "{b}");
}

#[tokio::test]
async fn two_apps_get_their_own_renderer_and_locale() {
    let render = |tag: &'static str| {
        move |req: &error_pages::ErrorRequest<'_>, _: &error_pages::ErrorPage| {
            Some(format!("{tag} lang={}", req.locale().tag()).into_response())
        }
    };
    let a = build(Some(
        error_pages::from_fn(render("A")).locale(|_| Some(ErrorLocale::new("pl", |_| None))),
    ))
    .await;
    let b = build(Some(error_pages::from_fn(render("B")))).await;

    assert_eq!(call(&a, "GET", "/nope", None, None).await.2, "A lang=pl");
    assert_eq!(call(&b, "GET", "/nope", None, None).await.2, "B lang=en");
}

#[tokio::test]
async fn locale_is_resolved_only_when_something_renders() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let app = build(Some(error_pages::from_fn(|_, _| None).locale(|_| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        None
    })))
    .await;
    let (s, _, b) = call(&app, "GET", "/ok", None, None).await;
    assert_eq!((s, b.as_str()), (StatusCode::OK, "fine"));
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    call(&app, "GET", "/nope", None, None).await;
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn outer_layer_render_keeps_every_original_header() {
    let app = plain().await;
    for accept in [None, Some("application/json")] {
        let (s, h, b) = call(&app, "GET", "/hook/busy", accept, None).await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert_eq!(h[header::RETRY_AFTER], "30", "{accept:?}");
        assert_eq!(h[header::WWW_AUTHENTICATE], "Bearer", "{accept:?}");
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{accept:?}");
        assert_eq!(h["x-frame-options"], "DENY", "{accept:?}");
        assert!(h.contains_key("referrer-policy"), "{accept:?}");
        assert!(h.contains_key("x-request-id"), "{accept:?}");
        assert!(h[header::VARY].to_str().unwrap().contains("Accept"));
        if accept.is_some() {
            assert!(b.starts_with("{\"code\""), "{b}");
        } else {
            assert!(
                h[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
        }
    }
}

#[tokio::test]
async fn outer_layer_serves_templates_without_a_session() {
    let app = plain().await;
    let (s, h, b) = call(&app, "GET", "/hook/missing", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "T404 404 not_found the hook lang=en");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(h.contains_key("x-request-id"));

    let (s, h, b) = call(&app, "GET", "/hook/busy", None, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    // errors/409.html is broken on purpose: the built-in page, headers intact.
    assert!(b.contains("<h1>"), "{b}");
    assert_eq!(h[header::RETRY_AFTER], "30");
}

#[tokio::test]
async fn outer_layer_gives_the_app_renderer_no_session() {
    let app = build(Some(error_pages::from_fn(|req, _| {
        Some(format!("session={}", req.session().is_some()).into_response())
    })))
    .await;
    let (s, h, b) = call(&app, "GET", "/hook/missing", None, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "session=false");
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    let (_, _, b) = call(&app, "GET", "/missing", None, None).await;
    assert_eq!(b, "session=true");
}

/// An inner `CompressionLayer` gzips the error response's body; the page that
/// replaces it is plain, so no stale `Content-Encoding` may survive.
#[tokio::test]
async fn a_compressed_error_response_is_replaced_by_a_decodable_page() {
    use tower_http::compression::CompressionLayer;
    templates();
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    let raw = Router::new()
        .route(
            "/missing",
            get(|| async { Err::<&str, _>(Error::not_found("the post")) }),
        )
        .layer(CompressionLayer::new());
    let hooks = Router::new()
        .route(
            "/hook/missing",
            get(|| async { Err::<&str, _>(Error::not_found("the hook")) }),
        )
        .layer(CompressionLayer::new());
    let app = onrush
        .final_router(
            PolicyRouter::browser(raw, state)
                .merge(PolicyRouter::independently_authenticated(hooks)),
        )
        .await
        .unwrap();
    for uri in ["/missing", "/hook/missing"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = resp.into_parts();
        let body = String::from_utf8(to_bytes(body, usize::MAX).await.unwrap().to_vec())
            .unwrap_or_else(|_| panic!("{uri}: body is not plain text"));
        assert_eq!(parts.status, StatusCode::NOT_FOUND, "{uri}");
        assert!(
            !parts.headers.contains_key(header::CONTENT_ENCODING),
            "{uri}"
        );
        assert!(body.starts_with("T404 404 not_found"), "{uri}: {body}");
    }
}

#[tokio::test]
async fn the_template_sees_lang_and_vary_accept_is_not_duplicated() {
    let app = plain().await;
    let (_, h, b) = call(&app, "GET", "/missing", None, None).await;
    assert!(b.ends_with("lang=en"), "{b}");
    let vary: Vec<_> = h.get_all(header::VARY).iter().collect();
    let accepts = vary
        .iter()
        .flat_map(|v| v.to_str().unwrap().split(','))
        .filter(|t| t.trim().eq_ignore_ascii_case("accept"))
        .count();
    assert_eq!(accepts, 1, "{vary:?}");
}

async fn custom_app(raw: Router<onrush_web::AppState>) -> Router {
    templates();
    let onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    let state = onrush.state().clone();
    onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap()
}

/// A layer (or handler) attaches a `PendingErrorPage`; the renderer turns it
/// into the app's template for HTML and the envelope for JSON.
#[tokio::test]
async fn a_pending_error_page_renders_as_template_and_as_json() {
    use onrush_core::error::{ErrorKind, PendingErrorPage};
    let app = custom_app(Router::new().route(
        "/pending",
        get(|| async {
            let mut r = (StatusCode::NOT_FOUND, "x").into_response();
            r.extensions_mut().insert(
                PendingErrorPage::new(
                    StatusCode::NOT_FOUND,
                    ErrorKind::NotFound,
                    "no_such_thing",
                    "No such {what}.",
                )
                .arg("what", "gizmo")
                .retry_after(std::time::Duration::from_secs(5)),
            );
            r
        }),
    ))
    .await;
    let (s, _, b) = call(&app, "GET", "/pending", Some("text/html"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "T404 404 not_found No such gizmo. lang=en");
    let (s, h, b) = call(&app, "GET", "/pending", Some("application/json"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h[header::CONTENT_TYPE], "application/json");
    assert_eq!(b, r#"{"code":"not_found","error":"No such gizmo."}"#);
}

/// When an inner layer changes the status, the page says the status the client
/// gets, on the built-in page too (409.html is broken, so it falls back to it).
#[tokio::test]
async fn the_page_follows_the_final_status_on_the_builtin_path() {
    use onrush_core::error::{ErrorKind, PendingErrorPage};
    let app = custom_app(
        Router::new()
            .route(
                "/changed",
                get(|| async { (StatusCode::CONFLICT, Error::not_found("x")) }),
            )
            .route(
                "/changed-pending",
                get(|| async {
                    let mut r = (StatusCode::CONFLICT, "x").into_response();
                    r.extensions_mut().insert(PendingErrorPage::new(
                        StatusCode::NOT_FOUND,
                        ErrorKind::NotFound,
                        "page_not_found",
                        "Page not found.",
                    ));
                    r
                }),
            ),
    )
    .await;
    for uri in ["/changed", "/changed-pending"] {
        let (s, _, b) = call(&app, "GET", uri, Some("text/html"), None).await;
        assert_eq!(s, StatusCode::CONFLICT, "{uri}");
        assert!(b.contains("<title>409 Conflict</title>"), "{uri}: {b}");
        assert!(b.contains("<h1>Conflict</h1>"), "{uri}: {b}");
        assert!(!b.contains("404"), "{uri}: {b}");
    }
}
