//! Cross-origin request protection, wired into the pipelines.
//!
//! `verify_origin`'s own decision table is unit-tested in `onrush_web::origin`;
//! these tests pin that `browser_pipeline`/`api_pipeline` actually *apply* it —
//! before CSRF, so a cross-origin request is rejected even when it carries a
//! perfectly valid CSRF token (the whole point of defense in depth).

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::routing::{any, get, post};
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::origin::OriginConfig;
use onrush_web::prelude::*;
use tower::ServiceExt;

async fn state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

async fn create() -> Result<Response> {
    Ok((StatusCode::OK, "created").into_response())
}

async fn index() -> Result<Response> {
    Ok((StatusCode::OK, "index").into_response())
}

fn browser_app(state: AppState) -> Router {
    Router::new()
        .route("/things", post(create))
        .route("/things", get(index))
        // `axum::routing::any` — reachable by a verb outside CSRF's own
        // POST/PUT/PATCH/DELETE allowlist (see the `exotic_method_*` tests below).
        .route("/exotic", any(create))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state)
}

fn api_app(state: AppState) -> Router {
    Router::new()
        .route("/things", post(create))
        .route("/exotic", any(create))
        .layer(from_fn_with_state(state.clone(), api_pipeline))
        .with_state(state)
}

/// A signed session cookie plus its CSRF token, built the way the pipeline would.
fn session_cookie_and_token() -> (String, String) {
    let session = Session::empty();
    let token = session.csrf_token();
    let signed = session.sign(Config::for_test().secret_key_base.as_str());
    (
        format!("{}={}", onrush_web::session::COOKIE_NAME, signed),
        token,
    )
}

async fn body_of(resp: Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A CSRF-complete `POST /things`, with the given `Sec-Fetch-Site`/`Origin` added
/// on top — everything needed for the request to succeed *except* whatever the
/// origin check itself might object to.
fn post_things(sec_fetch_site: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let (cookie, token) = session_cookie_and_token();
    let mut builder = Request::builder()
        .method("POST")
        .uri("/things")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie);
    if let Some(site) = sec_fetch_site {
        builder = builder.header("sec-fetch-site", site);
    }
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    builder
        .body(Body::from(format!("_csrf_token={token}")))
        .unwrap()
}

#[tokio::test]
async fn same_origin_post_passes() {
    let app = browser_app(state().await);
    let resp = app
        .oneshot(post_things(Some("same-origin"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn cross_origin_post_is_rejected_even_with_a_valid_csrf_token() {
    let app = browser_app(state().await);
    let resp = app
        .oneshot(post_things(
            Some("cross-site"),
            Some("https://evil.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(
        body.contains("cross-origin"),
        "the 403 should say it was rejected as cross-origin, got: {body}"
    );
}

#[tokio::test]
async fn same_site_sibling_subdomain_is_rejected() {
    // `same-site` is the gap `SameSite=Lax` alone leaves open — a sibling
    // subdomain, not a fully foreign origin.
    let app = browser_app(state().await);
    let resp = app
        .oneshot(post_things(
            Some("same-site"),
            Some("https://evil.app.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn safe_method_bypasses_the_check_even_when_cross_site() {
    let app = browser_app(state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/things")
                .header("sec-fetch-site", "cross-site")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn neither_header_passes_the_origin_check_but_still_needs_csrf() {
    // A non-browser client (no Sec-Fetch-Site, no Origin) sails through the
    // origin check; CSRF still applies (this app requires a session-cookie
    // client to send a valid token), so a *valid* token still succeeds.
    let app = browser_app(state().await);
    let resp = app.oneshot(post_things(None, None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn trusted_origin_passes_even_cross_site() {
    let state = state()
        .await
        .manage(OriginConfig::new().trust_origin("https://accounts.example"));
    let app = browser_app(state);
    let resp = app
        .oneshot(post_things(
            Some("cross-site"),
            Some("https://accounts.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn dangerously_disabling_origin_verification_lets_cross_origin_through() {
    let state = state()
        .await
        .manage(OriginConfig::new().dangerously_disable_origin_verification());
    let app = browser_app(state);
    let resp = app
        .oneshot(post_things(
            Some("cross-site"),
            Some("https://evil.example"),
        ))
        .await
        .unwrap();
    // CSRF still applies (this only disables origin verification), and
    // `post_things` sends a valid token, so this succeeds.
    assert_eq!(resp.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Origin verification's own method gate is wider than CSRF's: CSRF only ever
// guards POST/PUT/PATCH/DELETE, but a state-changing request reached through
// `axum::routing::any` (an exotic verb no HTML form or typical JSON client
// sends) still needs origin protection. Regression coverage for the pipeline
// integration reusing CSRF's narrower allowlist to decide whether to run
// `enforce_origin` at all.
// ---------------------------------------------------------------------------

fn exotic_request(
    method: &str,
    sec_fetch_site: Option<&str>,
    origin: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri("/exotic");
    if let Some(site) = sec_fetch_site {
        builder = builder.header("sec-fetch-site", site);
    }
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    builder.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn exotic_method_same_origin_passes() {
    let app = browser_app(state().await);
    let resp = app
        .oneshot(exotic_request("PROPFIND", Some("same-origin"), None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn exotic_method_cross_site_is_rejected_by_origin_verification() {
    // PROPFIND is neither GET/HEAD/OPTIONS (safe) nor POST/PUT/PATCH/DELETE
    // (CSRF's allowlist) — before this fix, `enforce_origin` was only called
    // when CSRF's narrower `is_unsafe` was true, so this cross-site request
    // sailed through untouched. It must now be rejected exactly like a
    // cross-site POST is.
    let app = browser_app(state().await);
    let resp = app
        .oneshot(exotic_request(
            "PROPFIND",
            Some("cross-site"),
            Some("https://evil.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(
        body.contains("cross-origin"),
        "expected the cross-origin rejection, got: {body}"
    );
}

#[tokio::test]
async fn exotic_method_same_site_sibling_subdomain_is_rejected() {
    let app = browser_app(state().await);
    let resp = app
        .oneshot(exotic_request(
            "PROPFIND",
            Some("same-site"),
            Some("https://evil.app.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn exotic_method_cross_site_is_rejected_under_api_pipeline_when_cookie_authenticated() {
    let (cookie, _token) = session_cookie_and_token();
    let app = api_app(state().await);
    let mut req = exotic_request("PROPFIND", Some("cross-site"), Some("https://evil.example"));
    req.headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------------
// api_pipeline: gated by "does this request carry a session cookie", same as
// CSRF — a cookie-less cross-origin call (a Bearer-token client) is exempt.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_pipeline_rejects_cross_origin_when_cookie_authenticated() {
    let app = api_app(state().await);
    let resp = app
        .oneshot(post_things(
            Some("cross-site"),
            Some("https://evil.example"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn api_pipeline_allows_cross_origin_with_no_session_cookie() {
    // No `Cookie` header at all: a token/Bearer client. Cross-origin, but with
    // no ambient cookie for a forged page to ride along on — exempt from both
    // CSRF and origin verification.
    let app = api_app(state().await);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/things")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("sec-fetch-site", "cross-site")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::from("hello=world"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// The documented `trust_origin` recipe (docs/src/sessions-csrf-security.md's
// "Cross-origin request protection" section, and `onrush_web::origin`'s module
// docs): a cross-site client that *does* carry the session cookie
// (`SameSite=None`) and *can* send a valid `X-CSRF-Token` header — e.g. an
// authenticated embedded widget calling an `api_pipeline` endpoint. Pins that
// the documented example actually passes end-to-end, and that `trust_origin`
// is genuinely load-bearing for it (without it, the identical request is
// rejected) — so this recipe can't rot silently the way the original
// `form_post` example did.
// ---------------------------------------------------------------------------

/// A cross-site, cookie-authenticated, CSRF-complete JSON request — everything
/// the documented recipe needs except whatever the origin check itself objects
/// to.
fn cross_site_widget_request(origin: &str) -> Request<Body> {
    let (cookie, token) = session_cookie_and_token();
    Request::builder()
        .method("POST")
        .uri("/things")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .header("sec-fetch-site", "cross-site")
        .header(header::ORIGIN, origin)
        .header("x-csrf-token", token)
        .body(Body::from("{}"))
        .unwrap()
}

#[tokio::test]
async fn trusted_cross_site_widget_with_a_valid_csrf_token_passes_under_api_pipeline() {
    let state = state()
        .await
        .manage(OriginConfig::new().trust_origin("https://widget.example"));
    let app = api_app(state);
    let resp = app
        .oneshot(cross_site_widget_request("https://widget.example"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_same_cross_site_widget_request_is_rejected_without_trust_origin() {
    // Identical cookie, valid CSRF token, and cross-site headers — only
    // `trust_origin` is missing. Proves the previous test's 200 isn't just
    // "cross-site requests are fine here for some other reason" — trusting the
    // origin is what actually resolves the rejection.
    let app = api_app(state().await);
    let resp = app
        .oneshot(cross_site_widget_request("https://widget.example"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ----- The JSON body of these two 403s is unchanged (B4 is a later version) -----

/// `post_things` negotiated as JSON.
fn json_post_things(sec_fetch_site: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let (mut parts, body) = post_things(sec_fetch_site, origin).into_parts();
    parts
        .headers
        .insert(header::ACCEPT, "application/json".parse().unwrap());
    Request::from_parts(parts, body)
}

/// A cookie-bearing `POST /things` with no CSRF token, negotiated as JSON.
fn json_post_without_token() -> Request<Body> {
    let (cookie, _) = session_cookie_and_token();
    Request::builder()
        .method("POST")
        .uri("/things")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, "application/json")
        .header(header::COOKIE, cookie)
        .body(Body::from("x=1"))
        .unwrap()
}

#[tokio::test]
async fn cross_origin_json_body_has_a_machine_code_and_no_prefix() {
    for app in [browser_app(state().await), api_app(state().await)] {
        let resp = app
            .oneshot(json_post_things(
                Some("cross-site"),
                Some("https://evil.example"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_of(resp).await,
            r#"{"code":"origin","error":"cross-origin request rejected"}"#
        );
    }
}

#[tokio::test]
async fn csrf_json_body_has_a_machine_code_and_no_prefix() {
    for app in [browser_app(state().await), api_app(state().await)] {
        let resp = app.oneshot(json_post_without_token()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_of(resp).await,
            r#"{"code":"csrf","error":"invalid or missing CSRF token"}"#
        );
    }
}
