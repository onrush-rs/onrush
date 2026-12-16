//! End-to-end tests of the harness itself, against a miniature in-crate app that
//! runs the real `browser_pipeline`/`api_pipeline` — so what these tests prove is
//! exactly what the harness guarantees to apps: cookie persistence, CSRF discovery
//! and injection (both scrape paths), `_method` overrides through real route
//! dispatch, redirect following, and the panic messages.

use axum::Router;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::middleware::from_fn_with_state;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use onrush_core::{Environment, Error};
use onrush_test::TestClient;
use onrush_web::middleware::{api_pipeline, browser_pipeline};
use onrush_web::session::{COOKIE_NAME, COOKIE_NAME_PROD, USER_ID_KEY};
use onrush_web::{AppState, Conn, Controller, Params, RouterExt, Session};

// ---------------------------------------------------------------------------
// The fixture app
// ---------------------------------------------------------------------------

/// `GET /` — a page carrying the token as the form builder renders it: a
/// `name="_csrf_token"` hidden input.
async fn home(session: Session) -> Html<String> {
    Html(format!(
        r#"<h1>home</h1>
           <form action="/echo" method="post">
             <input type="hidden" name="_csrf_token" value="{}">
           </form>"#,
        session.csrf_token()
    ))
}

/// `GET /widget` — a page carrying the token only as the live-mount
/// `data-rush-csrf` attribute (no form at all).
async fn widget(session: Session) -> Html<String> {
    Html(format!(
        r#"<div data-rush-live="w" data-rush-csrf="{}"></div>"#,
        session.csrf_token()
    ))
}

/// `POST /echo` (and `POST /widget`) — echo the decoded form fields back, proving
/// what actually arrived after url-encoding and CSRF buffering.
async fn echo(Params(params): Params) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `POST /upload` — echo back what a multipart submission delivered: the text
/// fields (the same map shape `Params` carries) and one line per received file.
async fn upload(form: onrush_web::FormData) -> String {
    let mut lines: Vec<String> = form
        .params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    for file in &form.files {
        lines.push(format!(
            "file {} filename={} content_type={} bytes={}",
            file.name(),
            file.filename(),
            file.content_type().unwrap_or("-"),
            file.size()
        ));
    }
    lines.join("\n")
}

/// `GET /whoami` — what the auth layer would see: the session value under the
/// same `USER_ID_KEY` that onrush-auth's `log_in` writes, or "anonymous".
async fn whoami(session: Session) -> String {
    session
        .get(USER_ID_KEY)
        .unwrap_or_else(|| "anonymous".to_string())
}

/// `GET /stash/{key}` — echo an arbitrary session value, so the priming tests can
/// prove custom keys round-trip through the signed cookie.
async fn stash(session: Session, Path(key): Path<String>) -> String {
    session.get(&key).unwrap_or_else(|| "unset".to_string())
}

/// `GET /count` — a per-session visit counter: only works if the client sends the
/// session cookie back like a browser.
async fn count(session: Session) -> String {
    let n: u32 = session.get("n").and_then(|v| v.parse().ok()).unwrap_or(0) + 1;
    session.put("n", n.to_string());
    format!("visit {n}")
}

/// `GET /login` — cycles the session (what a real login does), replacing the
/// cookie and with it the CSRF token.
async fn login(session: Session) -> &'static str {
    session.cycle();
    "cycled"
}

/// `GET /logout` — deletes the session cookie outright.
async fn logout() -> impl IntoResponse {
    (
        [(
            header::SET_COOKIE,
            format!("{COOKIE_NAME}=; Path=/; Max-Age=0"),
        )],
        "logged out",
    )
}

/// A resource controller so `_method` overrides go through the framework's real
/// route-level dispatch, not a hand-wired stand-in.
struct ThingsController;

impl Controller for ThingsController {
    fn base_path() -> &'static str {
        "/things"
    }

    async fn show(conn: Conn) -> Result<Response, Error> {
        // Attribute order deliberately reversed (value before name): the harness
        // must scrape this anyway — substring-pair scrapers could not.
        Ok(Html(format!(
            r#"<form action="/things/{}" method="post">
                 <input type="hidden" value="{}" name="_csrf_token">
               </form>"#,
            conn.id()?,
            conn.session().csrf_token()
        ))
        .into_response())
    }

    async fn update(conn: Conn) -> Result<Response, Error> {
        let title = conn.params().get("title").unwrap_or_default();
        Ok(format!("updated {} title={title}", conn.id()?).into_response())
    }

    async fn destroy(conn: Conn) -> Result<Response, Error> {
        Ok(format!("destroyed {}", conn.id()?).into_response())
    }
}

fn fixture_router(state: &AppState) -> Router<AppState> {
    let browser = Router::new()
        .route("/", get(home))
        .route("/widget", get(widget).post(echo))
        .route("/echo", post(echo))
        .route("/upload", post(upload))
        .route("/whoami", get(whoami))
        .route("/stash/{key}", get(stash))
        .route("/count", get(count))
        .route(
            "/host",
            get(|headers: axum::http::HeaderMap| async move {
                headers
                    .get(header::HOST)
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("(none)")
                    .to_string()
            }),
        )
        .route("/login", get(login))
        .route("/logout", get(logout))
        .route("/redirect", get(|| async { Redirect::to("/target") }))
        .route("/target", get(|| async { "made it" }))
        .resources::<ThingsController>()
        .layer(from_fn_with_state(state.clone(), browser_pipeline));

    let api = Router::new()
        .route("/api/ping", post(|| async { r#"{"ok":true}"# }))
        .route(
            "/api/key",
            post(|headers: axum::http::HeaderMap| async move {
                headers
                    .get("idempotency-key")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("(none)")
                    .to_string()
            }),
        )
        .route(
            "/api/info",
            get(|| async { r#"{"name":"fixture","ok":true}"# }),
        )
        .layer(from_fn_with_state(state.clone(), api_pipeline));

    browser.merge(api)
}

async fn test_state() -> AppState {
    onrush_test::app_state().build().await
}

/// A `Production`-configured state — `AppState::hardened_cookies()` is `true`, so
/// the pipeline issues/reads `COOKIE_NAME_PROD` (`__Host-_rush_session`) instead
/// of the plain `COOKIE_NAME` every other fixture in this file uses.
async fn hardened_test_state() -> AppState {
    onrush_test::app_state()
        .config(|c| c.environment = Environment::Production)
        .build()
        .await
}

async fn client() -> TestClient {
    let state = test_state().await;
    TestClient::new(fixture_router(&state), state)
}

// ---------------------------------------------------------------------------
// Cookie jar
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cookies_persist_across_requests_like_a_browser() {
    let client = client().await;
    client
        .get("/count")
        .await
        .assert_ok()
        .assert_text_contains("visit 1");
    client.get("/count").await.assert_text_contains("visit 2");
    client.get("/count").await.assert_text_contains("visit 3");
    assert!(client.cookie(COOKIE_NAME).is_some());
}

/// The regression this guards: `TestClient` must target whatever cookie name
/// the wrapped `AppState` actually issues, not a hardcoded unprefixed constant —
/// a client driving a `Production`-configured app (`hardened_cookies() == true`)
/// has to read and write `__Host-_rush_session`, exactly like the real
/// `browser_pipeline` does, or every cookie-jar and session-priming operation
/// silently targets a name the pipeline never looks at.
///
/// The jar-mechanics assertions below (`assert_text_contains("visit N")`,
/// `client.cookie(COOKIE_NAME_PROD)`) pass even under the bug: `Jar::absorb`/
/// `cookie_header` store and replay cookies keyed by whatever name a
/// `Set-Cookie` header actually carries, independent of what `TestClient`
/// *thinks* the session cookie is called — so they don't actually exercise the
/// resolved name. `post_json`'s has-a-session check does: it decides whether to
/// attach an `X-CSRF-Token` header by looking the jar up under the resolved
/// `session_cookie` specifically. If that were still the plain, unprefixed
/// name against this hardened app, this call would see "no session" (the real
/// cookie is `__Host-`-prefixed), send no token, and the server — which
/// correctly reads the `__Host-` cookie and so correctly demands one — would
/// 403 it.
#[tokio::test]
async fn cookies_persist_across_requests_in_a_hardened_app() {
    let state = hardened_test_state().await;
    let client = TestClient::new(fixture_router(&state), state);
    client
        .get("/count")
        .await
        .assert_ok()
        .assert_text_contains("visit 1");
    client.get("/count").await.assert_text_contains("visit 2");
    // The jar carried the __Host- prefixed cookie, not the plain one.
    assert!(client.cookie(COOKIE_NAME_PROD).is_some());
    assert!(client.cookie(COOKIE_NAME).is_none());

    // The load-bearing assertion: post_json must recognize the __Host- cookie
    // as "this client has a session" and attach a valid CSRF token.
    client
        .post_json("/api/ping", &serde_json::json!({}))
        .await
        .assert_ok()
        .assert_text_contains("ok");
}

/// Session priming (`log_in`) must sign its cookie under the same hardened name
/// the pipeline reads, or the primed login silently no-ops against a
/// `Production`-configured app.
#[tokio::test]
async fn log_in_works_against_a_hardened_app() {
    let state = hardened_test_state().await;
    let client = TestClient::new(fixture_router(&state), state);
    client
        .get("/whoami")
        .await
        .assert_text_contains("anonymous");
    client.log_in(42);
    client
        .get("/whoami")
        .await
        .assert_ok()
        .assert_text_contains("42");
}

/// K7: `log_in` takes either id kind and writes the canonical text the reader accepts.
#[tokio::test]
async fn log_in_accepts_a_uuid_and_writes_its_canonical_text() {
    let client = client().await;
    let id: onrush_core::uuid::Uuid = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60".parse().unwrap();
    client.log_in(id);
    client
        .get("/whoami")
        .await
        .assert_ok()
        .assert_text_contains("0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60");
}

#[tokio::test]
async fn cookie_deletion_resets_the_session() {
    let client = client().await;
    client.get("/count").await.assert_text_contains("visit 1");
    client.get("/count").await.assert_text_contains("visit 2");
    client.get("/logout").await.assert_ok();
    assert_eq!(client.cookie(COOKIE_NAME), None);
    // A fresh session: the counter starts over.
    client.get("/count").await.assert_text_contains("visit 1");
}

// ---------------------------------------------------------------------------
// Session priming (log_in / prime_session)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn log_in_makes_routes_see_the_user_id() {
    let client = client().await;
    client
        .get("/whoami")
        .await
        .assert_text_contains("anonymous");
    client.log_in(42);
    client
        .get("/whoami")
        .await
        .assert_ok()
        .assert_text_contains("42");
}

#[tokio::test]
async fn prime_session_round_trips_custom_keys() {
    let client = client().await;
    client.prime_session(|session| {
        session.put("plan", "gold");
        session.put("onboarding", "done");
    });
    client.get("/stash/plan").await.assert_text_contains("gold");
    client
        .get("/stash/onboarding")
        .await
        .assert_text_contains("done");
}

#[tokio::test]
async fn a_primed_login_survives_later_requests_and_server_rewrites() {
    let client = client().await;
    client.log_in(7);
    // /count *writes* the session, so the server re-issues the cookie — the primed
    // login must ride along through the rewrite, not just the first request.
    client.get("/count").await.assert_text_contains("visit 1");
    client.get("/count").await.assert_text_contains("visit 2");
    client.get("/whoami").await.assert_text_contains("7");
}

#[tokio::test]
async fn priming_merges_with_an_existing_session_instead_of_replacing_it() {
    let client = client().await;
    client.get("/count").await.assert_text_contains("visit 1"); // server-set state exists
    client.log_in(9);
    // The pre-priming counter survived…
    client.get("/count").await.assert_text_contains("visit 2");
    // …alongside the primed login.
    client.get("/whoami").await.assert_text_contains("9");
}

#[tokio::test]
async fn forms_still_pass_csrf_after_priming() {
    let client = client().await;
    client.get("/").await.assert_ok(); // a session + cached CSRF token exist
    client.log_in(3);
    // Priming kept the session's CSRF key, so the cached token must still be
    // accepted — a 403 here would mean the primed cookie dropped it.
    client.post_form("/echo", &[("a", "1")]).await.assert_ok();
    client.get("/whoami").await.assert_text_contains("3");
}

#[tokio::test]
#[should_panic(expected = "needs the app's secret")]
async fn priming_without_an_app_state_panics_clearly() {
    // A client over a plain state has no signing secret to forge cookies with;
    // the helper must say so instead of emitting a cookie the pipeline ignores.
    let router: Router<()> = Router::new().route("/", get(|| async { "plain" }));
    let client = TestClient::new(router, ());
    client.log_in(1);
}

// ---------------------------------------------------------------------------
// CSRF auto-injection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_form_scrapes_a_hidden_input_token_and_passes_csrf() {
    let client = client().await;
    // No session yet: the client GETs the target (405 here), falls back to "/",
    // scrapes the hidden-input token, and submits — one call, like a browser.
    let resp = client
        .post_form("/echo", &[("title", "hello world"), ("tags", "a&b")])
        .await;
    resp.assert_ok()
        .assert_text_contains("title=hello world") // url-encoding round-trips
        .assert_text_contains("tags=a&b")
        .assert_text_contains("_csrf_token="); // the injected token reached the handler
}

#[tokio::test]
async fn post_form_scrapes_the_data_rush_csrf_attribute() {
    let client = client().await;
    // GET /widget renders *only* the live-mount attribute — no form, no input.
    client
        .post_form("/widget", &[("x", "1")])
        .await
        .assert_ok()
        .assert_text_contains("x=1");
}

#[tokio::test]
async fn an_explicit_csrf_field_is_respected_not_overridden() {
    let client = client().await;
    client.get("/").await.assert_ok(); // a real session exists…
    // …but a deliberately bogus token must be sent as-is, and rejected.
    client
        .post_form("/echo", &[("_csrf_token", "bogus")])
        .await
        .assert_status(403);
}

#[tokio::test]
async fn the_request_escape_hatch_injects_nothing() {
    let client = client().await;
    client.get("/").await.assert_ok();
    // Raw request, no token: proves the pipeline enforces CSRF and that
    // `request()` really is the bypass.
    client
        .request(
            "POST",
            "/echo",
            &[("content-type", "application/x-www-form-urlencoded")],
            "a=1",
        )
        .await
        .assert_status(403);
}

#[tokio::test]
async fn the_token_refreshes_when_the_server_replaces_the_session() {
    let client = client().await;
    client.post_form("/echo", &[("a", "1")]).await.assert_ok(); // token cached
    client.get("/login").await.assert_ok(); // session cycled → new cookie, new token
    // With a stale cached token this would be a 403; the client re-scrapes instead.
    client.post_form("/echo", &[("a", "2")]).await.assert_ok();
}

// ---------------------------------------------------------------------------
// _method overrides through real route dispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn submit_reaches_put_patch_delete_via_method_override() {
    let client = client().await;
    // The first submit primes itself from GET /things/7 — whose token input has
    // its attributes in reverse order, which the scraper must still read.
    client
        .submit("delete", "/things/7", &[])
        .await
        .assert_ok()
        .assert_text_contains("destroyed 7");
    client
        .submit("put", "/things/7", &[("title", "T")])
        .await
        .assert_text_contains("updated 7 title=T");
    client
        .submit("patch", "/things/7", &[("title", "P")])
        .await
        .assert_text_contains("updated 7 title=P");
    // "post" is a plain form post (no override field is added).
    client
        .submit("post", "/echo", &[("a", "1")])
        .await
        .assert_ok()
        .assert_text_contains("a=1");
}

// ---------------------------------------------------------------------------
// Multipart uploads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_multipart_round_trips_fields_and_files_with_auto_csrf() {
    let client = client().await;
    // One call: session established, CSRF token scraped and injected as a text
    // part, body multipart-encoded — and the real pipeline accepts it.
    let resp = client
        .post_multipart(
            "/upload",
            &[("title", "hello world"), ("tags", "a&b=c")],
            &[
                ("avatar", "cat.png", "image/png", b"png-bytes"),
                ("attachment", "notes.txt", "text/plain", b"some notes"),
            ],
        )
        .await;
    resp.assert_ok()
        // Text fields arrive in the same map shape Params carries — no
        // url-encoding artifacts.
        .assert_text_contains("title=hello world")
        .assert_text_contains("tags=a&b=c")
        // Both files arrive with their client metadata and exact sizes.
        .assert_text_contains("file avatar filename=cat.png content_type=image/png bytes=9")
        .assert_text_contains(
            "file attachment filename=notes.txt content_type=text/plain bytes=10",
        );
}

#[tokio::test]
async fn post_multipart_with_a_forged_token_is_rejected() {
    let client = client().await;
    // Prime a real session first, then submit with an explicit bad token —
    // multipart posts are CSRF-protected exactly like url-encoded ones.
    client.get("/").await.assert_ok();
    client
        .post_multipart(
            "/upload",
            &[("_csrf_token", "forged")],
            &[("avatar", "cat.png", "image/png", b"png-bytes")],
        )
        .await
        .assert_status(403);
}

#[tokio::test]
async fn post_multipart_drives_method_overrides_through_route_dispatch() {
    let client = client().await;
    // A multipart edit form (think: title + new avatar) reaches `update` through
    // the same `_method` convention as a url-encoded one.
    client
        .post_multipart(
            "/things/7",
            &[("_method", "PUT"), ("title", "with-avatar")],
            &[("avatar", "new.png", "image/png", b"...")],
        )
        .await
        .assert_ok()
        .assert_text_contains("updated 7 title=with-avatar");
}

// ---------------------------------------------------------------------------
// Redirects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn redirects_expose_their_target_and_can_be_followed() {
    let client = client().await;
    let resp = client.get("/redirect").await;
    resp.assert_redirect("/target");
    assert_eq!(resp.redirect_target(), Some("/target"));
    client
        .follow_redirect(&resp)
        .await
        .assert_ok()
        .assert_text_contains("made it");
    // A non-redirect has no target.
    assert_eq!(client.get("/target").await.redirect_target(), None);
}

// ---------------------------------------------------------------------------
// JSON / api_pipeline
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_json_without_a_session_needs_no_token() {
    let client = client().await;
    // A cookie-less client is a pure token client: the api pipeline exempts it.
    client
        .post_json("/api/ping", &serde_json::json!({}))
        .await
        .assert_ok();
}

#[tokio::test]
async fn post_json_with_a_session_sends_the_x_csrf_token_header() {
    let client = client().await;
    client.get("/").await.assert_ok(); // now the jar carries a session cookie

    // Negative control: the same request without the header is rejected…
    client
        .request(
            "POST",
            "/api/ping",
            &[("content-type", "application/json")],
            "{}",
        )
        .await
        .assert_status(403);

    // …so this 200 proves post_json injected a valid X-CSRF-Token header.
    client
        .post_json("/api/ping", &serde_json::json!({}))
        .await
        .assert_ok();
}

#[tokio::test]
async fn json_accessor_parses_the_body() {
    let value = client().await.get("/api/info").await.json();
    assert_eq!(value["ok"], true);
    assert_eq!(value["name"], "fixture");
}

// ---------------------------------------------------------------------------
// Accessors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn status_text_and_header_accessors() {
    let client = client().await;
    let resp = client.get("/").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.text().contains("<h1>home</h1>"));
    assert!(
        resp.header("content-type")
            .unwrap()
            .starts_with("text/html")
    );
    assert_eq!(resp.header("x-no-such-header"), None);
}

// ---------------------------------------------------------------------------
// Panic messages: method + path + status + body excerpt
// ---------------------------------------------------------------------------

#[tokio::test]
#[should_panic(expected = "assert_ok failed: GET /missing returned 404 Not Found")]
async fn assert_ok_panics_with_method_path_and_status() {
    client().await.get("/missing").await.assert_ok();
}

#[tokio::test]
#[should_panic(expected = "assert_status(201) failed: GET /target returned 200 OK")]
async fn assert_status_panics_with_context() {
    client().await.get("/target").await.assert_status(201);
}

#[tokio::test]
#[should_panic(expected = "assert_redirect(\"/elsewhere\") failed: GET /target returned 200 OK")]
async fn assert_redirect_panics_on_a_non_redirect() {
    client()
        .await
        .get("/target")
        .await
        .assert_redirect("/elsewhere");
}

#[tokio::test]
#[should_panic(expected = "redirects to \"/target\" instead")]
async fn assert_redirect_panics_on_the_wrong_target() {
    client()
        .await
        .get("/redirect")
        .await
        .assert_redirect("/elsewhere");
}

#[tokio::test]
#[should_panic(expected = "assert_text_contains(\"made it\") failed: GET / returned 200 OK")]
async fn assert_text_contains_panics_with_context() {
    client()
        .await
        .get("/")
        .await
        .assert_text_contains("made it");
}

#[tokio::test]
#[should_panic(expected = "could not obtain a CSRF token")]
async fn post_form_panics_clearly_when_no_token_exists_anywhere() {
    let state = test_state().await;
    // An app whose pages embed no token at all.
    let router = Router::new()
        .route("/", get(|| async { "no token here" }))
        .route("/echo", post(echo))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.post_form("/echo", &[("a", "1")]).await;
}

// ---------------------------------------------------------------------------
// Bidi isolate marks (Fluent's default around interpolated args)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn assert_text_contains_ignores_bidi_isolate_marks_in_the_body() {
    async fn hello() -> &'static str {
        "Hello, \u{2068}Ada\u{2069}!"
    }
    let client = TestClient::new(Router::new().route("/hello", get(hello)), ());
    let resp = client.get("/hello").await;
    resp.assert_text_contains("Hello, Ada!");
    // …and a genuinely absent needle still fails.
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        resp.assert_text_contains("Hello, Bob!");
    }));
    assert!(caught.is_err());
}

#[tokio::test]
async fn plain_text_has_no_bidi_isolate_marks_and_text_keeps_them() {
    async fn hello() -> &'static str {
        "at least \u{2068}0\u{2069}"
    }
    let client = TestClient::new(Router::new().route("/hello", get(hello)), ());
    let resp = client.get("/hello").await;
    assert_eq!(resp.plain_text(), "at least 0");
    assert!(!resp.text().contains("at least 0"));
}

// ---------------------------------------------------------------------------
// `app_state()` runs on SQLite, which accepts `#[auto]` i64 keys since toasty 0.12
// ---------------------------------------------------------------------------

mod i64_key {
    use onrush_orm::toasty;

    #[derive(Debug, toasty::Model)]
    #[table = "harness_i64_things"]
    #[allow(dead_code)]
    pub struct Thing {
        #[key]
        #[auto]
        id: i64,
        name: String,
    }
}

#[tokio::test]
async fn app_state_builds_an_auto_i64_key_on_sqlite() {
    // Toasty 0.12 stores the key in 8 bytes on SQLite, so the model connects.
    onrush_test::app_state()
        .register::<i64_key::Thing>()
        .build()
        .await;
}

// ---------------------------------------------------------------------------
// Default Host, CSRF retention, owned pairs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_request_carries_host_localhost_unless_it_sets_its_own() {
    let c = client().await;
    assert_eq!(c.get("/host").await.text(), "localhost");
    let own = c
        .request("GET", "/host", &[("host", "example.test")], "")
        .await;
    assert_eq!(own.text(), "example.test");
    let named = c.with_host("dev.example");
    assert_eq!(named.get("/host").await.text(), "dev.example");
    assert_eq!(named.new_browser().get("/host").await.text(), "dev.example");
}

#[tokio::test]
async fn the_csrf_token_survives_a_response_that_rewrites_the_session_cookie() {
    let c = client().await;
    c.get("/").await.assert_ok();
    let token = c.csrf_token().expect("the home page renders a token");
    // `/count` writes the session (a new cookie) and renders no token.
    c.request("GET", "/count", &[], "").await.assert_ok();
    assert_eq!(c.csrf_token().as_deref(), Some(token.as_str()));
    // A redirect is no different.
    let redirect = c.request("GET", "/redirect", &[], "").await;
    c.follow_redirect(&redirect).await.assert_ok();
    assert_eq!(c.csrf_token().as_deref(), Some(token.as_str()));
    c.post_form("/echo", &[("a", "1")]).await.assert_ok();
}

#[tokio::test]
async fn the_token_comes_from_the_session_cookie_after_log_in_and_request() {
    let c = client().await;
    c.request("GET", "/count", &[], "").await.assert_ok();
    // No page ever rendered a token, and the session holds none: nothing to keep.
    assert_eq!(c.csrf_token(), None);
    c.get("/").await.assert_ok();
    c.log_in(7);
    c.request("GET", "/whoami", &[], "").await.assert_ok();
    assert!(c.csrf_token().is_some());
}

#[tokio::test]
async fn post_fields_takes_owned_and_borrowed_pairs() {
    let c = client().await;
    let owned = vec![("title".to_string(), format!("n{}", 1))];
    assert!(
        c.post_fields("/echo", owned)
            .await
            .text()
            .contains("title=n1")
    );
    let mixed = [("a", String::from("x y"))];
    assert!(c.post_fields("/echo", mixed).await.text().contains("a=x y"));
    assert!(
        c.post_fields("/echo", &[("b", "2")])
            .await
            .text()
            .contains("b=2")
    );
    let map = std::collections::BTreeMap::from([("k".to_string(), "v".to_string())]);
    assert!(c.post_fields("/echo", map).await.text().contains("k=v"));
    assert!(
        c.htmx()
            .post_fields("/echo", vec![("h", "1")])
            .await
            .text()
            .contains("h=1")
    );
}

// ---------------------------------------------------------------------------
// Clones in parallel
// ---------------------------------------------------------------------------

/// How many times `GET /slow` rendered a form (a session and its token).
static SLOW_FORMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `GET /slow`: a form page that takes a while, so that every parallel task asks for a token
/// before the first page comes back.
async fn slow_form(session: Session) -> Html<String> {
    SLOW_FORMS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    Html(format!(
        r#"<form method="post"><input type="hidden" name="_csrf_token" value="{}"></form>"#,
        session.csrf_token()
    ))
}

/// Ten clones of a fresh client (no session yet) post forms at once. They are one browser, so
/// they make one session: one task fetches the form page, the others wait for its token. Before
/// the fix each task made its own session, and a task could send the token of one session with
/// the cookie of another (a `403`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_clones_of_a_fresh_client_share_one_session() {
    let state = test_state().await;
    let router = fixture_router(&state).merge(
        Router::new()
            .route("/slow", get(slow_form).post(echo))
            .layer(from_fn_with_state(state.clone(), browser_pipeline)),
    );
    let client = TestClient::new(router, state);
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(10));
    let tasks: Vec<_> = (0..10)
        .map(|i| {
            let handle = client.clone();
            let start = start.clone();
            tokio::spawn(async move {
                start.wait().await;
                let value = i.to_string();
                let response = handle.post_form("/slow", &[("n", value.as_str())]).await;
                (response.status(), response.text())
            })
        })
        .collect();
    for (i, task) in tasks.into_iter().enumerate() {
        let (status, body) = task.await.unwrap();
        assert_eq!(status, StatusCode::OK, "task {i}: {body}");
        assert!(body.contains(&format!("n={i}")), "task {i}: {body}");
    }
    assert_eq!(
        SLOW_FORMS.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the clones share one session, so one page gives the token"
    );
}

#[tokio::test]
async fn post_json_with_headers_adds_the_headers_and_keeps_the_csrf_token() {
    let client = client().await;
    client.get("/").await.assert_ok(); // the jar now carries a session cookie
    // The token is injected (a session without it is a 403), and the header arrives.
    let reply = client
        .post_json_with_headers(
            "/api/key",
            &serde_json::json!({}),
            &[("idempotency-key", "k-1")],
        )
        .await;
    reply.assert_ok();
    assert_eq!(reply.text(), "k-1");
    // A header that the caller passes replaces the one the client adds: a wrong token is the
    // 403 of the pipeline.
    client
        .post_json_with_headers(
            "/api/key",
            &serde_json::json!({}),
            &[("X-CSRF-Token", "not-the-token")],
        )
        .await
        .assert_status(403);
    // Without the extra header the handler sees none.
    assert_eq!(
        client
            .post_json("/api/key", &serde_json::json!({}))
            .await
            .text(),
        "(none)"
    );
}
