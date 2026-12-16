//! htmx error fragments with no `errors/_*.html` templates: the built-in
//! `role="alert"` markup, the CSRF reload link, `htmx_target` and the app renderer.
//!
//! Own integration binary: it relies on no template engine being configured.

use std::sync::atomic::{AtomicBool, Ordering};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::get,
};
use onrush_core::{Config, Error};
use onrush_web::error_pages::{self, ErrorPages};
use onrush_web::{Onrush, PolicyRouter};
use tower::ServiceExt;

async fn app(pages: Option<impl ErrorPages>) -> Router {
    let mut onrush = Onrush::stateless(Config::for_test()).await.unwrap();
    if let Some(p) = pages {
        onrush = onrush.error_pages(p);
    }
    let state = onrush.state().clone();
    let raw = Router::new()
        .route(
            "/missing",
            get(|| async { Err::<&str, _>(Error::not_found("<b>the post</b>")) }),
        )
        .route(
            "/own-target",
            get(|| async {
                let mut r = Error::not_found("x").into_response();
                r.headers_mut()
                    .insert("hx-retarget", "#mine".parse().unwrap());
                r
            }),
        )
        .route(
            "/boom",
            get(|| async { Err::<&str, _>(Error::internal("db exploded: secret=hunter2")) }),
        )
        .route("/only-post", axum::routing::post(|| async { "ok" }));
    onrush
        .final_router(PolicyRouter::browser(raw, state))
        .await
        .unwrap()
}

struct Plain;
impl ErrorPages for Plain {}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    hx: bool,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if hx {
        req = req.header("HX-Request", "true");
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
async fn builtin_fragment_is_an_escaped_alert_without_a_document() {
    let app = app(None::<Plain>).await;
    let (s, h, b) = call(&app, "GET", "/missing", true).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(b.contains(r#"role="alert""#), "{b}");
    assert!(b.contains("flash--error"), "{b}");
    assert!(b.contains("&lt;b&gt;the post&lt;/b&gt;"), "{b}");
    assert!(!b.contains("<html") && !b.contains("<style"), "{b}");
    assert!(
        !b.contains("hx-swap-oob"),
        "retargeted, not out-of-band: {b}"
    );
    assert_eq!(h["hx-retarget"], "#rush-flash");
    assert_eq!(h["hx-reswap"], "innerHTML");
    assert!(h["content-type"].to_str().unwrap().starts_with("text/html"));
}

#[tokio::test]
async fn the_builtin_500_fragment_never_shows_the_cause() {
    let app = app(None::<Plain>).await;
    let (s, h, b) = call(&app, "GET", "/boom", true).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(b.contains(r#"role="alert""#), "{b}");
    assert!(!b.contains("hunter2") && !b.contains("exploded"), "{b}");
    assert_eq!(h["hx-retarget"], "#rush-flash");
}

#[tokio::test]
async fn csrf_rejection_offers_a_reload_link_and_no_hx_refresh() {
    let app = app(None::<Plain>).await;
    let (s, h, b) = call(&app, "POST", "/only-post", true).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(b.contains(r#"<a href="" hx-boost="false">"#), "{b}");
    assert!(b.contains("Reload the page"), "{b}");
    assert!(!h.contains_key("hx-refresh"));
    assert_eq!(h["hx-retarget"], "#rush-flash");

    // Only the CSRF rejection gets the link.
    let (_, _, b) = call(&app, "GET", "/missing", true).await;
    assert!(!b.contains("Reload"), "{b}");
}

#[tokio::test]
async fn non_htmx_requests_keep_the_whole_built_in_page() {
    let app = app(None::<Plain>).await;
    let (_, h, b) = call(&app, "GET", "/missing", false).await;
    assert!(b.contains("<html"), "{b}");
    assert!(!h.contains_key("hx-retarget"));
}

#[tokio::test]
async fn htmx_target_can_be_changed_or_turned_off() {
    struct Elsewhere;
    impl ErrorPages for Elsewhere {
        fn htmx_target(&self) -> Option<String> {
            Some("#toast".into())
        }
    }
    let (_, h, _) = call(&app(Some(Elsewhere)).await, "GET", "/missing", true).await;
    assert_eq!(h["hx-retarget"], "#toast");
    assert_eq!(h["hx-reswap"], "innerHTML");

    struct Original;
    impl ErrorPages for Original {
        fn htmx_target(&self) -> Option<String> {
            None
        }
    }
    let (s, h, b) = call(&app(Some(Original)).await, "GET", "/missing", true).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(b.contains(r#"role="alert""#), "still a fragment: {b}");
    assert!(!h.contains_key("hx-retarget"));
    assert!(!h.contains_key("hx-reswap"));
}

#[tokio::test]
async fn a_handlers_own_retarget_is_not_overridden() {
    let app = app(None::<Plain>).await;
    let (_, h, _) = call(&app, "GET", "/own-target", true).await;
    assert_eq!(h["hx-retarget"], "#mine");
    // The handler's target keeps the source element's swap style.
    assert!(!h.contains_key("hx-reswap"));
}

#[tokio::test]
async fn the_app_renderer_sees_wants_fragment() {
    static SAW: AtomicBool = AtomicBool::new(false);
    let pages = error_pages::from_fn(|req, _page| {
        SAW.store(req.wants_fragment(), Ordering::SeqCst);
        None
    });
    let app = app(Some(pages)).await;
    call(&app, "GET", "/missing", true).await;
    assert!(SAW.load(Ordering::SeqCst));
    call(&app, "GET", "/missing", false).await;
    assert!(!SAW.load(Ordering::SeqCst));
}

#[tokio::test]
async fn an_app_fragment_body_is_used_with_the_headers() {
    let pages = error_pages::from_fn(|req, page| {
        req.wants_fragment().then(|| {
            axum::response::Html(format!("<p>mine {}</p>", page.status.as_u16())).into_response()
        })
    });
    let app = app(Some(pages)).await;
    let (s, h, b) = call(&app, "GET", "/missing", true).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(b, "<p>mine 404</p>");
    assert_eq!(h["hx-retarget"], "#rush-flash");
}

#[tokio::test]
async fn from_fn_can_choose_or_drop_the_htmx_target() {
    let named = error_pages::from_fn(|_, _| None).htmx_target(Some("#toast".into()));
    let (_, h, _) = call(&app(Some(named)).await, "GET", "/missing", true).await;
    assert_eq!(h["hx-retarget"], "#toast");
    assert_eq!(h["hx-reswap"], "innerHTML");

    let off = error_pages::from_fn(|_, _| None).htmx_target(None);
    let (s, h, b) = call(&app(Some(off)).await, "GET", "/missing", true).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(b.contains(r#"role="alert""#), "{b}");
    assert!(!h.contains_key("hx-retarget"));
    assert!(!h.contains_key("hx-reswap"));

    let default = error_pages::from_fn(|_, _| None);
    let (_, h, _) = call(&app(Some(default)).await, "GET", "/missing", true).await;
    assert_eq!(h["hx-retarget"], "#rush-flash");
}
