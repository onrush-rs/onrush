//! The htmx conveniences, driven end to end through `TestClient`.
//!
//! What needs a real request rather than a unit test:
//!
//! - the CSRF token the layout puts in `hx-headers` is a **valid** token for that
//!   session, not just a plausible-looking string in the HTML;
//! - `redirect_with_flash` answers htmx with `HX-Redirect` and a browser with a 303;
//! - `fragment_with_flash` actually carries the out-of-band banner;
//! - `htmx_only` lets htmx through and 404s everyone else.
//!
//! Own integration binary: `templating::configure_dir` writes process-global
//! `OnceLock`s (first call wins).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::routing::{delete, get, post};
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_test::TestClient;
use onrush_web::htmx::htmx_only;
use onrush_web::prelude::*;

fn engine_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("htmx-conv").remove_at_exit();
        std::fs::create_dir_all(dir.join("posts")).unwrap();
        // A real page: extends the layout, so it comes out a whole document.
        std::fs::write(
            dir.join("posts/index.html"),
            r#"{% extends "onrush:layout" %}{% block content %}<ul id="posts">FULL</ul>{% endblock %}"#,
        )
        .unwrap();
        // Its partial: a bare fragment, no layout.
        std::fs::write(dir.join("posts/_index.html"), r#"<ul id="posts">FRAG</ul>"#).unwrap();
        onrush_view::templating::configure_dir(&dir);
        dir
    })
}

fn ctx() -> BTreeMap<String, String> {
    BTreeMap::new()
}

async fn index(session: Session) -> Result<Response> {
    Ok(page_template(&session, "posts/index.html", ctx()))
}

async fn create(session: Session) -> Result<Response> {
    Ok(redirect_with_flash(
        &session,
        "/posts",
        Flash::Success,
        "Created!",
    ))
}

/// A state-changing, non-form request — the shape a bare `hx-delete` button makes.
/// Reaching this handler at all means the CSRF check passed.
async fn destroy() -> Result<Response> {
    Ok((axum::http::StatusCode::OK, "deleted").into_response())
}

/// Sets a flash, then renders a fragment that carries it out of band.
async fn flashing_fragment(session: Session) -> Result<Response> {
    session.flash(Flash::Success, "Saved out of band!");
    Ok(fragment_with_flash(&session, "posts/_index.html", ctx()))
}

async fn guarded() -> Result<Response> {
    Ok((axum::http::StatusCode::OK, "fragment").into_response())
}

async fn new_client() -> TestClient {
    engine_dir();
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let guarded_routes = Router::new()
        .route("/frag", get(guarded))
        .layer(axum::middleware::from_fn(htmx_only));
    let router = Router::new()
        .route("/posts", get(index))
        .route("/posts", post(create))
        .route("/posts/1", delete(destroy))
        .route("/flashing", get(flashing_fragment))
        .merge(guarded_routes)
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    TestClient::new(router, state)
}

/// The token the layout hands htmx, pulled out of the rendered `hx-headers`.
fn token_from_body(body: &str) -> String {
    let marker = r#"hx-headers:inherited='{"X-CSRF-Token": ""#;
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("no hx-headers on <body>; got: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest.find('"').expect("token is quoted");
    rest[..end].to_string()
}

#[tokio::test]
async fn the_token_the_layout_gives_htmx_actually_passes_the_csrf_check() {
    let client = new_client().await;
    let page = client.get("/posts").await;
    page.assert_ok();
    let token = token_from_body(&page.text());

    // The point of the whole `hx-headers` change: a bare `hx-delete` button carries
    // no `_csrf_token` field, so this header is the only thing that can get it
    // past the pipeline. If the token were escaped, stale, or from another
    // session, this is a 403.
    client
        .htmx()
        .request(
            "DELETE",
            "/posts/1",
            &[("X-CSRF-Token", &token)],
            Vec::new(),
        )
        .await
        .assert_ok()
        .assert_text_contains("deleted");
}

#[tokio::test]
async fn the_same_request_without_the_token_is_still_rejected() {
    // The tripwire for the test above — otherwise it would pass even if CSRF
    // weren't being enforced on this route at all.
    let client = new_client().await;
    client.get("/posts").await.assert_ok();
    let resp = client
        .htmx()
        .request("DELETE", "/posts/1", &[], Vec::new())
        .await;
    assert_eq!(
        resp.status().as_u16(),
        403,
        "a non-form DELETE with no CSRF token must be rejected; got {}",
        resp.status()
    );
}

#[tokio::test]
async fn one_route_serves_a_fragment_to_htmx_and_a_document_to_a_browser() {
    let client = new_client().await;
    client
        .htmx()
        .get("/posts")
        .await
        .assert_ok()
        .assert_fragment()
        .assert_text_contains("FRAG");
    client
        .get("/posts")
        .await
        .assert_ok()
        .assert_full_page()
        .assert_text_contains("FULL");
}

#[tokio::test]
async fn a_redirect_after_an_htmx_post_navigates_instead_of_swapping() {
    let client = new_client().await;
    // Prime the session so the client holds a CSRF token.
    client.get("/posts").await.assert_ok();
    client
        .htmx()
        .post_form("/posts", &[("title", "hi")])
        .await
        .assert_ok()
        .assert_hx_redirect("/posts");

    // A browser submitting the same form still gets the plain 303 — a fresh client,
    // since the htmx flag rides on the request, not the session.
    let plain = new_client().await;
    plain.get("/posts").await.assert_ok();
    plain
        .post_form("/posts", &[("title", "hi")])
        .await
        .assert_redirect("/posts");
}

#[tokio::test]
async fn a_flashing_fragment_carries_the_banner_out_of_band() {
    let client = new_client().await;
    client
        .htmx()
        .get("/flashing")
        .await
        .assert_ok()
        .assert_fragment()
        .assert_text_contains("FRAG")
        .assert_oob_flash_contains("Saved out of band!");
}

#[tokio::test]
async fn htmx_only_hides_a_fragment_route_from_a_direct_visit() {
    let client = new_client().await;
    client.htmx().get("/frag").await.assert_ok();
    client.get("/frag").await.assert_status(404);
}
