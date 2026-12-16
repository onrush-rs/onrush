//! The htmx fragment convention, end to end through the real pipeline.
//!
//! `page_template` renders `posts/_index.html` instead of `posts/index.html`
//! when htmx sent the request and the app wrote that partial. The naming rule
//! itself is unit-tested in `onrush_web::response`; what needs a real request
//! here is the wiring: that `browser_pipeline` reads `HX-Request` onto the
//! session at all, and that the fragment path doesn't quietly eat a pending
//! flash message.
//!
//! Own integration binary: `templating::configure_dir` writes process-global
//! `OnceLock`s (first call wins), exactly like `template_preflight.rs`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::routing::get;
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::prelude::*;
use tower::ServiceExt;

/// Fixture templates, created and pointed at once for this binary.
fn engine_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("htmx-frag").remove_at_exit();
        std::fs::create_dir_all(dir.join("posts")).unwrap();
        // A page with a partial sibling: the convention applies.
        std::fs::write(dir.join("posts/index.html"), "FULL PAGE").unwrap();
        std::fs::write(dir.join("posts/_index.html"), "FRAGMENT").unwrap();
        std::fs::write(dir.join("posts/form.html"), "FULL {{ title }} {{ errors }}").unwrap();
        std::fs::write(
            dir.join("posts/_form.html"),
            "PARTIAL {{ title }} {{ errors }}",
        )
        .unwrap();
        // A page with no partial sibling: the convention must not invent one.
        std::fs::write(dir.join("posts/show.html"), "SHOW FULL").unwrap();
        // A partial asked for by name: already what the caller meant.
        std::fs::write(dir.join("posts/_direct.html"), "DIRECT PARTIAL").unwrap();
        onrush_view::templating::configure_dir(&dir);
        dir
    })
}

async fn state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn ctx() -> BTreeMap<String, String> {
    BTreeMap::new()
}

async fn index(session: Session) -> Result<Response> {
    Ok(page_template(&session, "posts/index.html", ctx()))
}

async fn show(session: Session) -> Result<Response> {
    Ok(page_template(&session, "posts/show.html", ctx()))
}

async fn direct(session: Session) -> Result<Response> {
    Ok(page_template(&session, "posts/_direct.html", ctx()))
}

/// Sets a flash, renders, then reports whether the flash survived the render.
async fn flash_probe(session: Session) -> Result<Response> {
    session.flash(Flash::Info, "pending");
    let _ = page_template(&session, "posts/index.html", ctx());
    let verdict = if session.take_flash().is_some() {
        "KEPT"
    } else {
        "LOST"
    };
    Ok((StatusCode::OK, verdict).into_response())
}

/// Reports what the pipeline recorded on the session.
async fn flag(session: Session) -> Result<Response> {
    let verdict = if session.is_htmx() { "HTMX" } else { "PLAIN" };
    Ok((StatusCode::OK, verdict).into_response())
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/posts", get(index))
        .route("/posts/show", get(show))
        .route("/posts/direct", get(direct))
        .route("/flash", get(flash_probe))
        .route("/flag", get(flag))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state)
}

/// GET `path`, optionally as htmx would, returning the body as a `String`.
async fn get_body(path: &str, htmx: bool) -> String {
    engine_dir();
    let app = app(state().await);
    let mut req = Request::builder().uri(path);
    if htmx {
        req = req.header("HX-Request", "true");
    }
    let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&body).to_string()
}

#[tokio::test]
async fn pipeline_records_the_htmx_flag_on_the_session() {
    // The whole convention rests on this wiring; without it every assertion
    // below would pass for the wrong reason (always taking the non-htmx path).
    assert_eq!(get_body("/flag", true).await, "HTMX");
    assert_eq!(get_body("/flag", false).await, "PLAIN");
}

#[tokio::test]
async fn htmx_request_gets_the_partial_and_a_plain_one_gets_the_page() {
    assert_eq!(get_body("/posts", true).await, "FRAGMENT");
    assert_eq!(get_body("/posts", false).await, "FULL PAGE");
}

#[tokio::test]
async fn without_a_partial_htmx_still_gets_the_full_page() {
    // The convention is opt-in by writing the partial — never a 500 for a
    // template the app didn't write.
    assert_eq!(get_body("/posts/show", true).await, "SHOW FULL");
    assert_eq!(get_body("/posts/show", false).await, "SHOW FULL");
}

#[tokio::test]
async fn a_partial_asked_for_by_name_is_not_prefixed_twice() {
    // `posts/_direct.html` must not become `posts/__direct.html`.
    assert_eq!(get_body("/posts/direct", true).await, "DIRECT PARTIAL");
}

#[tokio::test]
async fn the_fragment_path_does_not_consume_a_pending_flash() {
    // A fragment has no layout to render a flash into, so consuming it there
    // would show the message to nobody. It must survive for the next full page.
    assert_eq!(get_body("/flash", true).await, "KEPT");
    // The full-page path still consumes it, as it always did.
    assert_eq!(get_body("/flash", false).await, "LOST");
}

#[tokio::test]
async fn validation_status_preserves_submitted_fields_and_htmx_partial() {
    engine_dir();
    async fn validation(conn: Conn) -> Response {
        conn.render_status(StatusCode::UNPROCESSABLE_ENTITY, "posts/form.html", onrush_view::minijinja::context! { title => conn.params().get("title").unwrap_or(""), errors => "is required" })
    }
    for htmx in [false, true] {
        let state = state().await;
        let router = Router::new()
            .route("/form", get(validation))
            .layer(from_fn_with_state(state.clone(), browser_pipeline))
            .with_state(state);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/form?title=Keep%20me")
                    .header("HX-Request", if htmx { "true" } else { "false" })
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            body,
            if htmx {
                "PARTIAL Keep me is required"
            } else {
                "FULL Keep me is required"
            }
        );
    }
}

/// GET `/posts` with extra headers, returning (body, Vary).
async fn get_with(headers: &[(&str, &str)]) -> (String, String) {
    engine_dir();
    let app = app(state().await);
    let mut req = Request::builder()
        .uri("/posts")
        .header("HX-Request", "true");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let vary = resp
        .headers()
        .get_all("vary")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (String::from_utf8_lossy(&body).to_string(), vary)
}

#[tokio::test]
async fn boosted_and_history_restore_requests_get_the_full_page() {
    // htmx sends HX-Request: true on these too, but swaps the whole body.
    for headers in [
        &[("HX-Boosted", "true")][..],
        &[("HX-History-Restore-Request", "true")][..],
        &[("HX-Request-Type", "full")][..],
    ] {
        let (body, vary) = get_with(headers).await;
        assert_eq!(body, "FULL PAGE", "{headers:?}");
        assert!(vary.to_ascii_lowercase().contains("hx-request"), "{vary}");
    }
    let (body, vary) = get_with(&[("HX-Request-Type", "partial")]).await;
    assert_eq!(body, "FRAGMENT");
    assert!(vary.to_ascii_lowercase().contains("hx-boosted"), "{vary}");
}

#[tokio::test]
async fn validation_fragment_targets_only_the_message_and_keeps_render_failures() {
    engine_dir();
    async fn validation(conn: Conn) -> Response {
        conn.session().flash(Flash::Info, "keep me");
        let name = if conn.input().get("missing").is_some() {
            "posts/missing.html"
        } else {
            "posts/_direct.html"
        };
        let response = conn.invalid_fragment("#form-errors", name, ctx());
        assert!(conn.session().take_flash().is_some());
        response
    }
    let state = state().await;
    let router = Router::new()
        .route("/form", get(validation))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);
    for missing in [false, true] {
        let request = Request::builder()
            .uri(if missing { "/form?missing=1" } else { "/form" })
            .header("HX-Request", "true")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        if missing {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_ne!(
                response
                    .headers()
                    .get("hx-retarget")
                    .and_then(|v| v.to_str().ok()),
                Some("#form-errors")
            );
        } else {
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(response.headers()["hx-retarget"], "#form-errors");
            assert_eq!(response.headers()["hx-reswap"], "innerHTML");
            assert_eq!(
                to_bytes(response.into_body(), usize::MAX).await.unwrap(),
                "DIRECT PARTIAL"
            );
        }
    }
}
