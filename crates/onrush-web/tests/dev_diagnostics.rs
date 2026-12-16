//! Development-mode diagnostics: the loud failure modes.
//!
//! These tests live in their own integration binary because the dev-mode flag is
//! process-global — the unit tests exercise production behavior (flag off), this
//! binary turns it on. `AppState::new` records the environment too, so each test
//! builds its state first and *then* re-asserts dev mode, all under a process-wide
//! lock to keep the global stable across parallel tests.

// Holding the serialization guard across awaits is the point: each test owns the
// process-global dev-mode flag for its whole body. Every test runs on its own
// current-thread runtime and takes the lock exactly once, so it cannot deadlock.
#![allow(clippy::await_holding_lock)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use onrush_core::Config;
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::prelude::*;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tower::ServiceExt;

/// Serialize the tests: they all depend on the process-global dev-mode flag,
/// which `AppState::new` writes.
fn dev_mode_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A cloneable in-memory `tracing` writer so tests can assert on emitted warnings.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).to_string()
    }
}

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Install a capturing subscriber on this test's thread. `#[tokio::test]` runs the
/// future on the current thread, so the thread-local default sees everything.
fn capture_logs() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (buffer, guard)
}

async fn dev_state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Development;
    let state = AppState::new(&config, repo, PubSub::new());
    // `AppState::new` recorded the test environment (not dev); these tests are
    // about development diagnostics, so flip the flag back on.
    onrush_core::error::set_dev_mode(true);
    state
}

/// The production counterpart of [`dev_state`] — sets dev mode OFF explicitly
/// rather than relying on `AppState::new`'s default, so a production test
/// doesn't depend on run order against every `dev_state` test that leaves the
/// process-global flag on.
async fn prod_state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let mut config = Config::for_test();
    config.environment = onrush_core::Environment::Production;
    let state = AppState::new(&config, repo, PubSub::new());
    onrush_core::error::set_dev_mode(false);
    // `AppState::new` also recorded `test_mode() == true` (`Config::for_test()`
    // is always `Environment::Test`) — turn it off too so this genuinely models
    // production (`test_mode()` is never true there), not "development flag off
    // but still test-mode", which is its own distinct third state (see
    // `test_state` below and `onrush_core::error::test_mode`'s doc).
    onrush_core::error::set_test_mode(false);
    state
}

/// The `cargo test`-under-a-real-app counterpart of [`dev_state`]/[`prod_state`]:
/// neither flag `AppState::new` records from `Config::for_test()` is overridden,
/// so this is exactly what a real app's own test suite sees — `dev_mode()`
/// false, `test_mode()` true. Exists for
/// [`path_global_unknown_pattern_errors_under_test_mode_not_just_dev_mode`],
/// which is the whole reason `test_mode()` exists: `dev_mode()` alone left this
/// exact environment unable to catch a template typo except via a warning
/// nobody's watching (see that flag's doc for the full story).
async fn test_state() -> AppState {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    onrush_core::error::set_dev_mode(false);
    onrush_core::error::set_test_mode(true);
    state
}

async fn body_of(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn form_post(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .unwrap()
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

// ---------------------------------------------------------------------------
// H4 — forgetting the pipeline is loud in development
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_outside_pipeline_warns_once_per_path() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();

    async fn reads_session(session: Session) -> Result<Response> {
        let _ = session.get("user_id");
        Ok((StatusCode::OK, "ok").into_response())
    }

    // NOTE: no browser_pipeline layer — the bug under test.
    let app = Router::new()
        .route("/forgot-a", get(reads_session))
        .route("/forgot-b", get(reads_session))
        .with_state(state);

    for uri in ["/forgot-a", "/forgot-a", "/forgot-b"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let logs = logs.contents();
    // The remediation line is spelled out…
    assert!(
        logs.contains("PolicyRouter::browser(router, app.state().clone())"),
        "warning must include the exact fix, got: {logs}"
    );
    assert!(logs.contains("CSRF is NOT enforced"));
    // …once per path: two hits on /forgot-a produce one warning, /forgot-b its own.
    assert_eq!(logs.matches("forgot-a").count(), 1, "logs: {logs}");
    assert_eq!(logs.matches("forgot-b").count(), 1, "logs: {logs}");
}

#[tokio::test]
async fn session_inside_pipeline_does_not_warn() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();

    async fn reads_session(session: Session) -> Result<Response> {
        let _ = session.get("user_id");
        Ok((StatusCode::OK, "ok").into_response())
    }

    let app = Router::new()
        .route("/covered", get(reads_session))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/covered")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        !logs.contents().contains("outside browser_pipeline"),
        "a pipelined route must not warn, got: {}",
        logs.contents()
    );
}

// ---------------------------------------------------------------------------
// M11 — the CSRF 403 says what to DO in development
// ---------------------------------------------------------------------------

fn csrf_app(state: AppState) -> Router {
    async fn create() -> Result<Response> {
        Ok((StatusCode::OK, "created").into_response())
    }
    Router::new()
        .route("/things", post(create))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state)
}

/// A route shaped like the one `rush gen auth` generates for password reset —
/// a single-use token riding in a path segment (`onrush_auth::tokens`) — so
/// the #146-adjacent fix (log the matched route *template*, never the literal
/// path) has something real to prove itself against.
fn csrf_app_with_path_param(state: AppState) -> Router {
    async fn reset(Path(_token): Path<String>) -> Result<Response> {
        Ok((StatusCode::OK, "reset").into_response())
    }
    Router::new()
        .route("/password/reset/{token}", post(reset))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state)
}

#[tokio::test]
async fn csrf_403_explains_a_missing_form_field() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let app = csrf_app(state);

    let resp = app.oneshot(form_post("/things", "title=hi")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(
        body.contains("did not submit a `_csrf_token` field"),
        "{body}"
    );
    assert!(
        body.contains("Form::new(action).csrf(session.csrf_token())"),
        "{body}"
    );
}

#[tokio::test]
async fn csrf_403_explains_a_missing_session_cookie() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let app = csrf_app(state);

    // A token is submitted, but no cookie accompanies it.
    let resp = app
        .oneshot(form_post("/things", "title=hi&_csrf_token=sometoken"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(body.contains("no session cookie"), "{body}");
}

#[tokio::test]
async fn csrf_403_explains_a_token_mismatch() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let app = csrf_app(state);

    let (cookie, _token) = session_cookie_and_token();
    let mut req = form_post("/things", "title=hi&_csrf_token=not-the-right-token");
    req.headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(body.contains("does not match the session"), "{body}");
}

#[tokio::test]
async fn csrf_403_explains_a_missing_header_for_non_form_requests() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let app = csrf_app(state);

    let (cookie, _token) = session_cookie_and_token();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/things")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, cookie)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_of(resp).await;
    assert!(body.contains("X-CSRF-Token"), "{body}");
    assert!(body.contains("session.csrf_token()"), "{body}");
}

// ---------------------------------------------------------------------------
// #146 — the CSRF 403's cause is logged server-side (production's whole point:
// the body stays terse there, but these assertions don't depend on dev mode —
// they're here because this file already has `capture_logs` and the request
// builders the cause needs)
// ---------------------------------------------------------------------------

/// A signed session cookie that verifies but was never asked for a CSRF token
/// (unlike `session_cookie_and_token`, which calls `csrf_token()` and so always
/// has one) — the cookie a stale session, or one signed under a rotated-away
/// `SECRET_KEY_BASE`, would produce.
fn session_cookie_without_csrf_token() -> String {
    let session = Session::empty();
    let signed = session.sign(Config::for_test().secret_key_base.as_str());
    format!("{}={}", onrush_web::session::COOKIE_NAME, signed)
}

#[tokio::test]
async fn csrf_rejection_logs_no_token_submitted() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app(state);

    let resp = app.oneshot(form_post("/things", "title=hi")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let logs = logs.contents();
    assert!(logs.contains("cause=no_token_submitted"), "{logs}");
    assert!(logs.contains("method=POST"), "{logs}");
    assert!(logs.contains("path=/things"), "{logs}");
}

#[tokio::test]
async fn csrf_rejection_logs_no_session_cookie() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app(state);

    // A token is submitted, but no cookie accompanies it.
    let resp = app
        .oneshot(form_post("/things", "title=hi&_csrf_token=sometoken"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let logs = logs.contents();
    assert!(logs.contains("cause=no_session_cookie"), "{logs}");
    // The submitted (bogus) token must never appear in the log.
    assert!(!logs.contains("sometoken"), "{logs}");
}

#[tokio::test]
async fn csrf_rejection_logs_no_csrf_token_in_session() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app(state);

    // The cookie verifies (it's correctly signed), but its session never had a
    // CSRF token stored on it — distinct from "no cookie at all" above.
    let cookie = session_cookie_without_csrf_token();
    let mut req = form_post("/things", "title=hi&_csrf_token=sometoken");
    req.headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    assert!(
        logs.contents().contains("cause=no_csrf_token_in_session"),
        "{}",
        logs.contents()
    );
}

#[tokio::test]
async fn csrf_rejection_logs_token_mismatch() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app(state);

    let (cookie, token) = session_cookie_and_token();
    let mut req = form_post("/things", "title=hi&_csrf_token=not-the-right-token");
    req.headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let logs = logs.contents();
    assert!(logs.contains("cause=token_mismatch"), "{logs}");
    // Neither the submitted nor the session's token, nor the raw cookie, may
    // leak into the log — only the cause, method, and path are logged.
    assert!(!logs.contains("not-the-right-token"), "{logs}");
    assert!(!logs.contains(&token), "{logs}");
    assert!(!logs.contains(&cookie), "{logs}");
}

#[tokio::test]
async fn csrf_rejection_logs_the_route_template_not_a_secret_in_the_path() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app_with_path_param(state);

    let resp = app
        .oneshot(form_post(
            "/password/reset/live-single-use-token-abc123",
            "title=hi",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let logs = logs.contents();
    // The matched route *template*, not the literal path the live token rode in.
    assert!(logs.contains("path=/password/reset/{token}"), "{logs}");
    assert!(!logs.contains("live-single-use-token-abc123"), "{logs}");
}

#[tokio::test]
async fn csrf_rejection_on_an_unmatched_path_does_not_log_a_secret_either() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app_with_path_param(state);

    // A mangled reset link — trailing slash, so no route matches and there is
    // no `MatchedPath` to log. The pipeline still runs (`Router::layer` wraps
    // the fallback too) and still rejects, so the log must not fall back to
    // the literal path: the token is just as live as on the well-formed URL.
    let resp = app
        .oneshot(form_post(
            "/password/reset/live-single-use-token-abc123/",
            "title=hi",
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let logs = logs.contents();
    assert!(logs.contains("cause=no_token_submitted"), "{logs}");
    assert!(logs.contains("path=(fallback)"), "{logs}");
    assert!(!logs.contains("live-single-use-token-abc123"), "{logs}");
}

// ---------------------------------------------------------------------------
// #146 (adjacent path) — origin verification runs before CSRF, so a
// cross-origin request hits it first; it needed the same server-side logging
// fix. Lives here (rather than `origin_pipeline.rs`, which owns
// `verify_origin`'s own decision-table coverage) because `capture_logs`
// requires the whole-file serialization `dev_mode_lock` already gives every
// test here — a `tracing` per-thread default raced against this file's
// unserialized parallel tests otherwise.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cross_origin_rejection_logs_the_cause_method_and_path() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app(state);

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/things")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("sec-fetch-site", "cross-site")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::from("title=hi"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let logs = logs.contents();
    assert!(logs.contains("cause=cross_site"), "{logs}");
    assert!(logs.contains("method=POST"), "{logs}");
    assert!(logs.contains("path=/things"), "{logs}");
    // Never the raw Origin value — only the cause, method, and path are logged.
    assert!(!logs.contains("evil.example"), "{logs}");
}

#[tokio::test]
async fn csrf_rejection_in_production_logs_the_cause_but_keeps_the_body_terse() {
    let _lock = dev_mode_lock();
    let state = prod_state().await;
    let (logs, _guard) = capture_logs();
    let app = csrf_app(state);

    let resp = app.oneshot(form_post("/things", "title=hi")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Production's whole point: the log still gets the diagnosis...
    let logs = logs.contents();
    assert!(logs.contains("cause=no_token_submitted"), "{logs}");
    assert!(logs.contains("method=POST"), "{logs}");
    assert!(logs.contains("path=/things"), "{logs}");

    // ...but the client sees only the terse string every production CSRF 403
    // uses — no cause, no remediation hint, disclosed to the caller.
    let body = body_of(resp).await;
    assert!(body.contains("invalid or missing CSRF token"), "{body}");
    assert!(!body.contains("Development detail"), "{body}");
    assert!(!body.contains("_csrf_token"), "{body}");
}

#[tokio::test]
async fn csrf_round_trip_still_succeeds_in_dev() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;
    let app = csrf_app(state);

    let (cookie, token) = session_cookie_and_token();
    let mut req = form_post("/things", &format!("title=hi&_csrf_token={token}"));
    req.headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// M12 — panics render the dev error page (with the message) in development
// ---------------------------------------------------------------------------

#[tokio::test]
async fn panic_page_shows_the_panic_message_in_dev() {
    let _lock = dev_mode_lock();
    let _state = dev_state().await; // sets dev mode
    async fn boom() -> Response {
        panic!("kaboom: the exact panic text")
    }
    let app = Onrush::harden(Router::new().route("/boom", get(boom)), 1024);
    let resp = app
        .oneshot(Request::builder().uri("/boom").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_of(resp).await;
    assert!(body.contains("kaboom: the exact panic text"), "{body}");
    assert!(body.contains("hidden in production"), "{body}");
}

#[tokio::test]
async fn panic_page_adds_targeted_hints_for_known_toasty_panics() {
    let _lock = dev_mode_lock();
    let _state = dev_state().await;
    async fn boom() -> Response {
        panic!("invalid model ID: 3")
    }
    let app = Onrush::harden(Router::new().route("/boom2", get(boom)), 1024);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/boom2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = body_of(resp).await;
    // The error template HTML-escapes the generics in the hint text.
    assert!(body.contains(".register::&lt;YourModel&gt;()"), "{body}");
    assert!(body.contains("Repo::builder()"), "{body}");
}

// ---------------------------------------------------------------------------
// H11 — internal error detail is visible in development (hidden in prod)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn internal_error_detail_is_shown_on_the_dev_error_page() {
    let _lock = dev_mode_lock();
    let state = dev_state().await;

    async fn fails() -> Result<Response> {
        Err(onrush_core::Error::internal("seekrit pool exhausted"))
    }
    let app = Router::new()
        .route("/fails", get(fails))
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/fails")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_of(resp).await;
    assert!(body.contains("seekrit pool exhausted"), "{body}");
    assert!(body.contains("Development detail"), "{body}");
}

/// The regression this whole `test_mode()` flag exists for: rendering
/// `{{ path(...) }}` against an unknown pattern must be a render error not just
/// in development but under a real app's own `cargo test` run — the one
/// environment where templates render automatically and constantly, so a
/// warning nobody's watching is indistinguishable from no check at all. Before
/// `test_mode()` existed, `onrush_core::error::dev_mode()` alone was `false`
/// under `Environment::Test` (`AppState::new` only ever set it from
/// `config.environment.is_dev()`), so this exact scenario rendered silently.
#[tokio::test]
async fn path_global_unknown_pattern_errors_under_test_mode_not_just_dev_mode() {
    let _lock = dev_mode_lock();
    let _state = test_state().await;
    assert!(!onrush_core::error::dev_mode(), "sanity: not dev-mode");
    assert!(onrush_core::error::test_mode(), "sanity: is test-mode");

    onrush_view::path::set_table(&[("GET", "/orders")]); // does not declare /order/{}

    let env = onrush_view::templating::base_environment();
    let err = env
        .render_str(
            r#"{{ path("/order/{}", id) }}"#,
            minijinja::context! { id => 7 },
        )
        .expect_err(
            "an unknown path() pattern must fail to render under test_mode(), exactly like it \
             does under dev_mode() — a template typo should fail as loudly as a Rust one in \
             the app's own test suite, not just in `cargo run`",
        );
    assert!(err.to_string().contains("no route matches"), "{err}");
}

/// The production counterpart: the same unknown pattern renders (with a
/// logged warning, not exercised here) rather than failing the request, since
/// neither `dev_mode()` nor `test_mode()` is on.
#[tokio::test]
async fn path_global_unknown_pattern_still_renders_in_production() {
    let _lock = dev_mode_lock();
    let _state = prod_state().await;
    assert!(!onrush_core::error::dev_mode(), "sanity: not dev-mode");
    assert!(!onrush_core::error::test_mode(), "sanity: not test-mode");

    onrush_view::path::set_table(&[("GET", "/orders")]);

    let env = onrush_view::templating::base_environment();
    let out = env
        .render_str(
            r#"{{ path("/order/{}", id) }}"#,
            minijinja::context! { id => 7 },
        )
        .expect("production must not fail the request over an unknown path() pattern");
    assert!(out.contains("order"), "{out}");
}
