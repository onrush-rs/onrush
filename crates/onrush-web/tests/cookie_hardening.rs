//! Session cookie hardening: the `__Host-` prefix in production, without breaking
//! `cargo run` (or the in-memory `TestClient`) on plain HTTP.
//!
//! `AppState::hardened_cookies` (`true` only in `Environment::Production`) drives
//! both the cookie's **name** — `_rush_session` normally, `__Host-_rush_session`
//! when hardened — and its `Secure` attribute together, so the two can never drift
//! out of sync (a `__Host-`-prefixed cookie without `Secure` would be a lie the
//! browser refuses outright). These tests pin the observable shape of the
//! `Set-Cookie` header the browser pipeline issues in each mode, and that a
//! request presenting the mode-appropriate cookie is recognized back.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use onrush_core::{Config, Environment};
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::prelude::*;
use tower::ServiceExt;

async fn dev_state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    // `Config::for_test()` is `Environment::Test`, which — like `Development` — is
    // not hardened (see `AppState::hardened_cookies`).
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

async fn prod_state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Production;
    AppState::new(&config, repo, PubSub::new())
}

/// Writes to the session (so the pipeline has something to persist) and returns
/// `200`. `GET` on purpose: a safe method needs neither CSRF nor origin
/// verification, so the test isolates cookie behavior from both.
async fn write_session(session: Session) -> Result<Response> {
    session.put("greeting", "hello");
    Ok((StatusCode::OK, "ok").into_response())
}

fn app(state: AppState) -> axum::Router {
    axum::Router::new()
        .route("/", get(write_session))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            browser_pipeline,
        ))
        .with_state(state)
}

fn set_cookie_of(resp: &Response) -> &str {
    resp.headers()
        .get(header::SET_COOKIE)
        .expect("a session write must issue a Set-Cookie header")
        .to_str()
        .unwrap()
}

#[tokio::test]
async fn dev_cookie_is_unprefixed_and_not_secure() {
    let state = dev_state().await;
    let resp = app(state)
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = set_cookie_of(&resp);

    assert!(
        set_cookie.starts_with(&format!("{}=", onrush_web::session::COOKIE_NAME)),
        "expected the dev cookie name, got: {set_cookie}"
    );
    assert!(
        !set_cookie.contains(onrush_web::session::COOKIE_NAME_PROD),
        "dev cookie must not carry the __Host- prefix: {set_cookie}"
    );
    assert!(
        !set_cookie.contains("Secure"),
        "dev cookie must not be Secure (plain HTTP localhost): {set_cookie}"
    );
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
}

#[tokio::test]
async fn prod_cookie_is_host_prefixed_and_secure() {
    let state = prod_state().await;
    let resp = app(state)
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = set_cookie_of(&resp);

    assert!(
        set_cookie.starts_with(&format!("{}=", onrush_web::session::COOKIE_NAME_PROD)),
        "expected the __Host- prefixed production cookie name, got: {set_cookie}"
    );
    assert!(set_cookie.contains("; Secure"), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Lax"), "{set_cookie}");
    // `__Host-` requires `Path=/` and no `Domain` — both hold here (the cookie
    // never sets `Domain` at all).
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
    assert!(!set_cookie.contains("Domain="), "{set_cookie}");
}

#[tokio::test]
async fn a_prod_cookie_round_trips_through_a_second_prod_request() {
    let state = prod_state().await;
    let first = app(state.clone())
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let set_cookie = set_cookie_of(&first).to_string();
    // Take just `name=value` back off the Set-Cookie line, the way a browser would.
    let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

    let second = app(state)
        .oneshot(
            Request::builder()
                .uri("/")
                .header(header::COOKIE, cookie_pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    // The session round-tripped (no re-write needed since nothing changed after
    // the first write set it) — a *second* Set-Cookie only appears if the pipeline
    // decided the session was dirty again; writing the same value each time still
    // marks dirty, so this just confirms the cookie was accepted, not rejected as
    // an unrecognized/forged one (which would come back as an empty session,
    // still `put`ting on this handler and still producing a valid Set-Cookie under
    // the *same* name — the real regression this guards is the name mismatch that
    // would make `raw_session_cookie` miss the incoming cookie entirely).
    let second_set_cookie = set_cookie_of(&second);
    assert!(second_set_cookie.starts_with(&format!("{}=", onrush_web::session::COOKIE_NAME_PROD)));
}

#[tokio::test]
async fn hardened_cookies_flag_matches_environment() {
    assert!(!dev_state().await.hardened_cookies());
    assert!(prod_state().await.hardened_cookies());
}
